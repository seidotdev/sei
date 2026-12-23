//! What a device keeps of a Space it is paired with.
use crate::{
    keys::{broken, key, route},
    notice::{Handoff, Kind, Notice, Signed},
    offer::{Offer, Paths, Relay},
};
use data_encoding::BASE64;
use sei_crypto::Identity;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Known {
    pub name: String,
    /// What the Space must prove to be. Only a statement signed by its host changes it.
    pub key: String,
    device_key: String,
    #[serde(flatten)]
    pub paths: Paths,
    /// What the Space said of itself over a connection with its key.
    #[serde(default, flatten)]
    is: Option<Itself>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Itself {
    space_id: String,
    /// The key its host signs with.
    signing: String,
    generation: i64,
    /// When the last signed address was made that was taken over.
    #[serde(default)]
    addressed_at: i64,
}

impl Known {
    /// A Space that `offer` invites to, with a new key of this device's for it alone.
    pub fn new(name: &str, offer: &Offer) -> io::Result<Self> {
        let known = Self {
            name: name.to_owned(),
            key: offer.key.clone(),
            device_key: BASE64.encode(&*Identity::generate().map_err(broken)?.private()),
            paths: offer.paths.clone(),
            is: None,
        };
        known.keys()?;
        Ok(known)
    }

    /// This device's own key for the Space, and the key that the Space must prove to have.
    pub fn keys(&self) -> io::Result<(Identity, sei_crypto::PublicKey)> {
        Ok((
            Identity::from_private(&key(&self.device_key)?),
            key(&self.key)?,
        ))
    }

    /// This Space at the host its present one handed it to.
    fn moved(&self, handoff: &Signed) -> io::Result<Self> {
        let is = (self.is.as_ref()).ok_or_else(|| broken("that Space was never reached"))?;
        let handoff = Handoff::open(handoff, &is.signing)?;
        let to = (handoff.to)
            .filter(|_| handoff.kind == Kind::Move && handoff.space_id == is.space_id)
            .filter(|_| handoff.generation >= is.generation)
            .ok_or_else(|| broken("that does not say where the Space went"))?;
        let relay = self.paths.relay.as_ref().map(|relay| Relay {
            url: relay.url.clone(),
            route: key(&to.keys.signing)
                .map(|key| route(&key))
                .unwrap_or_default(),
        });
        Ok(Self {
            key: to.keys.noise,
            // Until the new host says more, only the relay may know it.
            paths: Paths {
                direct: Vec::new(),
                relay,
            },
            is: Some(Itself {
                space_id: is.space_id.clone(),
                signing: to.keys.signing,
                generation: handoff.generation + 1,
                addressed_at: 0,
            }),
            ..self.clone()
        })
    }

    /// This Space where `notice` says it is now.
    pub fn follow(&self, notice: &Notice) -> io::Result<Self> {
        let mut found = self.clone();
        for handoff in &notice.moves {
            // Those from before the host that is known here say nothing new.
            if let Ok(moved) = found.moved(handoff) {
                found = moved;
            }
        }
        let is = (found.is.as_mut()).ok_or_else(|| broken("that Space was never reached"))?;
        let address = notice.address(&is.signing)?;
        if address.space_id != is.space_id {
            return Err(broken("that is another Space"));
        }
        if (address.generation, address.at) <= (is.generation, is.addressed_at)
            || address.generation < is.generation
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "this machine already knows a newer address of that Space",
            ));
        }
        (is.generation, is.addressed_at) = (address.generation, address.at);
        found.paths = address.paths;
        Ok(found)
    }

    /// What to keep after the Space said of itself what it `is`, and whether it is somewhere else
    /// now. Only the Space can have said it: it was sealed.
    pub fn learned(&self, is: &Value) -> io::Result<(Self, bool)> {
        let mut now = self.clone();
        if let Ok(paths) = serde_json::from_value(is["paths"].clone()) {
            now.paths = paths;
        }
        if let Ok(itself) = serde_json::from_value::<Itself>(is.clone()) {
            let addressed_at = self.is.as_ref().map_or(0, |is| is.addressed_at);
            now.is = Some(Itself {
                addressed_at,
                ..itself
            });
        }
        let moved = serde_json::from_value(is["moved"].clone()).ok();
        if let Some(handoff) = &moved {
            now = now.moved(handoff)?;
        }
        Ok((now, moved.is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notice::{Keys, Request};
    use sei_crypto::Signer;

    #[test]
    fn only_a_move_of_that_space_by_its_host_leads_elsewhere() {
        let host = || (Identity::generate().unwrap(), Signer::generate().unwrap());
        let keys = |(noise, signing): &(Identity, Signer)| Keys {
            noise: BASE64.encode(&noise.public()),
            signing: BASE64.encode(&signing.public()),
        };
        let (now, next, other) = (host(), host(), host());
        let known = Known {
            name: "work".into(),
            key: keys(&now).noise,
            device_key: String::new(),
            paths: Paths {
                direct: vec!["127.0.0.1:1".into()],
                relay: None,
            },
            is: Some(Itself {
                space_id: "spc_one".into(),
                signing: keys(&now).signing,
                generation: 4,
                addressed_at: 0,
            }),
        };
        let handoff = |kind, space_id: &str, generation| Handoff {
            kind,
            space_id: space_id.into(),
            generation,
            to: Some(Request {
                transfer: "one".into(),
                keys: keys(&next),
            }),
            snapshot: String::new(),
        };
        let moved = known
            .moved(&handoff(Kind::Move, "spc_one", 4).sign(&now.1).unwrap())
            .unwrap();
        assert_eq!(moved.key, keys(&next).noise);
        assert!(moved.paths.direct.is_empty());
        for (wrong, signer) in [
            // Whoever got a copy is not the Space.
            (handoff(Kind::Clone, "spc_one", 4), &now),
            (handoff(Kind::Move, "spc_two", 4), &now),
            // From before it came back.
            (handoff(Kind::Move, "spc_one", 3), &now),
            (handoff(Kind::Move, "spc_one", 4), &other),
        ] {
            assert!(known.moved(&wrong.sign(&signer.1).unwrap()).is_err());
        }
    }
}
