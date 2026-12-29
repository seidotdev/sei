//! Use Sei from an application: the Space on this machine, or one this machine is paired with.
//!
//! What was paired is kept in a folder, in a file that only its owner can read. The `sei` command
//! uses the same file in `~/.sei`, so an application that names that folder shares its Spaces.
#[cfg(feature = "uniffi")]
mod ffi;

use http_body_util::{BodyExt, Full};
pub use hyper::{
    body::{Bytes, Incoming},
    http,
};
use hyper::{client::conn::http1::SendRequest, upgrade::Upgraded};
use hyper_util::rt::TokioIo;
use sei_client_core::{
    backoff,
    follow::{Follow, Next},
    rpc::Heard,
};
pub use sei_client_core::{follow::Seen, push};
pub use sei_link::spaces::{Revoking, Vault};
use sei_link::{
    local::{self, Connection, LinkError},
    notice,
    offer::Offer,
    peer::{self, Class},
    spaces::{self, Pairing},
};
use sei_types::error::ErrorCode;
pub use sei_types::schema::DeviceKind;
use serde_json::Value;
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, SystemTime},
};
use tokio::{io::copy_bidirectional, net::TcpListener, sync::mpsc, task::JoinSet};

#[cfg(feature = "uniffi")]
uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Error))]
pub enum Error {
    /// The Space said no. `code` is one of its error codes, such as `SCOPE_FORBIDDEN`.
    #[error("{why}")]
    Refused {
        code: String,
        why: String,
        /// JSON.
        details: Option<String>,
    },
    /// It did not answer. A change that was asked for without a key may have been made or not.
    #[error("{why}")]
    Unreachable { why: String },
    /// Something is wrong on this side, such as a name that is taken.
    #[error("{why}")]
    Local { why: String },
}

impl From<LinkError> for Error {
    fn from(e: LinkError) -> Self {
        match e {
            LinkError::Refused(e) => Self::Refused {
                code: serde_json::to_value(e.code)
                    .ok()
                    .and_then(|code| code.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                why: e.message,
                details: e.details.map(|details| details.to_string()),
            },
            LinkError::Io(e) => Self::Local { why: e.to_string() },
            e => Self::Unreachable { why: e.to_string() },
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Local { why: e.to_string() }
    }
}

/// How often a request with a key is asked again after its connection was lost: for 8 seconds.
const TRIES: u32 = 5;
/// What a follower may leave unread before the Space has to wait.
const UNREAD: usize = 256;

/// A key for one change. The same change asked for again with it is made once.
pub fn new_key() -> String {
    ulid::Ulid::generate().to_string()
}

/// Answer the invitation `link`, and remember the Space in `dir` as `name`. `label` is what the
/// Space calls this device.
pub async fn pair(
    dir: &Path,
    link: &str,
    name: &str,
    label: &str,
    kind: DeviceKind,
) -> Result<(), Error> {
    Ok(spaces::pair(dir, &Offer::parse(link)?, name, label, kind).await?)
}

/// Take over the new address of a Space that is remembered in `dir`, from a link that its Owner made
/// with `sei space link`. Gives the name it has there. It stays paired as it was.
pub fn find_again(dir: &Path, link: &str) -> Result<String, Error> {
    Ok(spaces::follow(dir, &notice::decode(notice::LINK, link)?)?)
}

/// Say that this device changed networks or woke up. An application for a phone calls this when the
/// system tells it so: nothing else notices there, and the connections would go on where they were.
pub async fn network_change() {
    peer::network_change().await;
}

/// The names of the Spaces that are remembered in `dir`.
pub fn paired(dir: &Path) -> Result<Vec<String>, Error> {
    Ok(spaces::list(dir)?.into_iter().map(|s| s.name).collect())
}

/// A Space that this device is paired with.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct Paired {
    /// What it is called here.
    pub name: String,
    /// Which one it says it is: the same on every device, also after it moved. Keep this, and not the
    /// name, with what belongs to the Space, such as a draft or a link. `None` before it answered.
    pub space_id: Option<String>,
}

fn all(place: &(impl spaces::Place + ?Sized)) -> Result<Vec<Paired>, Error> {
    let spaces = spaces::list(place)?.into_iter();
    Ok(spaces
        .map(|known| Paired {
            space_id: known.space_id().map(str::to_owned),
            name: known.name,
        })
        .collect())
}

/// The Spaces that are remembered in `dir`. None of them is asked.
pub fn spaces(dir: &Path) -> Result<Vec<Paired>, Error> {
    all(dir)
}

/// The devices that Spaces were asked to revoke with [`Client::revoke`], and did not say they have. This
/// also holds after the application started again.
pub fn revoking(dir: &Path) -> Result<Vec<Revoking>, Error> {
    Ok(spaces::revoking(dir)?)
}

/// Forget a Space in `dir`, and what it was still to revoke. The Space goes on knowing this device until that is revoked there.
pub fn forget(dir: &Path, name: &str) -> Result<(), Error> {
    Ok(spaces::remove(dir, name)?)
}

/// What became of a request to revoke a device.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum Revoked {
    Yes,
    /// The Space said no, so the device still gets in.
    Refused {
        why: String,
    },
    /// The Space did not answer. It may have heard, or not.
    Unknown {
        why: String,
    },
}

