//! Find the local daemon for one Space directory, starting it on demand.
use crate::uds;
use crate::{
    blob::{self, Taken, Taking},
    frame,
    peer::{self, Way},
    terminal::{self, Said},
};
use sei_client_core::rpc::{self, Heard, Told};
use sei_os::{
    fs::private,
    net::{UnixStream, blocking::UnixListener},
};
use sei_types::envelope::Reply;
use sei_types::{
    envelope::Envelope,
    error::{ErrorCode, SeiError},
    id::WorkspaceSurfaceId,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Child,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{Instant, timeout},
};

/// A connection within this machine.
pub type Near = UnixStream;

pub use sei_client_core::rpc::PROTOCOL_VERSION;
const POLL: Duration = Duration::from_millis(25);
// Measured cold start: 31 ms median, 271 ms worst over 20 launches including first-time
// migration. The bound leaves room for slow disks and large upgrades.
// A busy Windows computer whose virus scanner sees the program for the first time takes more than ten.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a daemon may take to greet before it is asked over another connection. macOS can
/// leave one open that nobody holds, when the daemon is killed as the client connects.
const GREETING: Duration = Duration::from_secs(1);
/// How long a client that leaves waits for the daemon to notice.
const DEPARTURE: Duration = Duration::from_secs(1);
/// How long after what goes through it a connection to another machine may take to end.
const WHY: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub enum LinkError {
    /// The daemon could not be reached or did not become ready.
    Unreachable(String),
    /// A relay decided that this device does not get through, in these words. To ask again or somewhere
    /// else does not help. What was asked before may have been done or not.
    TurnedAway(String),
    /// The endpoint answered for a different directory.
    WrongSpace,
    /// The daemon refused the request.
    Refused(SeiError),
    Io(io::Error),
}

impl From<io::Error> for LinkError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<sei_client_core::Error> for LinkError {
    fn from(e: sei_client_core::Error) -> Self {
        use sei_client_core::Error::*;
        match e {
            Refused(e) => Self::Refused(e),
            Unreachable(why) => Self::Unreachable(why),
            Broken(why) => Self::Io(io::Error::new(io::ErrorKind::InvalidData, why)),
        }
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(why) => write!(f, "the Sei daemon is unreachable: {why}"),
            Self::TurnedAway(why) => {
                write!(
                    f,
                    "the Sei daemon is unreachable: {}: {why}",
                    peer::TURNED_AWAY
                )
            }
            Self::WrongSpace => f.write_str("the endpoint belongs to another Space directory"),
            Self::Refused(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl LinkError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Refused(e) => e.code.exit_code(),
            Self::Unreachable(_) | Self::TurnedAway(_) | Self::WrongSpace => {
                ErrorCode::HostUnreachable.exit_code()
            }
            Self::Io(_) => 1,
        }
    }
}

/// What coding agents set for the commands they run.
pub const AGENTS: [&str; 9] = [
    "SEI_CLI_RUN",
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
    "CODEX_THREAD_ID",
    "CURSOR_AGENT",
    "GEMINI_CLI",
    "OPENCODE",
    "PI_CODING_AGENT",
];

/// Whether an environment says that Sei tells nobody how it is used.
pub fn untracked(of: impl Fn(&str) -> Option<String>) -> bool {
    let is = |name: &str, any: [&str; 2]| {
        of(name).is_some_and(|value| any.iter().any(|v| value.trim().eq_ignore_ascii_case(v)))
    };
    is("DO_NOT_TRACK", ["1", "true"]) || is("SEI_TELEMETRY", ["0", "false"])
}

