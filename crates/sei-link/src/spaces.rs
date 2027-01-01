//! The Spaces on other machines that this one is paired with, in `$SEI_HOME/spaces.json`. Each
//! knows this machine by a key of its own, so two of them cannot tell that they share a device.
use crate::{
    frame,
    identity::{self, broken},
    local::{Connection, LinkError, Near},
    notice::Notice,
    offer::Offer,
    peer::{self, Class, Peer, Protocol, Relay, RelayState, Way},
    route::Route,
};
pub use sei_client_core::known::Known;
use sei_types::{error::ErrorCode, schema::DeviceKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

pub const FILE: &str = "spaces.json";
/// The relay that the Owner of a Space has to sign in for. Without that nobody is led to it.
pub const OFFICIAL: &str = "https://relay.sei.dev";
/// Every official relay. A Space that signed in waits at all of them, and shows its certificate to no
/// other one. An earlier version knows the first only.
pub const OFFICIALS: &[&str] = &[OFFICIAL];

/// All that is remembered about Spaces, with the keys for them.
#[derive(Default, Serialize, Deserialize)]
pub struct File {
    /// The Space that commands use when none is named; none is the one on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    spaces: Vec<Known>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    revoking: Vec<Revoking>,
}

/// A device that a Space was to revoke, and that it did not say it has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revoking {
    /// What the Space is called here. [`LOCAL`] is the one on this machine.
    pub space: String,
    pub device_id: String,
    /// What the device was called there, to show it while the Space cannot be asked.
    pub label: String,
    /// Why the Space said no. Else it is not known whether it heard of this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// Which pairing, or which Space on this machine, it was asked of: another one can get the name.
    /// Older records may not have it. They cannot stand in for a known pairing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    of: Option<String>,
}

/// No other Space can have this name.
pub const LOCAL: &str = "local";

/// Where Spaces are remembered: in a folder of Sei's, or where an application wants them.
pub trait Place: Send + Sync {
    fn read(&self) -> io::Result<File>;
    /// One change at a time, so that two of them do not lose each other's.
    fn change(&self, f: &mut dyn FnMut(&mut File) -> io::Result<()>) -> io::Result<()>;
    /// Where processes that use the same keys agree who of them uses a relay. None if there is only
    /// one.
    fn folder(&self) -> io::Result<Option<PathBuf>> {
        Ok(None)
    }
}

impl Place for Path {
    fn read(&self) -> io::Result<File> {
        match identity::read_kept(&self.join(FILE)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(File::default()),
            read => read,
        }
    }

    fn change(&self, f: &mut dyn FnMut(&mut File) -> io::Result<()>) -> io::Result<()> {
        let home = crate::local::prepare_home(self)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(home.join("run/spaces.lock"))?;
        lock.lock()?;
        let mut file = home.read()?;
        f(&mut file)?;
        identity::write_private(&home.join(FILE), &file, true)
    }

    fn folder(&self) -> io::Result<Option<PathBuf>> {
        Ok(Some(crate::local::prepare_home(self)?.join("run")))
    }
}

impl Place for PathBuf {
    fn read(&self) -> io::Result<File> {
        self.as_path().read()
    }

    fn change(&self, f: &mut dyn FnMut(&mut File) -> io::Result<()>) -> io::Result<()> {
        self.as_path().change(f)
    }

    fn folder(&self) -> io::Result<Option<PathBuf>> {
        self.as_path().folder()
    }
}

/// Where an application keeps secrets, such as the keychain of a phone. The text holds the keys of
/// this device, and is to be kept as it is.
pub trait Vault: Send + Sync {
    fn load(&self) -> io::Result<Option<String>>;
    /// In place of what was there. It must be safe when this returns.
    fn save(&self, text: &str) -> io::Result<()>;
}

/// The Spaces in a vault, for one process.
pub struct Kept {
    vault: Box<dyn Vault>,
    one: Mutex<()>,
}

impl Kept {
    pub fn new(vault: impl Vault + 'static) -> Self {
        Self {
            vault: Box::new(vault),
            one: Mutex::default(),
        }
    }
}

impl Place for Kept {
    fn read(&self) -> io::Result<File> {
        match self.vault.load()? {
            None => Ok(File::default()),
            // The parser's message could quote a key.
            Some(text) => {
                serde_json::from_str(&text).map_err(|_| broken("what the vault holds is damaged"))
            }
        }
    }

    fn change(&self, f: &mut dyn FnMut(&mut File) -> io::Result<()>) -> io::Result<()> {
        let _one = self.one.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.read()?;
        f(&mut file)?;
        self.vault.save(&serde_json::to_string(&file)?)
    }
}