/// One Space. Requests can be made at the same time. Once it was used it stays with that one: if the
/// name or the folder is another one's later, everything fails with `CONFLICT` and nothing is asked there.
#[derive(Clone)]
pub struct Client {
    to: Arc<To>,
    idle: Arc<Mutex<Vec<Connection>>>,
    http: Arc<Mutex<Pool>>,
}

/// A connection whose last answer was read to its end, what it is for, and when that was. A machine
/// that slept counts too, so this is the time of day.
type Idle = (SendRequest<Full<Bytes>>, Class, SystemTime);

/// The connections that wait to be used again. When one is lost, the others most likely ended with
/// it. A new generation begins then, and nothing of an older one is used again, also not what is only
/// given back later.
#[derive(Default)]
struct Pool {
    generation: u64,
    idle: Vec<Idle>,
}

/// How long one is used again. The Space lets go of it later.
const KEPT: Duration = Duration::from_secs(15);
const MOST_KEPT: usize = 4;

enum To {
    /// The one that the folder itself holds, on this machine.
    Here(PathBuf, OnceLock<Local>),
    In(PathBuf, String, Pairing),
    Kept(Arc<spaces::Kept>, String, Pairing),
}

/// Which Space a folder of this machine held.
struct Local {
    /// Older daemons do not say this. Keep the first ID that one does give us.
    space: OnceLock<String>,
    home: Value,
}

impl Local {
    fn changed() -> LinkError {
        LinkError::Refused(sei_types::error::SeiError {
            code: ErrorCode::Conflict,
            message: "another Space is in that folder now, so nothing was asked there".into(),
            retryable: false,
            details: None,
        })
    }

    fn pin(is: &OnceLock<Self>, home: Value) -> Result<&Self, LinkError> {
        let first = is.get_or_init(|| Local {
            space: OnceLock::new(),
            home: home.clone(),
        });
        if first.home != home {
            return Err(Self::changed());
        }
        Ok(first)
    }

    fn check(is: &OnceLock<Self>, ready: &Value) -> Result<(), LinkError> {
        let first = Self::pin(is, ready["home"].clone())?;
        match ready["space_id"].as_str() {
            Some(id) if first.space.get_or_init(|| id.to_owned()) == id => Ok(()),
            None if first.space.get().is_none() => Ok(()),
            _ => Err(Self::changed()),
        }
    }
}

/// The Spaces of an application that keeps them, and the keys for them, itself.
#[derive(Clone)]
pub struct Kept(Arc<spaces::Kept>);

impl Kept {
    /// Only one of these at a time may use the same vault.
    pub fn new(vault: impl Vault + 'static) -> Self {
        Self(Arc::new(spaces::Kept::new(vault)))
    }

    /// As [`pair`] does.
    pub async fn pair(
        &self,
        link: &str,
        name: &str,
        label: &str,
        kind: DeviceKind,
    ) -> Result<(), Error> {
        Ok(spaces::pair(&*self.0, &Offer::parse(link)?, name, label, kind).await?)
    }

