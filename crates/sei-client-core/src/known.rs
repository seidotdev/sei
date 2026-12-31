//! What a device keeps of a Space it is paired with.
use crate::{
    keys::{broken, key},
    notice::{Handoff, Kind, Notice, Signed},
    offer::{Offer, Paths},
};
use data_encoding::BASE64;
use sei_crypto::Signer;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Known {
    pub name: String,
    device_key: String,
    /// What the Space must prove to be. Only a statement signed by its host changes it. Empty if this
    /// device was paired by a version whose keys are of no use any more.
    #[serde(default)]
    pub endpoint: String,
    /// Has the Space's relay let this device in, for good. Only the Space's host makes them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grant: Option<String>,
    /// The same for whoever has it, and for minutes only: from an invitation or an address link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provisional: Option<String>,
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
    /// Since when the Space has been where it is known to be, by the clock of its host. One of an
    /// earlier version does not say so in its greeting.
    #[serde(default)]
    addressed_at: i64,
}

impl Known {
    /// A Space that `offer` invites to, with a new key of this device's for it alone.
    pub fn new(name: &str, offer: &Offer) -> io::Result<Self> {
        if offer.endpoint.is_empty() {
            return Err(broken(
                "that Space runs an earlier version of Sei, so this one cannot reach it. Upgrade it \
                 there, and make a new invitation",
            ));
        }
        let known = Self {
            name: name.to_owned(),
            device_key: BASE64.encode(&*Signer::generate().map_err(broken)?.private()),
            endpoint: offer.endpoint.clone(),
            grant: None,
            provisional: offer.grant.clone(),
            paths: offer.paths.clone(),
            is: None,
        };
        known.endpoint_keys()?;
        Ok(known)
    }

    /// This device's own private key for the Space, and the key that whoever answers must hold.
    pub fn endpoint_keys(&self) -> io::Result<([u8; 32], sei_crypto::PublicKey)> {
        if self.endpoint.is_empty() {
            return Err(broken(
                "this device was paired by an earlier version, so it has to be paired once more. \
                 On the Space's machine, `sei device list` shows its ID",
            ));
        }
        Ok((key(&self.device_key)?, key(&self.endpoint)?))
    }

    /// What to show the Space's relay.
    pub fn relay_grant(&self) -> Option<&str> {
        self.grant.as_deref().or(self.provisional.as_deref())
    }

