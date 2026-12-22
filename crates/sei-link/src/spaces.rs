//! The Spaces on other machines that this one is paired with, in `$SEI_HOME/spaces.json`. Each
//! knows this machine by a key of its own, so two of them cannot tell that they share a device.
use crate::{
    identity::{self, broken, key},
    local::{Connection, LinkError},
    offer::{Offer, Paths},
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
    /// What the Space must prove to be. It never changes on what a connection says.
    pub key: String,
    device_key: String,
    #[serde(flatten)]
    pub paths: Paths,
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    spaces: Vec<Known>,
}

fn read(home: &Path) -> io::Result<File> {
    match identity::read_private(&home.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(File::default()),
        read => read,
    }
}

/// One change at a time, so that two commands do not lose each other's.
fn change<T>(home: &Path, f: impl FnOnce(&mut Vec<Known>) -> io::Result<T>) -> io::Result<T> {
    let home = crate::local::prepare_home(home)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("run/spaces.lock"))?;
    lock.lock()?;
    let mut file = read(&home)?;
    let done = f(&mut file.spaces)?;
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
    change(home, |spaces| {
        spaces.retain(|known| known.name != name);
        Ok(())
    })
}

impl Known {
    fn keys(&self) -> io::Result<(Identity, sei_crypto::PublicKey)> {
        Ok((
            Identity::from_private(&key(&self.device_key)?),
            key(&self.key)?,
        ))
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
    };
    known.keys()?;
    // Kept before anything is sent: the Space may let this key in although its answer is lost.
    change(home, |spaces| {
        if name == "local" || name.is_empty() || spaces.iter().any(|known| known.name == name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("the name {name:?} is taken; choose another one with --name"),
            ));
        }
        spaces.push(known.clone());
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

/// Connect to the Space called `name`, as its device.
pub async fn connect(home: &Path, name: &str) -> Result<Connection, LinkError> {
    let known = find(home, name)?;
    let (wire, standing, path) = known.dial(&Greeting::default()).await?.made?;
    if standing != Standing::Paired {
        return Err(LinkError::Unreachable("it only offers to pair".into()));
    }
    let (ours, theirs) = tokio::net::UnixStream::pair()?;
    tokio::spawn(wire.carry(theirs, std::future::pending()));
    let mut connection = Connection::greet(ours).await?;
    // It says where else it can be reached now. Only the Space itself can: this was sealed.
    if let Ok(paths) = serde_json::from_value::<Paths>(connection.ready["paths"].clone())
        && paths != known.paths
    {
        change(home, |spaces| {
            let found = (spaces.iter_mut()).find(|k| k.name == name && k.key == known.key);
            if let Some(found) = found {
                found.paths = paths;
            }
            Ok(())
        })?;
    }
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