    /// As [`find_again`] does.
    pub fn find_again(&self, link: &str) -> Result<String, Error> {
        let notice = notice::decode(notice::LINK, link)?;
        Ok(spaces::follow(&*self.0, &notice)?)
    }

    pub fn paired(&self) -> Result<Vec<String>, Error> {
        Ok((spaces::list(&*self.0)?.into_iter())
            .map(|s| s.name)
            .collect())
    }

    /// As [`spaces`] does.
    pub fn spaces(&self) -> Result<Vec<Paired>, Error> {
        all(&*self.0)
    }

    /// As [`revoking`] does.
    pub fn revoking(&self) -> Result<Vec<Revoking>, Error> {
        Ok(spaces::revoking(&*self.0)?)
    }

    /// As [`forget`] does.
    pub fn forget(&self, name: &str) -> Result<(), Error> {
        Ok(spaces::remove(&*self.0, name)?)
    }

    pub fn client(&self, space: &str) -> Client {
        Client::to(To::Kept(
            self.0.clone(),
            space.to_owned(),
            Pairing::default(),
        ))
    }
}

impl Client {
    /// The Space called `space` in `dir`, or else the one that `dir` itself holds on this
    /// machine. Nothing is connected yet.
    pub fn new(dir: impl Into<PathBuf>, space: Option<&str>) -> Self {
        let dir = dir.into();
        Self::to(match space {
            Some(name) => To::In(dir, name.to_owned(), Pairing::default()),
            None => To::Here(dir, OnceLock::new()),
        })
    }

    fn to(to: To) -> Self {
        Self {
            to: Arc::new(to),
            idle: Arc::default(),
            http: Arc::default(),
        }
    }

