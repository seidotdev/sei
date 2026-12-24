//! Use Sei from an application: the Space on this machine, or one this machine is paired with.
//!
//! What was paired is kept in a folder, in a file that only its owner can read. The `sei` command
//! uses the same file in `~/.sei`, so an application that names that folder shares its Spaces.
#[cfg(feature = "uniffi")]
mod ffi;

use http_body_util::Full;
use hyper::client::conn::http1::SendRequest;
pub use hyper::{
    body::{Bytes, Incoming},
    http,
};
use sei_client_core::{
    backoff,
    follow::{Follow, Next},
    rpc::Heard,
};
pub use sei_client_core::{follow::Seen, push};
use sei_link::{
    local::{self, Connection, LinkError},
    offer::Offer,
    spaces, uds,
};
use sei_types::error::ErrorCode;
pub use sei_types::schema::DeviceKind;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc;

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

/// The names of the Spaces that are remembered in `dir`.
pub fn paired(dir: &Path) -> Result<Vec<String>, Error> {
    Ok(spaces::list(dir)?.into_iter().map(|s| s.name).collect())
}

/// Forget a Space in `dir`. The Space goes on knowing this device until that is revoked there.
pub fn forget(dir: &Path, name: &str) -> Result<(), Error> {
    Ok(spaces::remove(dir, name)?)
}

/// One Space. Requests can be made at the same time.
#[derive(Clone)]
pub struct Client {
    to: Arc<To>,
    idle: Arc<Mutex<Vec<Connection>>>,
    http: Arc<Mutex<Vec<Kept>>>,
}

/// A connection whose last answer was read to its end, and when that was. A machine that slept
/// counts too, so this is the time of day.
type Kept = (SendRequest<Full<Bytes>>, SystemTime);

/// How long one is used again. The Space lets go of it later.
const KEPT: Duration = Duration::from_secs(15);
const MOST_KEPT: usize = 4;

struct To {
    dir: PathBuf,
    space: Option<String>,
}

impl Client {
    /// The Space called `space` in `dir`, or else the one that `dir` itself holds on this
    /// machine. Nothing is connected yet.
    pub fn new(dir: impl Into<PathBuf>, space: Option<&str>) -> Self {
        let to = To {
            dir: dir.into(),
            space: space.map(str::to_owned),
        };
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
        let idle = self.idle.lock().unwrap().pop();
        let mut connection = match idle {
            Some(connection) => connection,
            None => self.to.connect().await?,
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

    /// Send one HTTP request to the Space, such as `POST /ag-ui`, and get the answer as it comes.
    /// It is sent once: whether a request whose connection was lost was carried out is not known.
    /// Requests made at the same time never wait for each other: each has a connection to itself
    /// until its answer was read to the end.
    pub async fn http(
        &self,
        request: http::Request<Bytes>,
    ) -> Result<http::Response<Incoming>, Error> {
        use hyper::header::{HOST, HeaderValue};
        let mut request = request.map(Full::new);
        (request.headers_mut()).insert(HOST, HeaderValue::from_static("sei"));
        let lost = |e: hyper::Error| Error::Unreachable { why: e.to_string() };
        while let Some(mut to) = self.kept() {
            match to.try_send_request(request).await {
                Ok(answer) => {
                    self.keep(to);
                    return Ok(answer);
                }
                // It was closed meanwhile, so nothing of this was sent.
                Err(mut e) => match e.take_message() {
                    Some(unsent) => request = unsent,
                    None => return Err(lost(e.into_error())),
                },
            }
        }
        // This also learns where the Space is from now on.
        if self.idle.lock().unwrap().is_empty() {
            let greeted = self.to.connect().await?;
            self.idle.lock().unwrap().push(greeted);
        }
        let stream = self.to.open().await?;
        let stream = hyper_util::rt::TokioIo::new(stream);
        let made = hyper::client::conn::http1::handshake(stream).await;
        let (mut to, connection) = made.map_err(lost)?;
        tokio::spawn(connection);
        let answer = to.send_request(request).await.map_err(lost)?;
        self.keep(to);
        Ok(answer)
    }

    fn kept(&self) -> Option<SendRequest<Full<Bytes>>> {
        let mut kept = self.http.lock().unwrap();
        // Before that, or in a future that the clock was turned back from, it is of no use.
        kept.retain(|(to, since)| !to.is_closed() && since.elapsed().is_ok_and(|age| age < KEPT));
        kept.pop().map(|(to, _)| to)
    }

    /// Use a connection again once its answer was read to the end. One that is dropped before
    /// that closes it.
    fn keep(&self, mut to: SendRequest<Full<Bytes>>) {
        let all = Arc::downgrade(&self.http);
        tokio::spawn(async move {
            if to.ready().await.is_ok()
                && let Some(all) = all.upgrade()
            {
                let mut all = all.lock().unwrap();
                if all.len() < MOST_KEPT {
                    all.push((to, SystemTime::now()));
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

impl To {
    async fn connect(&self) -> Result<Connection, LinkError> {
        match &self.space {
            Some(name) => spaces::connect(&self.dir, name).await,
            None => (local::connect(&self.dir, false, None).await?).ok_or_else(|| {
                LinkError::Unreachable("it is not running; start it with `sei daemon start`".into())
            }),
        }
    }
}

impl To {
    /// A connection on which nothing was said yet.
    async fn open(&self) -> Result<tokio::net::UnixStream, LinkError> {
        match &self.space {
            Some(name) => spaces::join(&self.dir, name).await,
            None => Ok(tokio::net::UnixStream::connect(self.dir.join(uds::SOCKET)).await?),
        }
    }
}

type Told = Result<(Seen, Option<String>), Error>;

async fn follow(to: Arc<To>, mut follow: Follow, tell: mpsc::Sender<Told>) {
    let mut lost = 0;
    loop {
        let ended = attend(&to, &mut follow, &tell, &mut lost).await;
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
    let mut connection = to.connect().await?;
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