    /// This Space at the host its present one handed it to.
    fn moved(&self, handoff: &Signed) -> io::Result<Self> {
        let is = (self.is.as_ref()).ok_or_else(|| broken("that Space was never reached"))?;
        let handoff = Handoff::open(handoff, &is.signing)?;
        let to = (handoff.to)
            .filter(|_| handoff.kind == Kind::Move && handoff.space_id == is.space_id)
            .filter(|_| handoff.generation >= is.generation)
            // One from before there were such keys leads to a host that is not known here.
            .filter(|to| key(&to.keys.endpoint).is_ok())
            .ok_or_else(|| broken("that does not say where the Space went"))?;
        Ok(Self {
            endpoint: to.keys.endpoint,
            // Those of the old host open nothing for the new one, which has to say the rest. Until
            // then no relay leads there.
            grant: None,
            provisional: None,
            paths: Paths {
                addresses: to.addresses,
                ..Paths::default()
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
        found.provisional.clone_from(&notice.grant);
        Ok(found)
    }

    /// What to keep after the Space said of itself what it `is`, and whether it is somewhere else
    /// now. Only the Space can have said it: it was sealed.
    pub fn learned(&self, is: &Value) -> io::Result<(Self, bool)> {
        let mut now = self.clone();
        if let Ok(paths) = serde_json::from_value(is["paths"].clone()) {
            now.paths = paths;
        }
        if let Some(grant) = is["grant"].as_str() {
            now.grant = Some(grant.to_owned());
            now.provisional = None;
        }
        if let Ok(mut itself) = serde_json::from_value::<Itself>(is.clone()) {
            if itself.addressed_at == 0 {
                itself.addressed_at = self.is.as_ref().map_or(0, |is| is.addressed_at);
            }
            now.is = Some(itself);
        }
        let moved = serde_json::from_value(is["moved"].clone()).ok();
        if let Some(handoff) = &moved {
            now = now.moved(handoff)?;
        }
        Ok((now, moved.is_some()))
    }

    /// Which Space it says it is: the same on every device, also after it moved.
    pub fn space_id(&self) -> Option<&str> {
        self.is.as_ref().map(|is| is.space_id.as_str())
    }

    /// Whether both are from one pairing, wherever the Space moved since. Each pairing has a key of
    /// its own.
    pub fn is_paired_like(&self, other: &Self) -> bool {
        self.device_key == other.device_key
    }

    /// What tells this pairing from any other, and is no secret.
    pub fn pairing_id(&self) -> io::Result<String> {
        let ours = Signer::from_private(&key(&self.device_key)?);
        Ok(BASE64.encode(&ours.public()))
    }

    /// Which of the two to keep: this, learned by a connection that began when `before` was known, or
    /// what is `kept` by now. Something else may have learned more in the meantime, or paired anew.
    pub fn or_newer(self, before: &Self, kept: &Self) -> Self {
        let age = |known: &Self| (known.is.as_ref()).map(|is| (is.generation, is.addressed_at));
        let same = kept.is_paired_like(before) && kept.endpoint == before.endpoint;
        // If nothing did, this is newer whatever the clock of the host says.
        match kept == before || same && age(&self) >= age(kept) {
            true => self,
            false => kept.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notice::{Address, Keys, Request};
    use serde_json::json;

    #[test]
    fn what_the_space_said_last_is_not_undone_by_what_is_older() {
        let (transport, signing) = (Signer::generate().unwrap(), Signer::generate().unwrap());
        let at = |port: u16| Paths {
            addresses: vec![([127, 0, 0, 1], port).into()],
            ..Paths::default()
        };
        let known: Known = serde_json::from_value(json!({
            "name": "work", "device_key": "", "endpoint": BASE64.encode(&transport.public()),
            "addresses": at(1).addresses,
        }))
        .unwrap();
        let says = |port, since: Option<i64>| {
            json!({
                "space_id": "spc_one", "signing": BASE64.encode(&signing.public()),
                "generation": 1, "paths": at(port), "addressed_at": since,
            })
        };
        let hears = |known: &Known, port, since| known.learned(&says(port, since)).unwrap().0;
        let link = |port, at_ms| {
            let address = Address {
                space_id: "spc_one".into(),
                generation: 1,
                at: at_ms,
                paths: at(port),
            };
            Notice::new(vec![], &address, &signing, None).unwrap()
        };
        let known = hears(&known, 1, Some(10));

        let later = hears(&known, 3, Some(30));
        assert!(later.follow(&link(2, 20)).is_err());
        assert_eq!(later.follow(&link(4, 40)).unwrap().paths, at(4));
        // It went to 2 and came back while this device was away.
        assert!(hears(&known, 1, Some(30)).follow(&link(2, 20)).is_err());

        // An earlier version says no time, so what is known of it stays.
        let mut old = says(5, None);
        old.as_object_mut().unwrap().remove("addressed_at");
        let old = later.learned(&old).unwrap().0;
        assert_eq!(old.paths, at(5));
        assert!(old.follow(&link(2, 20)).is_err());

        // Two connections at the same time, and the one that heard less is done last.
        let slow = hears(&known, 2, Some(20));
        assert!(slow.or_newer(&known, &later) == later);
        assert!(later.clone().or_newer(&known, &hears(&known, 2, Some(20))) == later);
        // It was paired anew, so what the connection of before says is not for that.
        let anew = Known {
            device_key: "another".into(),
            is: None,
            ..known.clone()
        };
        assert!(later.clone().or_newer(&known, &anew) == anew);
        // The clock of the host was put back. What it says now is still what holds.
        let back = hears(&later, 6, Some(5));
        assert_eq!(back.or_newer(&later, &later).paths, at(6));
    }

    #[test]
    fn only_a_move_of_that_space_by_its_host_leads_elsewhere() {
        let host = || (Signer::generate().unwrap(), Signer::generate().unwrap());
        let keys = |(transport, signing): &(Signer, Signer)| Keys {
            endpoint: BASE64.encode(&transport.public()),
            signing: BASE64.encode(&signing.public()),
        };
        let (now, next, other) = (host(), host(), host());
        let known = Known {
            name: "work".into(),
            device_key: String::new(),
            endpoint: keys(&now).endpoint,
            grant: Some("of the old host".into()),
            provisional: None,
            paths: Paths {
                addresses: vec!["127.0.0.1:1".parse().unwrap()],
                relay_url: Some("https://relay.example".into()),
                other_relays: vec!["https://other.example".into()],
            },
            is: Some(Itself {
                space_id: "spc_one".into(),
                signing: keys(&now).signing,
                generation: 4,
                addressed_at: 0,
            }),
        };
        let there = vec!["192.168.1.2:7345".parse().unwrap()];
        let handoff = |kind, space_id: &str, generation| Handoff {
            kind,
            space_id: space_id.into(),
            generation,
            to: Some(Request {
                transfer: "one".into(),
                keys: keys(&next),
                addresses: there.clone(),
                telemetry: None,
            }),
            snapshot: String::new(),
        };
        let moved = known
            .moved(&handoff(Kind::Move, "spc_one", 4).sign(&now.1).unwrap())
            .unwrap();
        assert_eq!(moved.endpoint, keys(&next).endpoint);
        assert_eq!(
            (&moved.paths.addresses, moved.paths.relays().next()),
            (&there, None)
        );
        assert!(moved.relay_grant().is_none());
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