    /// Ask for something, as in the protocol. Give a change a key: only then is it safe to ask
    /// again when the connection is lost, which this does.
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        key: Option<String>,
    ) -> Result<Value, Error> {
        let mut lost = 0;
        loop {
            let asked = self.once(method, params.clone(), key.clone()).await;
            let again = match &asked {
                // It was not carried out.
                Err(LinkError::Refused(e)) => e.code == ErrorCode::DaemonShuttingDown,
                Err(LinkError::Unreachable(_) | LinkError::Io(_)) => key.is_some(),
                _ => false,
            };
            if !again || lost == TRIES {
                return Ok(asked?);
            }
            tokio::time::sleep(backoff(lost)).await;
            lost += 1;
        }
    }

    async fn once(
        &self,
        method: &str,
        params: Value,
        key: Option<String>,
    ) -> Result<Value, LinkError> {
        self.to.is_still_it()?;
        let idle = self.idle().pop();
        let mut connection = match idle {
            Some(connection) => connection,
            None => self.to.connect(Class::Control).await?,
        };
        let id = connection.ask(method, params, key).await?;
        let result = loop {
            match connection.hear(&id).await {
                Ok(Heard::Done(result)) => break Ok(result),
                Ok(_) => {}
                // It answered, and can be asked more.
                Err(LinkError::Refused(e)) if e.code != ErrorCode::DaemonShuttingDown => {
                    break Err(LinkError::Refused(e));
                }
                Err(e) => return Err(e),
            }
        };
        self.idle.lock().unwrap().push(connection);
        result
    }

    /// The connections that wait to be used again. One that ended would only fail.
    fn idle(&self) -> MutexGuard<'_, Vec<Connection>> {
        let mut idle = self.idle.lock().unwrap();
        idle.retain(Connection::is_open);
        idle
    }

    /// Have the Space revoke a device, and say whether it did: only then are all connections of that
    /// device ended and none is let in. Until then this is kept, so that nobody forgets that the device
    /// may still get in: see [`revoking`]. It says so of this Space alone, and to be asked for it needs
    /// the right `access.manage` there. To ask again is always safe.
    pub async fn revoke(&self, device_id: &str, label: &str) -> Result<Revoked, Error> {
        let (place, one) = self.to.revocation(device_id, label)?;
        if !spaces::remember(place.as_ref(), &one)? {
            return Err(Local::changed().into());
        }
        let params = serde_json::json!({ "device_id": device_id });
        match self.once("device.revoke", params, None).await {
            Ok(_) => {
                spaces::settled(place.as_ref(), &one)?;
                Ok(Revoked::Yes)
            }
            Err(LinkError::Refused(e)) if !e.retryable => {
                spaces::refused(place.as_ref(), &one, &e.message)?;
                Ok(Revoked::Refused { why: e.message })
            }
            Err(e) => Ok(Revoked::Unknown { why: e.to_string() }),
        }
    }

    /// Do not ask for that any more. The device may still get in.
    pub fn give_up(&self, device_id: &str) -> Result<(), Error> {
        let (place, one) = self.to.revocation(device_id, "")?;
        Ok(spaces::settled(place.as_ref(), &one)?)
    }

    /// Look for the Space at the official relay too, once, and remember what it says about where it is.
    /// Only for when the user asks to try again: its Owner may have signed in there while this device
    /// was away. By itself a device goes to no relay that its Space did not name.
    pub async fn retry(&self) -> Result<(), Error> {
        match &*self.to {
            To::In(dir, name, pairing) => {
                spaces::retry(dir.as_path(), name, pairing, spaces::OFFICIALS).await?;
            }
            To::Kept(kept, name, pairing) => {
                spaces::retry(&**kept, name, pairing, spaces::OFFICIALS).await?;
            }
            // No relay leads to this machine.
            To::Here(..) => drop(self.to.connect(Class::Control).await?),
        }
        Ok(())
    }

    /// Send one HTTP request to the Space, such as `POST /ag-ui`, and get the answer as it comes.
    /// It is sent once: whether a request whose connection was lost was carried out is not known.
    /// Requests made at the same time never wait for each other: each has a connection to itself
    /// until its answer was read to the end.
    pub async fn http(
        &self,
        request: http::Request<Bytes>,
    ) -> Result<http::Response<Incoming>, Error> {
        use hyper::header::{HOST, HeaderValue};
        self.to.is_still_it()?;
        let class = class(&request);
        let mut request = request.map(Full::new);
        (request.headers_mut()).insert(HOST, HeaderValue::from_static("sei"));
        let lost = |e: hyper::Error, generation| {
            self.lost(generation);
            Error::Unreachable { why: e.to_string() }
        };
        while let Some((mut to, generation)) = self.kept(class) {
            match to.try_send_request(request).await {
                Ok(answer) => {
                    self.keep(to, class, generation);
                    return Ok(answer);
                }
                // It was closed meanwhile, so nothing of this was sent.
                Err(mut e) => match e.take_message() {
                    Some(unsent) => request = unsent,
                    None => return Err(lost(e.into_error(), generation)),
                },
            }
        }
        let generation = self.http.lock().unwrap().generation;
        let mut to = self.dial(class).await?;
        let answer = (to.send_request(request).await).map_err(|e| lost(e, generation))?;
        self.keep(to, class, generation);
        Ok(answer)
    }

    /// A new connection for HTTP.
    async fn dial(&self, class: Class) -> Result<SendRequest<Full<Bytes>>, Error> {
        let greet = async || {
            let greeted = self.to.connect(Class::Control).await?;
            let mut idle = self.idle();
            if idle.is_empty() {
                idle.push(greeted);
            }
            Ok::<_, Error>(())
        };
        let stream = match &*self.to {
            // Resolve an alias once, and require the same listener through the greeting.
            To::Here(dir, is) => {
                let (path, home) = local::folder_id(dir).map_err(LinkError::from)?;
                Local::pin(is, home)?;
                let endpoint = sei_link::uds::endpoint(&path)?;
                let stream = local::open(&path).await?;
                greet().await?;
                if sei_link::uds::endpoint(&path)? != endpoint {
                    return Err(Local::changed().into());
                }
                stream
            }
            // This also learns where the Space is from now on, and keeps a way open for what is urgent.
            _ => {
                if self.idle().is_empty() {
                    greet().await?;
                }
                self.to.open(class).await?
            }
        };
        let stream = TokioIo::new(stream);
        let made = hyper::client::conn::http1::handshake(stream).await;
        let (to, connection) = made.map_err(|e| Error::Unreachable { why: e.to_string() })?;
        tokio::spawn(connection.with_upgrades());
        Ok(to)
    }

    /// Have the page that a service of a workspace shows at `port` of the Space's machine on this
    /// one, for a browser here. `workspace.previews` says which there are. Every program on this
    /// device can open it until this is dropped. Must be called on a Tokio runtime.
    pub async fn preview(&self, workspace: &str, port: u16) -> Result<Preview, Error> {
        // So that a refusal is known now and not in the browser.
        drop(self.tunnel(workspace, port).await?);
        let here = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
        let local = |e: std::io::Error| Error::Local { why: e.to_string() };
        let here = here.map_err(local)?;
        let at = here.local_addr().map_err(local)?.port();
        let (client, workspace) = (self.clone(), workspace.to_owned());
        let task = tokio::spawn(async move {
            // What goes on over them ends with this.
            let mut open = JoinSet::new();
            loop {
                tokio::select! {
                    came = here.accept() => {
                        let Ok((mut browser, _)) = came else { return };
                        let (client, workspace) = (client.clone(), workspace.clone());
                        open.spawn(async move {
                            if let Ok(mut there) = client.tunnel(&workspace, port).await {
                                let _ = copy_bidirectional(&mut browser, &mut there).await;
                            }
                        });
                    }
                    Some(_) = open.join_next() => {}
                }
            }
        });
        Ok(Preview {
            port: at,
            task: task.abort_handle(),
        })
    }

    async fn tunnel(&self, workspace: &str, port: u16) -> Result<TokioIo<Upgraded>, Error> {
        let mut to = self.dial(Class::Bulk).await?;
        let lost = |e: hyper::Error| Error::Unreachable { why: e.to_string() };
        let request = http::Request::get(format!("/previews/{workspace}/{port}"))
            .header("host", "sei")
            .header("connection", "upgrade")
            .header("upgrade", "sei-preview")
            .body(Full::default())
            .map_err(|e| Error::Local { why: e.to_string() })?;
        let answer = to.send_request(request).await.map_err(lost)?;
        if answer.status() == http::StatusCode::SWITCHING_PROTOCOLS {
            let there = hyper::upgrade::on(answer).await.map_err(lost)?;
            return Ok(TokioIo::new(there));
        }
        let said = answer.into_body().collect().await.map_err(lost)?.to_bytes();
        let said: Value = serde_json::from_slice(&said).unwrap_or_default();
        Err(match serde_json::from_value(said["error"].clone()) {
            Ok(refused) => LinkError::Refused(refused).into(),
            Err(_) => Error::Unreachable {
                why: "the Space answered something else".into(),
            },
        })
    }

    fn kept(&self, class: Class) -> Option<(SendRequest<Full<Bytes>>, u64)> {
        let mut pool = self.http.lock().unwrap();
        let generation = pool.generation;
        let kept = &mut pool.idle;
        // Before that, or in a future that the clock was turned back from, it is of no use.
        kept.retain(|(to, _, since)| {
            !to.is_closed() && since.elapsed().is_ok_and(|age| age < KEPT)
        });
        let fits = kept.iter().rposition(|(_, was, _)| *was == class)?;
        Some((kept.remove(fits).0, generation))
    }

    /// Whoever asks again after this gets a new connection.
    fn lost(&self, generation: u64) {
        let mut pool = self.http.lock().unwrap();
        // Those that were made after an earlier loss are not concerned.
        if pool.generation == generation {
            pool.generation += 1;
            pool.idle.clear();
        }
    }

    /// Use a connection again once its answer was read to the end. One that is dropped before
    /// that closes it.
    fn keep(&self, mut to: SendRequest<Full<Bytes>>, class: Class, generation: u64) {
        let all = Arc::downgrade(&self.http);
        tokio::spawn(async move {
            if to.ready().await.is_ok()
                && let Some(all) = all.upgrade()
            {
                let mut all = all.lock().unwrap();
                if all.generation == generation && all.idle.len() < MOST_KEPT {
                    all.idle.push((to, class, SystemTime::now()));
                }
            }
        });
    }

    /// See what a Session did and does, until it has nothing more to do. `cursor` is where an
    /// earlier follower had come to. Must be called on a Tokio runtime.
    pub fn follow(&self, session: &str, cursor: Option<String>) -> Following {
        let (tell, seen) = mpsc::channel(UNREAD);
        let task = tokio::spawn(follow(self.to.clone(), Follow::new(session, cursor), tell));
        Following {
            seen: seen.into(),
            task: task.abort_handle(),
        }
    }
}