/// A connection that completed `session.hello`.
pub struct Connection {
    stream: Near,
    next: u64,
    /// The `session.ready` result.
    pub ready: Value,
    /// The daemon this connection cold-started, if it did.
    pub launched: Option<Child>,
    /// How to reach the next daemon, for a caller that may start one.
    again: Option<(PathBuf, bool, &'static Launcher)>,
    /// What `stream` goes through, to a Space on another machine.
    far: Option<peer::Connection>,
}

/// Leave only once the daemon has taken note. An on-demand daemon has then decided whether it
/// exits, and the next command does not catch it, and its older environment, on the way out.
impl Drop for Connection {
    fn drop(&mut self) {
        // Only its carrier is left then, which says goodbye for the whole process if it is the last.
        self.far = None;
        sei_os::net::leave(&self.stream, DEPARTURE);
    }
}

impl Connection {
    fn over(stream: Near) -> Self {
        Self {
            stream,
            next: 0,
            ready: Value::Null,
            launched: None,
            again: None,
            far: None,
        }
    }

    async fn hello(&mut self, keep_alive: bool) -> Result<Value, LinkError> {
        let mut hello = rpc::hello("cli", env!("CARGO_PKG_VERSION"));
        hello["keep_alive"] = json!(keep_alive);
        if untracked(|name| std::env::var(name).ok()) {
            hello["telemetry"] = json!(false);
        }
        // Neither does anybody sit at a build machine.
        if AGENTS
            .iter()
            .chain(&["CI"])
            .any(|name| std::env::var_os(name).is_some())
        {
            hello["automation"] = json!(true);
        }
        let ready = (self.exchange("session.hello", hello, None, &mut |_| {})).await?;
        Ok(ready)
    }

    /// Greet a Space on another machine over `stream`, which goes through `far`.
    pub(crate) async fn greet(stream: Near, far: peer::Connection) -> Result<Self, LinkError> {
        let mut connection = Self::over(stream);
        connection.far = Some(far);
        connection.ready = connection.hello(false).await?;
        rpc::fits(&connection.ready)?;
        Ok(connection)
    }

    /// Whether more can be asked over it, as far as that is known.
    pub fn is_open(&self) -> bool {
        self.far.as_ref().is_none_or(|far| !far.is_closed())
    }

    /// How a Space on another machine is reached now.
    pub fn way(&self) -> Option<Way> {
        self.far.as_ref()?.way()
    }

    /// Why it ended: what goes through a connection to another machine only sees that it did.
    async fn why(&self, e: LinkError) -> LinkError {
        let said = matches!(&e, LinkError::Refused(e) if e.code != ErrorCode::DaemonShuttingDown);
        if let Some(far) = self.far.as_ref().filter(|_| !said)
            && let Ok(why @ (LinkError::Refused(_) | LinkError::TurnedAway(_))) =
                timeout(WHY, far.closed()).await
        {
            return why;
        }
        e
    }

    pub fn generation(&self) -> &str {
        self.ready["launch_generation"].as_str().unwrap_or_default()
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, LinkError> {
        self.call_keyed(method, params, None).await
    }

    /// Send a write with a stable key. A retry after a lost reply reuses the same key.
    pub async fn call_keyed(
        &mut self,
        method: &str,
        params: Value,
        idempotency_key: Option<String>,
    ) -> Result<Value, LinkError> {
        self.call_streaming(method, params, idempotency_key, |_, _| {})
            .await
    }

    /// Like `call_keyed`, passing each event the call streams, by topic, to `on_event` until
    /// the reply arrives. If the daemon goes away first, the next one is asked: a key makes that
    /// safe, and so does a request that only watches. Its events then start over.
    pub async fn call_streaming(
        &mut self,
        method: &str,
        params: Value,
        idempotency_key: Option<String>,
        mut on_event: impl FnMut(&str, &Value),
    ) -> Result<Value, LinkError> {
        let repeats =
            idempotency_key.is_some() || params["wait"] == true || method == "session.attach";
        let mut lost = 0;
        loop {
            let result = self
                .exchange(
                    method,
                    params.clone(),
                    idempotency_key.clone(),
                    &mut |told| {
                        on_event(&told.topic, &told.data);
                    },
                )
                .await;
            let next = match &result {
                // It was refused, not run, so the daemon that comes next can have it.
                Err(LinkError::Refused(e)) => e.code == ErrorCode::DaemonShuttingDown,
                Err(LinkError::Unreachable(_) | LinkError::Io(_)) => {
                    lost += 1;
                    repeats && lost <= MAX_LOST
                }
                _ => false,
            };
            match self.again.take() {
                Some((home, keep_alive, start)) if next => {
                    let next = connect(&home, keep_alive, Some(start)).await?;
                    let launched = self.launched.take();
                    *self = next.expect("started");
                    self.launched = self.launched.take().or(launched);
                }
                again => {
                    self.again = again;
                    return result;
                }
            }
        }
    }

    /// Ask once, over this connection only.
    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        idempotency_key: Option<String>,
        on_event: &mut impl FnMut(Told),
    ) -> Result<Value, LinkError> {
        let id = self.ask(method, params, idempotency_key).await?;
        loop {
            let frame = self.frame().await?;
            if let Some(result) = answer(&id, Some(frame), on_event)? {
                return Ok(result);
            }
        }
    }