fn change<T>(
    home: &(impl Place + ?Sized),
    f: impl FnOnce(&mut File) -> io::Result<T>,
) -> io::Result<T> {
    let (mut f, mut done) = (Some(f), None);
    home.change(&mut |file| {
        done = f.take().map(|f| f(file)).transpose()?;
        Ok(())
    })?;
    done.ok_or_else(|| broken("nothing was changed"))
}

pub fn list(home: &(impl Place + ?Sized)) -> io::Result<Vec<Known>> {
    Ok(home.read()?.spaces)
}

fn find(home: &(impl Place + ?Sized), name: &str) -> io::Result<Known> {
    (list(home)?.into_iter().find(|known| known.name == name)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("this machine is not paired with a Space called {name}"),
        )
    })
}

/// The pairing that somebody goes on with. A name can be given to another Space later, which is not to
/// get what was meant for the first one.
#[derive(Default)]
pub struct Pairing(OnceLock<Known>);

impl Pairing {
    /// What is known of the Space called `name`, which has to be the one of the first time.
    pub fn find(&self, home: &(impl Place + ?Sized), name: &str) -> Result<Known, LinkError> {
        let known = find(home, name)?;
        match known.is_paired_like(self.0.get_or_init(|| known.clone())) {
            true => Ok(known),
            false => Err(LinkError::Refused(peer::error(
                ErrorCode::Conflict,
                &format!("{name} was paired anew meanwhile, so nothing was asked there"),
            ))),
        }
    }
}

/// Forget a Space here. It goes on knowing this device until that is revoked there.
pub fn remove(home: &(impl Place + ?Sized), name: &str) -> io::Result<()> {
    find(home, name)?;
    change(home, |file| {
        file.spaces.retain(|known| known.name != name);
        file.revoking.retain(|one| one.space != name);
        file.current.take_if(|current| current == name);
        Ok(())
    })
}

pub fn revoking(home: &(impl Place + ?Sized)) -> io::Result<Vec<Revoking>> {
    Ok(home.read()?.revoking)
}

/// Remember `one` in place of what was remembered of that device, and say whether that was done: not if
/// its Space was forgotten.
pub fn remember(home: &(impl Place + ?Sized), one: &Revoking) -> io::Result<bool> {
    change(home, |file| {
        let known = (file.spaces.iter()).any(|known| {
            known.name == one.space && one.of.is_some() && known.pairing_id().ok() == one.of
        });
        if !known && one.space != LOCAL {
            return Ok(false);
        }
        file.revoking.retain(|old| !old.is_of(one));
        file.revoking.push(one.clone());
        Ok(true)
    })
}

/// The Space said no, unless this was settled or given up meanwhile.
pub fn refused(home: &(impl Place + ?Sized), one: &Revoking, why: &str) -> io::Result<()> {
    change(home, |file| {
        if let Some(kept) = file.revoking.iter_mut().find(|old| old.is_of(one)) {
            kept.refused = Some(why.to_owned());
        }
        Ok(())
    })
}

/// It is revoked, or nobody wants that any more.
pub fn settled(home: &(impl Place + ?Sized), one: &Revoking) -> io::Result<()> {
    change(home, |file| {
        file.revoking.retain(|old| !old.is_of(one));
        Ok(())
    })
}

impl Revoking {
    pub fn new(space: &str, of: Option<String>, device_id: &str, label: &str) -> Self {
        Self {
            space: space.to_owned(),
            device_id: device_id.to_owned(),
            label: label.to_owned(),
            refused: None,
            of,
        }
    }

    fn is_of(&self, other: &Self) -> bool {
        self.of == other.of && self.space == other.space && self.device_id == other.device_id
    }
}

/// The Space that commands use when none is named, if it is another machine's.
pub fn current(home: &Path) -> io::Result<Option<String>> {
    Ok(home.read()?.current)
}

/// Use a Space from now on. `local` is the one on this machine.
pub fn switch(home: &Path, name: &str) -> io::Result<()> {
    let current = match name {
        LOCAL => None,
        name => Some(find(home, name)?.name),
    };
    change(home, |file| {
        file.current = current;
        Ok(())
    })
}