/// What a request is for. All that is asked at once shares one connection to another machine, where
/// what is urgent goes first.
fn class(request: &http::Request<Bytes>) -> Class {
    if request.uri().path() != "/ag-ui" {
        return Class::Bulk;
    }
    let said: Value = serde_json::from_slice(request.body()).unwrap_or_default();
    let sei = &said["forwardedProps"]["sei"];
    match sei["kind"].as_str() {
        Some("command" | "query") => Class::Control,
        _ if sei["operation"] == "surface.follow" => Class::Terminal,
        _ => Class::Bulk,
    }
}

impl To {
    /// Keep the same destination for the request and its answer, even if the alias moves.
    fn revocation(
        &self,
        id: &str,
        label: &str,
    ) -> Result<(Arc<dyn spaces::Place>, Revoking), LinkError> {
        let (place, known): (Arc<dyn spaces::Place>, _) = match self {
            Self::In(dir, name, pairing) => {
                (Arc::new(dir.clone()), pairing.find(dir.as_path(), name)?)
            }
            Self::Kept(kept, name, pairing) => (kept.clone(), pairing.find(&**kept, name)?),
            Self::Here(dir, is) => {
                // The folder can also be identified while its daemon is off.
                let (path, home) = local::folder_id(dir)?;
                let first = Local::pin(is, home)?;
                let one = Revoking::new(spaces::LOCAL, Some(first.home.to_string()), id, label);
                return Ok((Arc::new(path), one));
            }
        };
        let one = Revoking::new(&known.name, Some(known.pairing_id()?), id, label);
        Ok((place, one))
    }