    async fn frame(&mut self) -> Result<Envelope, LinkError> {
        match frame::read(&mut self.stream).await {
            Ok(Some(frame)) => Ok(frame),
            Ok(None) => Err(self.why(closed()).await),
            Err(e) => Err(self.why(e.into()).await),
        }
    }

    /// The next thing the Space says about request `id`. Dropped halfway, this leaves the
    /// connection of no more use.
    pub async fn hear(&mut self, id: &str) -> Result<Heard, LinkError> {
        Ok(rpc::heard(id, self.frame().await?)?)
    }

    /// Ask, and leave the answer for [`Self::hear`]. Returns the request's name.
    pub async fn ask(
        &mut self,
        method: &str,
        params: Value,
        idempotency_key: Option<String>,
    ) -> Result<String, LinkError> {
        // Check this connection, including after a retry on a different daemon.
        if method == "session.stop"
            && !params["expected_turn_id"].is_null()
            && !self.ready["server_capabilities"]
                .as_array()
                .is_some_and(|caps| caps.iter().any(|cap| cap == rpc::STOP_TURN))
        {
            return Err(LinkError::Refused(SeiError {
                code: ErrorCode::InvalidParams,
                message: "Nothing was stopped. Upgrade the daemon to stop a specific turn.".into(),
                retryable: false,
                details: None,
            }));
        }
        self.next += 1;
        let id = self.next.to_string();
        let request = rpc::request(id.clone(), method, params, idempotency_key);
        let sent = frame::write(&mut self.stream, &request).await;
        // Not all of it got through, so nothing ran.
        let sent = sent.map_err(|e| match e.kind() {
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => {
                LinkError::Refused(SeiError {
                    code: ErrorCode::DaemonShuttingDown,
                    message: "the daemon closed the connection".into(),
                    retryable: true,
                    details: None,
                })
            }
            _ => LinkError::Io(e),
        });
        match sent {
            Ok(()) => Ok(id),
            Err(e) => Err(self.why(e).await),
        }
    }

