//! The Spaces on other machines that this one is paired with, in `$SEI_HOME/spaces.json`. Each
//! knows this machine by a key of its own, so two of them cannot tell that they share a device.
use crate::{
    identity::{self, broken, key, route},
    local::{Connection, LinkError},
    notice::{Handoff, Kind, Notice, Signed},
    offer::{Offer, Paths, Relay},
    remote::{self, Greeting, Pair, Probe, Standing},
};
use data_encoding::BASE64;
use sei_crypto::Identity;
use sei_types::schema::DeviceKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, io, path::Path};

pub const FILE: &str = "spaces.json";

#[derive(Clone, Serialize, Deserialize)]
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

#[derive(Default, Serialize, Deserialize)]
struct File {
    /// The Space that commands use when none is named; none is the one on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    spaces: Vec<Known>,
}

fn read(home: &Path) -> io::Result<File> {
    match identity::read_private(&home.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(File::default()),
        read => read,
    }
}

/// One change at a time, so that two commands do not lose each other's.
fn change<T>(home: &Path, f: impl FnOnce(&mut File) -> io::Result<T>) -> io::Result<T> {
    let home = crate::local::prepare_home(home)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("run/spaces.lock"))?;
    lock.lock()?;
    let mut file = read(&home)?;
    let done = f(&mut file)?;
    identity::write_private(&home.join(FILE), &file, true)?;
    Ok(done)
}

pub fn list(home: &Path) -> io::Result<Vec<Known>> {
    Ok(read(home)?.spaces)
}

fn find(home: &Path, name: &str) -> io::Result<Known> {
    (list(home)?.into_iter().find(|known| known.name == name)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("this machine is not paired with a Space called {name}"),
        )
    })
}

/// Forget a Space here. It goes on knowing this device until that is revoked there.
pub fn remove(home: &Path, name: &str) -> io::Result<()> {
    find(home, name)?;
    change(home, |file| {
        file.spaces.retain(|known| known.name != name);
        file.current.take_if(|current| current == name);
        Ok(())
    })
}

/// The Space that commands use when none is named, if it is another machine's.
pub fn current(home: &Path) -> io::Result<Option<String>> {
    Ok(read(home)?.current)
}

/// Use a Space from now on. `local` is the one on this machine.
pub fn switch(home: &Path, name: &str) -> io::Result<()> {
    let current = match name {
        "local" => None,
        name => Some(find(home, name)?.name),
    };
    change(home, |file| {
        file.current = current;
        Ok(())
    })
}

/// Take over where a paired Space says it is now. Gives the name it has here.
pub fn follow(home: &Path, notice: &Notice) -> io::Result<String> {
    change(home, |file| {
        let mut why = broken("this machine is not paired with that Space");
        for known in &mut file.spaces {
            match known.follow(notice) {
                Ok(moved) => {
                    *known = moved;
                    return Ok(known.name.clone());
                }
                // The others are not that Space at all.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => why = e,
                Err(_) => {}
            }
        }
        Err(why)
    })
}

impl Known {
    fn keys(&self) -> io::Result<(Identity, sei_crypto::PublicKey)> {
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

    fn follow(&self, notice: &Notice) -> io::Result<Self> {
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

    /// Try every way to the Space, and say how each one went.
    async fn dial(&self, greeting: &Greeting) -> Result<Dialled, LinkError> {
        let (me, host) = self.keys()?;
        let (made, probes) = remote::dial(&self.paths, &me, &host, greeting).await;
        Ok(Dialled { made, probes })
    }
}

struct Dialled {
    made: Result<
        (
            remote::Wire<remote::Outgoing>,
            Standing,
            sei_types::schema::DeviceTransport,
        ),
        LinkError,
    >,
    probes: Vec<Probe>,
}

/// Answer an invitation, and remember the Space as `name`.
pub async fn pair(
    home: &Path,
    offer: &Offer,
    name: &str,
    label: &str,
    kind: DeviceKind,
) -> Result<(), LinkError> {
    let me = Identity::generate().map_err(broken)?;
    let known = Known {
        name: name.to_owned(),
        key: offer.key.clone(),
        device_key: BASE64.encode(&*me.private()),
        paths: offer.paths.clone(),
        is: None,
    };
    known.keys()?;
    // Kept before anything is sent: the Space may let this key in although its answer is lost.
    change(home, |file| {
        let taken = || file.spaces.iter().any(|known| known.name == name);
        if name == "local" || name.is_empty() || taken() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("the name {name:?} is taken; choose another one with --name"),
            ));
        }
        file.spaces.push(known.clone());
        Ok(())
    })?;
    let paired = enrol(&known, offer, label, kind).await;
    if paired.is_err() {
        remove(home, name)?;
    }
    paired
}

async fn enrol(
    known: &Known,
    offer: &Offer,
    label: &str,
    kind: DeviceKind,
) -> Result<(), LinkError> {
    let greeting = Greeting {
        pair: Some(Pair {
            offer: offer.offer.clone(),
            token: offer.token.clone(),
            label: label.to_owned(),
            kind,
        }),
    };
    let (mut wire, standing, _) = known.dial(&greeting).await?.made?;
    if standing == Standing::Paired {
        return Ok(());
    }
    match wire.receive().await {
        Ok(answer) => match serde_json::from_value(answer["error"].clone()) {
            Ok(refused) => Err(LinkError::Refused(refused)),
            Err(_) => Ok(()),
        },
        // Whether this key is let in now tells what the lost answer would have.
        Err(_) => known.dial(&Greeting::default()).await?.made.map(|_| ()),
    }
}