    fn is_still_it(&self) -> Result<(), LinkError> {
        let found = match self {
            Self::Here(..) => return Ok(()),
            Self::In(dir, name, pairing) => pairing.find(dir.as_path(), name),
            Self::Kept(kept, name, pairing) => pairing.find(&**kept, name),
        };
        match found {
            Err(LinkError::Refused(e)) => Err(LinkError::Refused(e)),
            _ => Ok(()),
        }
    }

    async fn connect(&self, class: Class) -> Result<Connection, LinkError> {
        match self {
            Self::In(dir, name, pairing) => {
                spaces::connect_for(dir.as_path(), name, pairing, class).await
            }
            Self::Kept(kept, name, pairing) => {
                spaces::connect_for(&**kept, name, pairing, class).await
            }
            Self::Here(dir, is) => {
                let there = (local::connect(dir, false, None).await?).ok_or_else(|| {
                    LinkError::Unreachable(
                        "it is not running; start it with `sei daemon start`".into(),
                    )
                })?;
                Local::check(is, &there.ready)?;
                Ok(there)
            }
        }
    }
}

impl To {
    /// A connection on which nothing was said yet.
    async fn open(&self, class: Class) -> Result<local::Near, LinkError> {
        match self {
            Self::In(dir, name, pairing) => spaces::join(dir.as_path(), name, pairing, class).await,
            Self::Kept(kept, name, pairing) => spaces::join(&**kept, name, pairing, class).await,
            Self::Here(dir, _) => local::open(dir).await,
        }
    }
}

type Told = Result<(Seen, Option<String>), Error>;