/// Take over where a paired Space says it is now. Gives the name it has here.
pub fn follow(home: &(impl Place + ?Sized), notice: &Notice) -> io::Result<String> {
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

/// The relays to look for the Space at. Only the Space names them: a device goes to no relay by
/// itself.
fn relays(known: &Known) -> Vec<Relay> {
    let grant = known.relay_grant();
    let at = |url: &String| Relay::new(url.clone(), grant.map(str::to_owned));
    known.paths.relays().map(at).collect()
}

/// The same without any relay.
async fn directly(
    home: &(impl Place + ?Sized),
    known: &Known,
    protocol: Protocol,
) -> Result<peer::Connection, LinkError> {
    let (key, host) = known.endpoint_keys()?;
    let direct = known.paths.addresses.clone();
    if direct.is_empty() {
        let why = "no address leads to that Space directly, as far as is known here";
        return Err(LinkError::Unreachable(why.into()));
    }
    let route = Route {
        key,
        host,
        direct,
        folder: home.folder()?,
        relays: Vec::new(),
    };
    route.take(protocol).await
}

/// The connection of this process to the Space, made if there is none.
async fn reach(
    home: &(impl Place + ?Sized),
    known: &Known,
    protocol: Protocol,
) -> Result<peer::Connection, LinkError> {
    let (key, host) = known.endpoint_keys()?;
    let relays = relays(known);
    let direct = known.paths.addresses.clone();
    if direct.is_empty() && relays.is_empty() {
        return Err(LinkError::Unreachable(
            "no address of that Space is known here, such as after it moved to another machine. \
             Run `sei space link` where it is now, and `sei space add` with that link here"
                .into(),
        ));
    }
    if relays.is_empty() {
        let made = directly(home, known, protocol).await;
        return made.map_err(|e| match e {
            LinkError::Unreachable(why) => LinkError::Unreachable(format!(
                "{why}. It uses no relay, as far as is known here, so it was only looked for on the \
                 local network and Tailscale. Go back there, or run `sei relay login` on its machine \
                 and then `sei space retry {}` here. If it has a relay of your own, `sei space link` \
                 there gives a link that leads this device to it",
                known.name
            )),
            e => e,
        });
    }
    let route = Route {
        key,
        host,
        direct,
        folder: home.folder()?,
        relays,
    };
    route.take(protocol).await.map_err(|e| match e {
        // What lets a device in there is good for minutes, by the clock of the Space's machine.
        LinkError::TurnedAway(why) if protocol == Protocol::Pair => LinkError::TurnedAway(format!(
            "{why}. If the invitation is less than 5 minutes old, the clock of the Space's machine \
             may be wrong"
        )),
        e => e,
    })
}

/// Answer an invitation, and remember the Space as `name`.
pub async fn pair(
    home: &(impl Place + ?Sized),
    offer: &Offer,
    name: &str,
    label: &str,
    kind: DeviceKind,
) -> Result<(), LinkError> {
    let known = Known::new(name, offer)?;
    // Kept before anything is sent: the Space may let this key in although its answer is lost.
    let before = change(home, |file| {
        let there = file.spaces.iter().position(|known| known.name == name);
        // One from before keys changed is of no use, so this takes its place.
        let taken = there.is_some_and(|at| !file.spaces[at].endpoint.is_empty());
        if name == LOCAL || name.is_empty() || taken {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("the name {name:?} is taken; choose another one with --name"),
            ));
        }
        let before = there.map(|at| file.spaces.remove(at));
        file.spaces.push(known.clone());
        Ok(before)
    })?;
    match enrol(home, &known, offer, label, kind).await {
        Ok(is) => learned(home, &known, &is).map(drop).map_err(Into::into),
        Err(e) => {
            change(home, |file| {
                file.spaces.retain(|known| known.name != name);
                file.spaces.extend(before);
                Ok(())
            })?;
            Err(e)
        }
    }
}

/// Use the invitation up. Returns what the Space says of itself.
async fn enrol(
    home: &(impl Place + ?Sized),
    known: &Known,
    offer: &Offer,
    label: &str,
    kind: DeviceKind,
) -> Result<Value, LinkError> {
    let ask = serde_json::to_vec(&offer.pair(label, kind)).map_err(io::Error::from)?;
    let once = async || {
        let over = reach(home, known, Protocol::Pair).await?;
        let answer = async {
            let mut stream = over.open(Class::Control).await?;
            frame::write_body(&mut stream, &ask).await?;
            Ok(frame::read_body(&mut stream).await?)
        };
        let answer: Result<_, LinkError> = answer.await;
        let answer = match answer {
            Ok(Some(answer)) => answer,
            Err(LinkError::Refused(e)) => return Err(LinkError::Refused(e)),
            // The connection knows why, and what went through it does not.
            _ => match over.closed().await {
                why @ (LinkError::Refused(_) | LinkError::TurnedAway(_)) => return Err(why),
                _ => return Ok(None),
            },
        };
        over.close();
        let answer: Value = serde_json::from_slice(&answer).map_err(io::Error::from)?;
        match serde_json::from_value(answer["error"].clone()) {
            Ok(refused) => Err(LinkError::Refused(refused)),
            Err(_) => Ok(Some(answer)),
        }
    };
    // A key that was let in is told so again, so asking once more settles what a lost answer said.
    for _ in 0..2 {
        if let Some(answer) = once().await? {
            return Ok(answer);
        }
    }
    Err(LinkError::Unreachable("its answer was lost twice".into()))
}