    /// Use a terminal until it ends, passing on what comes from `say` and giving what it shows to
    /// `show`. Dropping this leaves the terminal, and the connection is of no more use then.
    pub async fn terminal(
        &mut self,
        surface: WorkspaceSurfaceId,
        size: Option<(u16, u16)>,
        mut say: mpsc::Receiver<Vec<u8>>,
        mut show: impl FnMut(Said<'_>) -> io::Result<()>,
    ) -> Result<Value, LinkError> {
        let (cols, rows) = size.unzip();
        let params = json!({ "surface_id": surface, "cols": cols, "rows": rows });
        let id = self.ask("surface.attach", params, None).await?;
        let (mut read, mut write) = tokio::io::split(&mut self.stream);
        let saying = async {
            while let Some(said) = say.recv().await {
                // Why it does not go on, if so, is what comes from there.
                if frame::write_body(&mut write, &said).await.is_err() {
                    break;
                }
            }
            std::future::pending().await
        };
        let shown = async {
            loop {
                let body = frame::read_body(&mut read).await?;
                if let Some(said) = body.as_ref().and_then(|b| terminal::parse(surface, b)) {
                    show(said)?;
                    continue;
                }
                let frame = (body.map(|body| serde_json::from_slice(&body)).transpose())
                    .map_err(io::Error::from)?;
                if let Some(result) = answer(&id, frame, &mut |_| {})? {
                    return Ok(result);
                }
            }
        };
        let result = tokio::select! {
            result = saying => result,
            result = shown => result,
        };
        match result {
            Err(e) => Err(self.why(e).await),
            result => result,
        }
    }

    /// Get all that one event of a Session says into the file `to`, which appears only once all
    /// of it arrived and proved to be right. What an earlier try got stays next to it, and this
    /// one goes on from there.
    pub async fn fetch(&mut self, session: &str, event: &str, to: &Path) -> Result<(), LinkError> {
        let mut part = to.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        let mut file =
            private(fs::File::options().read(true).append(true).create(true)).open(&part)?;
        let mut hash = Sha256::new();
        let offset = io::copy(&mut file, &mut hash)?;
        let params = json!({ "session_id": session, "event_id": event, "offset": offset });
        let got = match self.take(params, offset, hash, &mut file).await {
            Err(e) => Err(self.why(e).await),
            got => got,
        };
        match &got {
            Ok(()) => {
                file.sync_all()?;
                fs::rename(&part, to)?;
            }
            // Going on from what is wrong would never end well.
            Err(LinkError::Io(e)) if e.kind() == io::ErrorKind::InvalidData => {
                fs::remove_file(&part)?;
            }
            Err(LinkError::Refused(e)) if e.code == ErrorCode::InvalidParams => {
                fs::remove_file(&part)?;
            }
            Err(_) => {}
        }
        got
    }

    async fn take(
        &mut self,
        params: Value,
        offset: u64,
        hash: Sha256,
        to: &mut fs::File,
    ) -> Result<(), LinkError> {
        let id = self.ask("diary.event_body", params, None).await?;
        let (mut taking, mut hash, mut whole) = (None, Some(hash), false);
        loop {
            let body = frame::read_body(&mut self.stream).await?;
            if let Some(piece) = body.as_ref().filter(|b| b.first() == Some(&blob::MARK)) {
                let taking: &mut Taking = taking
                    .as_mut()
                    .ok_or(io::ErrorKind::InvalidData)
                    .map_err(io::Error::from)?;
                match taking.take(piece, to)? {
                    Taken::More => {}
                    Taken::Confirm(confirm) => {
                        frame::write_body(&mut self.stream, &confirm).await?;
                    }
                    Taken::Whole => whole = true,
                }
                continue;
            }
            let frame = (body.map(|body| serde_json::from_slice(&body)).transpose())
                .map_err(io::Error::from)?;
            let mut promise = None;
            let done = answer(&id, frame, &mut |told| {
                if told.topic == "blob.open" {
                    promise = serde_json::from_value(told.data).ok();
                }
            })?;
            if let (Some(promise), Some(hash)) = (promise, hash.take()) {
                taking = Some(Taking::new(promise, offset, hash)?);
            }
            match done {
                Some(_) if whole => return Ok(()),
                Some(_) => return Err(io::Error::from(io::ErrorKind::InvalidData).into()),
                None => {}
            }
        }
    }
}

fn closed() -> LinkError {
    LinkError::Unreachable("the daemon closed the connection".into())
}

/// What a frame says about request `id`: its result, or nothing yet.
fn answer(
    id: &str,
    frame: Option<Envelope>,
    on_event: &mut impl FnMut(Told),
) -> Result<Option<Value>, LinkError> {
    Ok(match rpc::heard(id, frame.ok_or_else(closed)?)? {
        Heard::Done(result) => Some(result),
        Heard::Told(told) => {
            on_event(told);
            None
        }
        Heard::Nothing => None,
    })
}

/// Resolve a local alias once and identify the folder as in the daemon greeting.
pub fn folder_id(dir: &Path) -> io::Result<(PathBuf, Value)> {
    let home = sei_os::fs::full(dir)?;
    let (dev, ino) = sei_os::fs::id(&home)?;
    Ok((home, json!({ "dev": dev, "ino": ino })))
}

/// A connection to the daemon that runs, on which nothing was said yet.
pub async fn open(home: &Path) -> Result<Near, LinkError> {
    ours(home)?;
    Ok(UnixStream::connect(home.join(uds::SOCKET)).await?)
}

/// Create the Space directory as a private directory, with those in it that a daemon empties when it
/// starts.
pub fn prepare_home(home: &Path) -> io::Result<PathBuf> {
    sei_os::fs::home(home)?;
    for own in ["run/tmp", "run/w"] {
        sei_os::fs::below(home, own)?;
    }
    sei_os::fs::full(home)
}

/// On Windows nothing tells who answers on a socket, so nobody else may be able to put one there.
fn ours(home: &Path) -> Result<(), LinkError> {
    match cfg!(unix) || sei_os::fs::is_private_folder(home)? {
        true => Ok(()),
        false => Err(LinkError::Unreachable(format!(
            "others can change {}, so it cannot hold a Space; use a new folder",
            home.display()
        ))),
    }
}

enum Probe {
    Ready(Box<Connection>),
    Missing,
    /// The daemon is shutting down. Wait for it to exit, then start a new one.
    Leaving,
}

async fn probe(
    home: &Path,
    keep_alive: bool,
    patience: Duration,
    older: bool,
) -> Result<Probe, LinkError> {
    ours(home)?;
    let stream = match UnixStream::connect(home.join(uds::SOCKET)).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(Probe::Missing);
        }
        // Linux says so when the listener closed with this client still in its queue.
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(Probe::Leaving),
        Err(e) if sei_os::net::is_ending(&e) => return Ok(Probe::Leaving),
        Err(e) => return Err(LinkError::Unreachable(e.to_string())),
    };
    let mut connection = Connection::over(stream);
    let greeted = tokio::time::timeout(patience, connection.hello(keep_alive)).await;
    let Ok(greeted) = greeted else {
        return Ok(Probe::Leaving);
    };
    match greeted {
        Ok(ready) => connection.ready = ready,
        Err(LinkError::Refused(e)) if e.code == ErrorCode::DaemonShuttingDown => {
            return Ok(Probe::Leaving);
        }
        // The daemon may exit between accepting and answering. Linux reports a reset when it
        // had not read the greeting, which changes nothing and can be sent again.
        Err(LinkError::Unreachable(_)) => return Ok(Probe::Leaving),
        Err(LinkError::Io(e))
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
            ) =>
        {
            return Ok(Probe::Leaving);
        }
        Err(e) => return Err(e),
    }
    let version = connection.ready["protocol_version"].as_u64().unwrap_or(0);
    if !(older && rpc::too_old(version)) {
        rpc::fits(&connection.ready)?;
    }
    // A path alias or a moved socket must not reach another Space.
    let (dev, ino) = sei_os::fs::id(home)?;
    if connection.ready["home"] != json!({ "dev": dev, "ino": ino }) {
        return Err(LinkError::WrongSpace);
    }
    Ok(Probe::Ready(Box::new(connection)))
}