async fn follow(to: Arc<To>, mut follow: Follow, tell: mpsc::Sender<Told>) {
    let mut lost = 0;
    loop {
        let ended = attend(&to, &mut follow, &tell, &mut lost).await;
        if let Err(e @ LinkError::TurnedAway(_)) = ended {
            let _ = tell.send(Err(e.into())).await;
            return;
        }
        let ended = ended.map_err(|e| match e {
            LinkError::Refused(e) => sei_client_core::Error::Refused(e),
            // Nothing in the file will change by itself.
            LinkError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                sei_client_core::Error::Refused(sei_types::error::SeiError {
                    code: ErrorCode::InvalidParams,
                    message: e.to_string(),
                    retryable: false,
                    details: None,
                })
            }
            e => sei_client_core::Error::Unreachable(e.to_string()),
        });
        let (last, seen) = match follow.ended(ended) {
            Next::Again(seen) => (false, seen.map(Ok)),
            Next::End(seen) => (true, Some(Ok(seen))),
            Next::Stop(e) => (true, Some(Err(LinkError::from(e).into()))),
        };
        if let Some(seen) = seen {
            let seen = seen.map(|seen| (seen, follow.cursor().map(str::to_owned)));
            if tell.send(seen).await.is_err() {
                return;
            }
        }
        if last {
            return;
        }
        tokio::time::sleep(backoff(lost)).await;
        lost += 1;
    }
}

/// Follow over one connection. `lost` starts over once the Space says something.
async fn attend(
    to: &To,
    follow: &mut Follow,
    tell: &mpsc::Sender<Told>,
    lost: &mut u32,
) -> Result<Value, LinkError> {
    let mut connection = to.connect(Class::Bulk).await?;
    let id = (connection.ask(Follow::METHOD, follow.params(), None)).await?;
    loop {
        let told = tokio::select! {
            told = connection.hear(&id) => told?,
            () = tell.closed() => return Err(LinkError::Unreachable("nobody follows".into())),
        };
        *lost = 0;
        match told {
            Heard::Done(result) => return Ok(result),
            Heard::Nothing => {}
            Heard::Told(told) => {
                if let Some(seen) = follow.told(told) {
                    let at = follow.cursor().map(str::to_owned);
                    let _ = tell.send(Ok((seen, at))).await;
                }
            }
        }
    }
}

/// A page of a service in the Space, at a port of this device for as long as this is there.
pub struct Preview {
    port: u16,
    task: tokio::task::AbortHandle,
}

impl Preview {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A Session that is followed, also while the connection comes and goes.
pub struct Following {
    seen: tokio::sync::Mutex<mpsc::Receiver<Told>>,
    task: tokio::task::AbortHandle,
}

impl Following {
    /// What comes next, and the cursor to go on from after it. `None` once there is nothing more
    /// to follow, or after an error.
    pub async fn next(&self) -> Result<Option<(Seen, Option<String>)>, Error> {
        self.seen.lock().await.recv().await.transpose()
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_ends_at_once_goes_before_what_is_only_watched() {
        let ask = |path: &str, sei: Value| {
            let input = json!({ "forwardedProps": { "sei": sei } }).to_string();
            class(&http::Request::post(path).body(input.into()).unwrap())
        };
        let stop = json!({ "kind": "command", "operation": "session.stop" });
        let screen = json!({ "kind": "observe", "operation": "surface.follow" });
        let watch = json!({ "kind": "observe", "operation": "session.attach" });
        assert_eq!(ask("/ag-ui", stop.clone()), Class::Control);
        assert_eq!(ask("/ag-ui", screen), Class::Terminal);
        assert_eq!(ask("/ag-ui", watch), Class::Bulk);
        assert_eq!(ask("/another", stop), Class::Bulk);
    }

    #[tokio::test]
    async fn a_connection_given_back_after_another_was_lost_is_not_used_again() {
        let client = Client::new("/nowhere", None);
        let mut ends = Vec::new();
        let mut open = async || {
            let (here, there) = tokio::io::duplex(1024);
            ends.push(there);
            let (to, connection) = hyper::client::conn::http1::handshake(TokioIo::new(here))
                .await
                .unwrap();
            tokio::spawn(connection);
            to
        };
        let idle = || client.http.lock().unwrap().idle.len();
        let settle = async || {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        };
        client.keep(open().await, Class::Bulk, 0);
        settle().await;
        assert_eq!(idle(), 1);

        // Its answer was read, and it is on its way back when another one is lost.
        client.keep(open().await, Class::Bulk, 0);
        client.lost(0);
        settle().await;
        assert!(client.kept(Class::Bulk).is_none());

        // A new one stays, also when one from before is lost as well.
        client.keep(open().await, Class::Bulk, 1);
        settle().await;
        client.lost(0);
        assert_eq!(client.kept(Class::Bulk).unwrap().1, 1);
    }
}