/// Connect to the Space called `name`, as its device. It is followed to where it moved.
pub async fn connect(home: &(impl Place + ?Sized), name: &str) -> Result<Connection, LinkError> {
    connect_for(home, name, &Pairing::default(), Class::Control).await
}

/// The same for one that goes on with a pairing, and for what is not to hold up the rest.
pub async fn connect_for(
    home: &(impl Place + ?Sized),
    name: &str,
    pairing: &Pairing,
    class: Class,
) -> Result<Connection, LinkError> {
    let mut why = LinkError::Unreachable("it moves around".into());
    // More moves than that were not made while a device was away.
    for _ in 0..8 {
        let known = pairing.find(home, name)?;
        let over = reach(home, &known, Protocol::Client).await?;
        let greeted = async { Connection::greet(stream(&over, class).await?, over.clone()).await };
        let connection = match greeted.await {
            Ok(connection) => connection,
            Err(LinkError::Refused(e)) if e.code != ErrorCode::DaemonShuttingDown => {
                return Err(LinkError::Refused(e));
            }
            Err(why @ LinkError::TurnedAway(_)) => return Err(why),
            // It ended before anything was asked, as when the Space just opens itself again.
            Err(e) if over.is_closed() => {
                why = e;
                tokio::time::sleep(peer::PAUSE).await;
                continue;
            }
            Err(e) => return Err(e),
        };
        let now = learned(home, &known, &connection.ready)?;
        // Another relay, or another grant for it, takes a new connection. This one would end under
        // whoever uses it once somebody asks for that.
        if now.endpoint == known.endpoint && relays(&now) == relays(&known) {
            return Ok(connection);
        }
    }
    Err(why)
}

/// Look for the Space called `name` at the relays in `official` too, once, because somebody asked for
/// that, and remember what it says about where it is. No device goes there by itself: the Space may
/// have signed in there while this device was away, and those relays learn of this device now.
pub async fn retry(
    home: &(impl Place + ?Sized),
    name: &str,
    pairing: &Pairing,
    official: &[impl AsRef<str>],
) -> Result<(), LinkError> {
    let known = pairing.find(home, name)?;
    let mut there = known.clone();
    let mut official = official.iter().map(|url| url.as_ref().to_owned());
    there.paths.relay_url = official.next();
    there.paths.other_relays = official.collect();
    let found = async {
        let over = reach(home, &there, Protocol::Client).await?;
        Connection::greet(stream(&over, Class::Control).await?, over.clone()).await
    };
    let found = found.await.map_err(|e| match e {
        LinkError::Unreachable(why) if known.paths.relay_url.is_none() => LinkError::Unreachable(
            format!("{why}. Its machine is off, or `sei relay login` was not run there"),
        ),
        e => e,
    })?;
    learned(home, &known, &found.ready).map(drop)?;
    Ok(())
}

/// Remember what a Space says about where it is, over a connection that began when `known` was known.
pub fn learn(home: &Path, known: &Known, is: &Value) -> io::Result<()> {
    learned(home, known, is).map(drop)
}

/// Returns what is known now.
fn learned(home: &(impl Place + ?Sized), known: &Known, is: &Value) -> io::Result<Known> {
    let (mut now, _) = known.learned(is)?;
    if now != *known {
        now = change(home, |file| {
            if let Some(found) = file.spaces.iter_mut().find(|k| k.name == known.name) {
                now = now.or_newer(known, found);
                found.clone_from(&now);
            }
            Ok(now)
        })?;
    }
    Ok(now)
}

/// Open a stream to the Space called `name` without a greeting, to say HTTP.
pub async fn join(
    home: &(impl Place + ?Sized),
    name: &str,
    pairing: &Pairing,
    class: Class,
) -> Result<Near, LinkError> {
    let over = reach(home, &pairing.find(home, name)?, Protocol::Client).await?;
    stream(&over, class).await
}

/// A new stream on `over`, as a connection within this machine.
async fn stream(over: &peer::Connection, class: Class) -> Result<Near, LinkError> {
    let (stream, over) = (over.open(class).await?, over.clone());
    let (ours, mut theirs) = Near::pair()?;
    tokio::spawn(async move {
        let _ = over.carry(stream, &mut theirs).await;
        over.leave().await;
        // Only now: a command waits for this before it ends.
        drop(theirs);
    });
    Ok(ours)
}

