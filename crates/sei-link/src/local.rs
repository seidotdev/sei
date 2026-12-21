//! Find the local daemon for one Space directory, starting it on demand.
use crate::{frame, uds};
use sei_types::{
    envelope::{Envelope, Reply},
    error::{ErrorCode, SeiError},
};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::Child,
    time::Duration,
};
use tokio::{net::UnixStream, time::Instant};

pub const PROTOCOL_VERSION: u64 = 1;
// Measured cold start: 31 ms median, 271 ms worst over 20 launches including first-time
// migration. The bound leaves room for slow disks and large upgrades.
const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(25);

#[derive(Debug)]
pub enum LinkError {
    /// The daemon could not be reached or did not become ready.
    Unreachable(String),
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

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(why) => write!(f, "the Sei daemon is unreachable: {why}"),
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
            Self::Unreachable(_) | Self::WrongSpace => ErrorCode::HostUnreachable.exit_code(),
            Self::Io(_) => 1,
        }
    }
}

/// A connection that completed `session.hello`.
pub struct Connection {
    stream: UnixStream,
    next: u64,
    /// The `session.ready` result.
    pub ready: Value,
    /// The daemon this connection cold-started, if it did.
    pub launched: Option<Child>,
}

impl Connection {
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
    /// the reply arrives.
    pub async fn call_streaming(
        &mut self,
        method: &str,
        params: Value,
        idempotency_key: Option<String>,
        mut on_event: impl FnMut(&str, &Value),
    ) -> Result<Value, LinkError> {
        self.next += 1;
        let id = self.next.to_string();
        frame::write(
            &mut self.stream,
            &Envelope::Request {
                id: id.clone(),
                method: method.into(),
                idempotency_key,
                traceparent: None,
                params,
            },
        )
        .await?;
        loop {
            match frame::read(&mut self.stream).await? {
                Some(Envelope::Response { id: got, reply }) if got == id => {
                    return match reply {
                        Reply::Success { result, .. } => Ok(result),
                        Reply::Failure { error, .. } => Err(LinkError::Refused(error)),
                    };
                }
                Some(Envelope::Event {
                    sub_id,
                    topic,
                    data,
                    ..
                }) if sub_id == id => on_event(&topic, &data),
                Some(_) => {}
                None => {
                    return Err(LinkError::Unreachable(
                        "the daemon closed the connection".into(),
                    ));
                }
            }
        }
    }
}

/// Create the Space directory as a private directory.
pub fn prepare_home(home: &Path) -> io::Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home.join("run"))?;
    home.canonicalize()
}

enum Probe {
    Ready(Connection),
    Missing,
    /// The daemon is shutting down. Wait for it to exit, then start a new one.
    Leaving,
}

async fn probe(home: &Path, keep_alive: bool) -> Result<Probe, LinkError> {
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
        Err(e) => return Err(LinkError::Unreachable(e.to_string())),
    };
    let mut connection = Connection {
        stream,
        next: 0,
        ready: Value::Null,
        launched: None,
    };
    let hello = json!({
        "protocol_version": PROTOCOL_VERSION,
        "client": { "kind": "cli", "version": env!("CARGO_PKG_VERSION") },
        "capabilities": [],
        "keep_alive": keep_alive,
    });
    match connection.call("session.hello", hello).await {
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
    // A path alias or a moved socket must not reach another Space.
    let meta = fs::metadata(home)?;
    if connection.ready["home"] != json!({ "dev": meta.dev(), "ino": meta.ino() }) {
        return Err(LinkError::WrongSpace);
    }
    Ok(Probe::Ready(connection))
}

/// Starts the daemon for a Space directory and returns its process.
pub type Launcher = dyn Fn(&Path) -> io::Result<Child>;

/// Connect to the Space's daemon. Without `start`, report `None` when no daemon runs.
/// With `start`, one caller at a time may launch it under `run/start.lock`.
/// Exit status of a daemon that found another one holding its Space (`EX_TEMPFAIL`).
pub const EXIT_INCUMBENT: u8 = 75;

pub async fn connect(
    home: &Path,
    keep_alive: bool,
    start: Option<&Launcher>,
) -> Result<Option<Connection>, LinkError> {
    let home = match start {
        Some(_) => prepare_home(home)?,
        None => match home.canonicalize() {
            Ok(home) => home,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        },
    };
    let deadline = Instant::now() + START_TIMEOUT;
    let mut lock = None;
    let mut child: Option<Child> = None;
    loop {
        match probe(&home, keep_alive).await? {
            Probe::Ready(mut connection) => {
                connection.launched = child;
                return Ok(Some(connection));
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

async fn start_lock(home: &Path, deadline: Instant) -> Result<fs::File, LinkError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(home.join("run/start.lock"))?;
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

    #[tokio::test]
    async fn a_daemon_that_leaves_before_reading_the_greeting_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let home = prepare_home(dir.path()).unwrap();
        let listener = tokio::net::UnixListener::bind(home.join(uds::SOCKET)).unwrap();
        let meta = fs::metadata(&home).unwrap();
        let daemon = async {
            let (leaving, _) = listener.accept().await.unwrap();
            leaving.readable().await.unwrap();
            drop(leaving);
            let (mut stream, _) = listener.accept().await.unwrap();
            let Some(Envelope::Request { id, .. }) = frame::read(&mut stream).await.unwrap() else {
                panic!("expected a greeting");
            };
            let result = json!({ "home": { "dev": meta.dev(), "ino": meta.ino() } });
            let reply = json!({ "t": "res", "id": id, "ok": true, "result": result });
            frame::write(&mut stream, &serde_json::from_value(reply).unwrap())
                .await
                .unwrap();
            stream
        };
        let client = async { connect(&home, false, None).await.unwrap() };
        let (found, _stream) = tokio::join!(client, daemon);
        assert!(found.is_some());
    }
}
