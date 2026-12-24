//! The Spaces on other machines that this one is paired with, in `$SEI_HOME/spaces.json`. Each
//! knows this machine by a key of its own, so two of them cannot tell that they share a device.
use crate::{
    identity::{self, broken},
    local::{Connection, LinkError},
    notice::Notice,
    offer::{Offer, Paths},
    remote::{self, Greeting, Probe, Standing},
};
pub use sei_client_core::known::Known;
use sei_types::schema::DeviceKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, io, path::Path};

pub const FILE: &str = "spaces.json";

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

/// Try every way to the Space, and say how each one went.
async fn dial(known: &Known, greeting: &Greeting) -> Result<Dialled, LinkError> {
    let (me, host) = known.keys()?;
    let (made, probes) = remote::dial(&known.paths, &me, &host, greeting).await;
    Ok(Dialled { made, probes })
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
    let known = Known::new(name, offer)?;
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
    let greeting = offer.greeting(label, kind);
    let (mut wire, standing, _) = dial(known, &greeting).await?.made?;
    if standing == Standing::Paired {
        return Ok(());
    }
    match wire.receive().await {
        Ok(answer) => match serde_json::from_value(answer["error"].clone()) {
            Ok(refused) => Err(LinkError::Refused(refused)),
            Err(_) => Ok(()),
        },
        // Whether this key is let in now tells what the lost answer would have.
        Err(_) => dial(known, &Greeting::default()).await?.made.map(|_| ()),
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
    let (now, moved) = known.learned(is)?;
    if now != *known {
        change(home, |file| {
            let same = |k: &&mut Known| k.name == known.name && k.key == known.key;
            if let Some(found) = file.spaces.iter_mut().find(same) {
                *found = now;
            }
            Ok(())
        })?;
    }
    Ok(moved)
}

/// Connect to the Space called `name` without a greeting: as a machine that works for it, for
/// [`crate::streams`], or to say HTTP.
pub async fn join(home: &Path, name: &str) -> Result<tokio::net::UnixStream, LinkError> {
    carried(&find(home, name)?).await.map(|(framed, _)| framed)
}

async fn carried(
    known: &Known,
) -> Result<(tokio::net::UnixStream, sei_types::schema::DeviceTransport), LinkError> {
    let (wire, standing, path) = dial(known, &Greeting::default()).await?.made?;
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
    let dialled = dial(&known, &Greeting::default()).await?;
    let made = dialled
        .made
        .map(|(_, standing, path)| serde_json::json!({ "standing": standing, "path": path }));
    Ok((dialled.probes, made))
}