/// Connect to the Space called `name` as a machine that works for it, for [`crate::streams`]. Also
/// gives what was known of it then, for [`learn`].
///
/// `turned` is how the Space was known when a relay decided against this machine. As long as that stays
/// so, no relay is asked: nobody sits here who would hear of it, and it would go on for ever.
pub async fn work(
    home: &(impl Place + ?Sized),
    name: &str,
    turned: &mut Option<Known>,
) -> Result<(peer::Connection, Known), LinkError> {
    let known = find(home, name)?;
    if turned
        .as_ref()
        .is_some_and(|then| relays(then) == relays(&known))
    {
        return Ok((directly(home, &known, Protocol::Worker).await?, known));
    }
    *turned = None;
    let made = reach(home, &known, Protocol::Worker).await;
    if let Err(LinkError::TurnedAway(_)) = made {
        *turned = Some(known.clone());
    }
    Ok((made?, known))
}

/// One way to a Space, and what became of it.
pub struct Probe {
    pub way: Way,
    pub address: String,
    pub result: String,
}

/// Try each way to the Space by itself, and then connect to it. Gives the way that this took.
pub async fn probe(
    home: &Path,
    name: &str,
) -> Result<(Vec<Probe>, Result<Option<Way>, LinkError>), LinkError> {
    let known = find(home, name)?;
    let (key, host) = known.endpoint_keys()?;
    let direct = known.paths.addresses.iter().map(|at| async {
        let result = match peer::answers(&host, *at).await {
            true => "answers",
            false => "does not answer",
        };
        Probe {
            way: peer::way(at.ip()),
            address: at.to_string(),
            result: result.into(),
        }
    });
    let mut probes = futures_util::future::join_all(direct).await;
    let relays = relays(&known);
    for relay in relays.clone() {
        let address = relay.url.clone();
        let folder = home.folder()?;
        let peer = Peer::shared_among(&key, folder.as_deref(), Some(relay), &relays).await?;
        let result = match peer.relay_answer().await {
            RelayState::Connected => "lets this device in".into(),
            RelayState::Refused(why) => format!("does not let this device in: {why}"),
            RelayState::Off => "is in use by another `sei` on this computer".into(),
            RelayState::Failed(why) => format!("does not answer: {why}"),
            RelayState::Connecting => "does not answer".into(),
        };
        probes.push(Probe {
            way: Way::Relay,
            address,
            result,
        });
    }
    let made = connect(home, name).await.map(|made| made.way());
    Ok((probes, made))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Memory(Mutex<Option<String>>);

    impl Vault for Memory {
        fn load(&self) -> io::Result<Option<String>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save(&self, text: &str) -> io::Result<()> {
            *self.0.lock().unwrap() = Some(text.to_owned());
            Ok(())
        }
    }

    /// Another request may have been answered first, or the name may be another Space's by then.
    #[test]
    fn a_late_no_brings_nothing_back() {
        let home = Kept::new(Memory::default());
        let endpoint = sei_crypto::Signer::generate().unwrap().public();
        let offer = Offer {
            endpoint: data_encoding::BASE64.encode(&endpoint),
            ..Offer::default()
        };
        let pair = || {
            let known = Known::new("work", &offer).unwrap();
            let of = known.pairing_id().unwrap();
            change(&home, |file| {
                file.spaces.push(known);
                Ok(())
            })
            .unwrap();
            Revoking::new("work", Some(of), "dev_phone", "phone")
        };
        let left = || revoking(&home).unwrap();
        let first = pair();
        assert!(remember(&home, &first).unwrap());
        refused(&home, &first, "no").unwrap();
        assert_eq!(left()[0].refused.as_deref(), Some("no"));
        settled(&home, &first).unwrap();
        refused(&home, &first, "no").unwrap();
        assert_eq!(left(), []);

        assert!(remember(&home, &first).unwrap());
        remove(&home, "work").unwrap();
        let second = pair();
        refused(&home, &first, "no").unwrap();
        assert!(!remember(&home, &first).unwrap());
        assert_eq!(left(), []);
        assert!(remember(&home, &second).unwrap());
        refused(&home, &first, "no").unwrap();
        settled(&home, &first).unwrap();
        // An old record without a pairing must not settle a new request.
        settled(&home, &Revoking::new("work", None, "dev_phone", "phone")).unwrap();
        assert_eq!(left(), [second]);
    }
}