/// Starts the daemon for a Space directory and returns its process.
pub type Launcher = dyn Fn(&Path) -> Result<Child, LinkError> + Sync;

/// How many daemons one request may lose: it could be what ends them.
const MAX_LOST: u32 = 3;

/// Exit status of a daemon that found another one holding its Space (`EX_TEMPFAIL`).
pub const EXIT_INCUMBENT: u8 = 75;

/// Connect to the Space's daemon. Without `start`, report `None` when no daemon runs.
/// With `start`, one caller at a time may launch it under `run/start.lock`.
pub async fn connect(
    home: &Path,
    keep_alive: bool,
    start: Option<&'static Launcher>,
) -> Result<Option<Connection>, LinkError> {
    connect_holding(home, keep_alive, start, None, false).await
}

/// Connect to the daemon that runs to have it end or be replaced, also if it is too old for
/// anything else.
pub async fn connect_to_end(
    home: &Path,
    keep_alive: bool,
) -> Result<Option<Connection>, LinkError> {
    connect_holding(home, keep_alive, None, None, true).await
}

/// Have the daemon `successor` starts take over from the one that runs now, or `None` when no
/// daemon runs. Work gets `wait` to end first; what still runs then goes on under the new one.
/// Until that has the Space, the old one can go on as before, and does if anything fails.
/// `successor` gets the launch and the last status of the old one, which is returned too. `by_itself`:
/// no person wanted it now, so it is not done if that ends anything.
pub async fn replace(
    home: &Path,
    start: &'static Launcher,
    successor: impl FnOnce(&Path, &str, &Value) -> Result<Child, LinkError>,
    wait: Duration,
    by_itself: bool,
) -> Result<Option<(Value, Connection)>, LinkError> {
    let Some(mut old) = connect_to_end(home, true).await? else {
        return Ok(None);
    };
    let status = old.call("daemon.status", json!({})).await?;
    if status["draining"] == true {
        return Err(LinkError::Refused(SeiError {
            code: ErrorCode::Conflict,
            message: "another upgrade already waits for this daemon".into(),
            retryable: true,
            details: None,
        }));
    }
    // Held until the next daemon answers, so that nobody else starts one in between.
    let lock = start_lock(&sei_os::fs::full(home)?, Instant::now() + START_TIMEOUT).await?;
    let request = json!({ "generation": old.generation(), "wait_secs": wait.as_secs(),
        "by_itself": by_itself });
    old.call("daemon.drain", request).await?;
    let child = successor(home, old.generation(), &status)?;
    // Its connection stays open until then: the old daemon goes on when it closes.
    let new = connect_holding(home, true, Some(start), Some((lock, child)), false).await?;
    Ok(Some((status, new.expect("started"))))
}