/// Connect to the Space called `name`, as its device. It is followed to where it moved.
pub async fn connect(home: &Path, name: &str) -> Result<Connection, LinkError> {
    // More moves than that were not made while a device was away.
    for _ in 0..8 {
        let known = find(home, name)?;
        let connection = reach(&known).await?;
        if !learned(home, &known, &connection.ready)? {
            return Ok(connection);
        }
    }
    Err(LinkError::Unreachable("it moves around".into()))
}

/// Remember what the Space called `name` says about where it is.
pub fn learn(home: &Path, name: &str, is: &Value) -> io::Result<()> {
    learned(home, &find(home, name)?, is).map(drop)
}

/// Returns whether it is somewhere else now.
fn learned(home: &Path, known: &Known, is: &Value) -> io::Result<bool> {
    let mut now = known.clone();
    // Only the Space itself says this: it was sealed.
    if let Ok(paths) = serde_json::from_value(is["paths"].clone()) {
        now.paths = paths;
    }
    if let Ok(itself) = serde_json::from_value::<Itself>(is.clone()) {
        let addressed_at = known.is.as_ref().map_or(0, |is| is.addressed_at);
        now.is = Some(Itself {
            addressed_at,
            ..itself
        });
    }
    let moved = serde_json::from_value(is["moved"].clone()).ok();
    if let Some(handoff) = &moved {
        now = now.moved(handoff)?;
    }
    if (&now.key, &now.paths, &now.is) != (&known.key, &known.paths, &known.is) {
        change(home, |file| {
            let same = |k: &&mut Known| k.name == known.name && k.key == known.key;
            if let Some(found) = file.spaces.iter_mut().find(same) {
                *found = now;
            }
            Ok(())
        })?;
    }
    Ok(moved.is_some())
}

/// Connect to the Space called `name` as a machine that works for it. What comes over that is for
/// [`crate::streams`].
pub async fn join(home: &Path, name: &str) -> Result<tokio::net::UnixStream, LinkError> {
    carried(&find(home, name)?).await.map(|(framed, _)| framed)
}

async fn carried(
    known: &Known,
) -> Result<(tokio::net::UnixStream, sei_types::schema::DeviceTransport), LinkError> {
    let (wire, standing, path) = known.dial(&Greeting::default()).await?.made?;
    if standing != Standing::Paired {
        return Err(LinkError::Unreachable("it only offers to pair".into()));
    }
    let (ours, theirs) = tokio::net::UnixStream::pair()?;
    tokio::spawn(wire.carry(theirs, std::future::pending()));
    Ok((ours, path))
}

async fn reach(known: &Known) -> Result<Connection, LinkError> {
    if known.paths == Paths::default() {
        return Err(LinkError::Unreachable(
            "that Space moved to another machine. Run `sei space link` there, and `sei space add` \
             with that link here"
                .into(),
        ));
    }
    let (ours, path) = carried(known).await?;
    let mut connection = Connection::greet(ours).await?;
    connection.ready["path"] = serde_json::to_value(path).map_err(io::Error::from)?;
    Ok(connection)
}

/// How each way to the Space goes, and how the best one ended.
pub async fn probe(
    home: &Path,
    name: &str,
) -> Result<(Vec<Probe>, Result<Value, LinkError>), LinkError> {
    let known = find(home, name)?;
    let dialled = known.dial(&Greeting::default()).await?;
    let made = dialled
        .made
        .map(|(_, standing, path)| serde_json::json!({ "standing": standing, "path": path }));
    Ok((dialled.probes, made))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{identity::Host, notice::Request};

    #[test]
    fn only_a_move_of_that_space_by_its_host_leads_elsewhere() {
        let host = || {
            let dir = tempfile::tempdir().unwrap();
            Host::open(dir.path()).unwrap()
        };
        let (now, next, other) = (host(), host(), host());
        let known = Known {
            name: "work".into(),
            key: now.keys().noise,
            device_key: String::new(),
            paths: Paths {
                direct: vec!["127.0.0.1:1".into()],
                relay: None,
            },
            is: Some(Itself {
                space_id: "spc_one".into(),
                signing: now.keys().signing,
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
                keys: next.keys(),
            }),
            snapshot: String::new(),
        };
        let moved = known
            .moved(
                &handoff(Kind::Move, "spc_one", 4)
                    .sign(&now.signing)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(moved.key, next.keys().noise);
        assert!(moved.paths.direct.is_empty());
        for (wrong, signer) in [
            // Whoever got a copy is not the Space.
            (handoff(Kind::Clone, "spc_one", 4), &now),
            (handoff(Kind::Move, "spc_two", 4), &now),
            // From before it came back.
            (handoff(Kind::Move, "spc_one", 3), &now),
            (handoff(Kind::Move, "spc_one", 4), &other),
        ] {
            assert!(known.moved(&wrong.sign(&signer.signing).unwrap()).is_err());
        }
    }
}