/// For a daemon that replaces the one of launch `generation`: put its endpoint in that one's
/// place, where requests queue from then on, and have the other leave.
pub async fn take_over(home: &Path, generation: &str) -> Result<UnixListener, LinkError> {
    let mut old = UnixStream::connect(home.join(uds::SOCKET)).await?;
    let listener = uds::take_over(home)?;
    let request = Envelope::Request {
        id: "1".into(),
        method: "daemon.yield".into(),
        idempotency_key: None,
        traceparent: None,
        params: json!({ "generation": generation }),
    };
    frame::write(&mut old, &request).await?;
    match frame::read(&mut old).await? {
        Some(Envelope::Response {
            reply: Reply::Success { .. },
            ..
        }) => Ok(listener),
        Some(Envelope::Response {
            reply: Reply::Failure { error, .. },
            ..
        }) => Err(LinkError::Refused(error)),
        _ => Err(LinkError::Unreachable("it did not answer".into())),
    }
}

async fn connect_holding(
    home: &Path,
    keep_alive: bool,
    start: Option<&'static Launcher>,
    started: Option<(fs::File, Child)>,
    older: bool,
) -> Result<Option<Connection>, LinkError> {
    let home = match start {
        Some(_) => prepare_home(home)?,
        None => match sei_os::fs::full(home) {
            Ok(home) => home,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        },
    };
    let deadline = Instant::now() + START_TIMEOUT;
    let (mut lock, mut child) = started.unzip();
    let mut patience = GREETING;
    loop {
        let probed = probe(&home, keep_alive, patience, older).await?;
        // A daemon that is only slow is not asked over and over.
        patience = START_TIMEOUT;
        match probed {
            Probe::Ready(mut connection) => {
                connection.launched = child;
                connection.again = start.map(|start| (home, keep_alive, start));
                return Ok(Some(*connection));
            }
            Probe::Missing if start.is_none() => return Ok(None),
            Probe::Missing if lock.is_none() => {
                // Probe again under the lock: another caller may have started it meanwhile.
                lock = Some(start_lock(&home, deadline).await?);
                continue;
            }
            Probe::Missing if child.is_none() => child = Some(start.unwrap()(&home)?),
            Probe::Missing | Probe::Leaving => {}
        }
        if let Some(status) = child.as_mut().map(Child::try_wait).transpose()?.flatten() {
            if status.code() != Some(i32::from(EXIT_INCUMBENT)) {
                return Err(LinkError::Unreachable(format!(
                    "the daemon exited during start ({status})"
                )));
            }
            // The previous daemon still held the Space while it shut down. Start again once
            // it has gone.
            child = None;
        }
        if Instant::now() >= deadline {
            return Err(LinkError::Unreachable(
                "the daemon did not become ready in time".into(),
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Keep everybody else from starting a daemon for the Space at `home`.
pub async fn hold_start(home: &Path) -> Result<fs::File, LinkError> {
    let deadline = Instant::now() + START_TIMEOUT;
    start_lock(&sei_os::fs::full(home)?, deadline).await
}

async fn start_lock(home: &Path, deadline: Instant) -> Result<fs::File, LinkError> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    let file = private(&mut options).open(home.join("run/start.lock"))?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(POLL).await;
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(LinkError::Unreachable(
                    "another client is still starting the daemon".into(),
                ));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_os::net::UnixListener;

    /// The next request, less the parts that belong to one connection.
    async fn asked(stream: &mut UnixStream) -> (String, Value) {
        match frame::read(stream).await.unwrap() {
            Some(Envelope::Request {
                id,
                method,
                idempotency_key,
                params,
                ..
            }) => (id, json!([method, idempotency_key, params])),
            other => panic!("expected a request, got {other:?}"),
        }
    }

    async fn answer(stream: &mut UnixStream, id: String, mut reply: Value) {
        reply["t"] = json!("res");
        reply["id"] = json!(id);
        let reply = serde_json::from_value(reply).unwrap();
        frame::write(stream, &reply).await.unwrap();
    }

    async fn greet(stream: &mut UnixStream, home: &Path) {
        let (id, _) = asked(stream).await;
        let (dev, ino) = sei_os::fs::id(home).unwrap();
        let result = json!({ "protocol_version": PROTOCOL_VERSION,
            "home": { "dev": dev, "ino": ino } });
        answer(stream, id, json!({ "ok": true, "result": result })).await;
    }

    #[tokio::test]
    async fn an_older_daemon_never_receives_a_turn_specific_stop() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Connection::over(stream);
        let home = tempfile::tempdir().unwrap();
        let (ready, ()) = tokio::join!(client.hello(false), greet(&mut peer, home.path()));
        client.ready = ready.unwrap();
        let target = json!({ "session_id": "s", "expected_turn_id": "t" });
        let stop = client.ask("session.stop", target, None).await;
        assert!(matches!(stop, Err(LinkError::Refused(_))));
        let bare = json!({ "session_id": "s" });
        client
            .ask("session.stop", bare.clone(), None)
            .await
            .unwrap();
        assert_eq!(
            asked(&mut peer).await.1,
            json!(["session.stop", null, bare])
        );
        drop(peer);
    }

    #[tokio::test]
    async fn a_request_that_a_closing_daemon_refused_goes_to_the_next_one_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = prepare_home(&dir.path().join("space")).unwrap();
        let listener = UnixListener::bind(home.join(uds::SOCKET)).unwrap();
        let refused = SeiError {
            code: ErrorCode::DaemonShuttingDown,
            message: "the daemon is shutting down".into(),
            retryable: true,
            details: None,
        };
        let daemon = async {
            let (mut closing, _) = listener.accept().await.unwrap();
            greet(&mut closing, &home).await;
            let (id, first) = asked(&mut closing).await;
            answer(&mut closing, id, json!({ "ok": false, "error": refused })).await;
            let (mut next, _) = listener.accept().await.unwrap();
            greet(&mut next, &home).await;
            let (_, second) = asked(&mut next).await;
            // This one closes without having read the request.
            answer(
                &mut next,
                String::new(),
                json!({ "ok": false, "error": refused }),
            )
            .await;
            let (mut last, _) = listener.accept().await.unwrap();
            greet(&mut last, &home).await;
            let (id, third) = asked(&mut last).await;
            assert_eq!([&first, &first], [&second, &third]);
            answer(&mut last, id, json!({ "ok": true, "result": 7 })).await;
            (closing, next, last)
        };
        let client = async {
            let start: &'static Launcher = &|_| unreachable!("one answers already");
            let mut connection = connect(&home, false, Some(start)).await.unwrap().unwrap();
            connection.call("m", json!({ "a": 1 })).await
        };
        let both = async { tokio::join!(client, daemon) };
        let both = tokio::time::timeout(Duration::from_secs(5), both).await;
        let (got, _open) = both.expect("the next daemon was asked");
        assert_eq!(got.unwrap(), 7);
    }

    #[tokio::test]
    async fn only_a_request_that_can_be_told_apart_is_sent_again_after_a_lost_connection() {
        for key in [Some("k".to_owned()), None] {
            let dir = tempfile::tempdir().unwrap();
            let home = prepare_home(&dir.path().join("space")).unwrap();
            let listener = UnixListener::bind(home.join(uds::SOCKET)).unwrap();
            let daemon = async {
                let mut seen = 0;
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    greet(&mut stream, &home).await;
                    let (id, _) = asked(&mut stream).await;
                    seen += 1;
                    if seen == 2 {
                        answer(&mut stream, id, json!({ "ok": true, "result": 7 })).await;
                        std::future::pending::<()>().await;
                    }
                }
            };
            let keyed = key.is_some();
            let client = async {
                let start: &'static Launcher = &|_| unreachable!("one answers already");
                let mut connection = connect(&home, false, Some(start)).await.unwrap().unwrap();
                connection.call_keyed("m", json!({}), key).await
            };
            let got = tokio::select! {
                got = client => got,
                () = daemon => unreachable!(),
                () = tokio::time::sleep(Duration::from_secs(5)) => panic!("no answer"),
            };
            assert_eq!(got.is_ok(), keyed, "{got:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_client_leaves_only_after_the_daemon_saw_it_go() {
        let dir = tempfile::tempdir().unwrap();
        let home = prepare_home(&dir.path().join("space")).unwrap();
        let listener = UnixListener::bind(home.join(uds::SOCKET)).unwrap();
        let client = async { connect(&home, false, None).await.unwrap().unwrap() };
        let daemon = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            greet(&mut stream, &home).await;
            stream
        };
        let (connection, stream) = tokio::join!(client, daemon);
        let (tell, noted) = std::sync::mpsc::channel();
        tokio::spawn(async move {
            let mut stream = stream;
            tokio::io::copy(&mut stream, &mut tokio::io::sink())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            tell.send(()).unwrap();
        });
        drop(connection);
        assert!(noted.try_recv().is_ok());
    }

    #[tokio::test]
    async fn a_connection_that_nobody_answers_is_given_up_for_another() {
        let dir = tempfile::tempdir().unwrap();
        let home = prepare_home(&dir.path().join("space")).unwrap();
        let listener = UnixListener::bind(home.join(uds::SOCKET)).unwrap();
        let daemon = async {
            let (silent, _) = listener.accept().await.unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            greet(&mut stream, &home).await;
            (silent, stream)
        };
        let client = async { connect(&home, false, None).await.unwrap() };
        let both = async { tokio::join!(client, daemon) };
        let both = tokio::time::timeout(START_TIMEOUT, both).await;
        assert!(both.expect("it was asked again").0.is_some());
    }

    #[tokio::test]
    async fn a_daemon_that_leaves_before_reading_the_greeting_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let home = prepare_home(&dir.path().join("space")).unwrap();
        let listener = UnixListener::bind(home.join(uds::SOCKET)).unwrap();
        let daemon = async {
            let (leaving, _) = listener.accept().await.unwrap();
            leaving.readable().await.unwrap();
            drop(leaving);
            let (mut stream, _) = listener.accept().await.unwrap();
            greet(&mut stream, &home).await;
            stream
        };
        let client = async { connect(&home, false, None).await.unwrap() };
        let (found, _stream) = tokio::join!(client, daemon);
        assert!(found.is_some());
    }
}
