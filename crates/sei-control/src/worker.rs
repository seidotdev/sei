//! The daemon's side of a Worker: start `sei worker` with its stdio as the link, serve that link
//! as `WorkerOnly`, and make sure the Worker's process group is gone afterwards.
//!
//! A Worker's turn can outlive the daemon. For that, the Worker listens on a socket of its own,
//! and a file beside it holds what the next daemon must know to go on with the turn.
use crate::interaction::invalid;
use crate::remote::{Ask, Hosts, Remote};
use sei_link::frame;
use sei_store::{BlobStore, QueueStore, SessionStore, sqlite::StorePool};
use sei_types::{
    envelope::{Envelope, Flag, Position, Reply},
    error::{ErrorCode, SeiError},
    event::{EventContent, Outcome, Phase, Source, Subject},
    id::{EventId, HostId, ProjectId},
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{DelegatedSession, ExpectedHead, NewEvent, TurnSettlement},
};
use sei_worker::{
    link::{CANCEL, LEAVE, TOOL_ANSWER, TOOLS_END},
    session::Hold,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch},
};

/// How long a Worker gets to cancel its turn and stop its harness before it is killed. Its
/// process groups then stop themselves.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(8);
/// How long a Worker whose socket answers may take to say who it is.
const GREETING: Duration = Duration::from_secs(5);
/// The longest socket path every supported system takes.
pub(crate) const MAX_SOCKET_PATH: usize = 100;

/// Where a Worker waits for the next daemon: `<post>.sock` and `<post>.json`, outside the
/// temporary directory, which its harness may write to.
pub(crate) struct Post(PathBuf);

impl Post {
    pub const DIR: &str = "run/w";

    pub fn at(home: &Path, id: &str) -> Self {
        Self(home.join(Self::DIR).join(id))
    }

    pub fn socket(&self) -> PathBuf {
        self.0.with_extension("sock")
    }

    pub fn remove(&self) {
        for name in ["sock", "json"] {
            let _ = std::fs::remove_file(self.0.with_extension(name));
        }
    }
}

/// Start a Worker with the base environment, telemetry opt-outs and `values` only.
/// It uses `tmp` as its temporary directory. Without a daemon it goes on for `window`. It is of the
/// Sei at `host`, or of this one.
pub(crate) fn command(
    post: &Post,
    tmp: &Path,
    values: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    window: Duration,
    host: Option<&Path>,
) -> io::Result<tokio::process::Command> {
    for dir in [Some(tmp), post.0.parent()].into_iter().flatten() {
        sei_os::fs::home(dir)?;
    }
    let mut command = tokio::process::Command::new(match host {
        Some(host) => host.into(),
        None => std::env::current_exe()?,
    });
    command.arg("work");
    let socket = post.socket();
    // On Windows it ends with this daemon.
    if cfg!(unix) && !window.is_zero() && socket.as_os_str().len() <= MAX_SOCKET_PATH {
        command.arg("--rejoin").arg(socket);
        command.args(["--window-secs", &window.as_secs().to_string()]);
    }
    command
        .env_clear()
        .envs(sei_worker::process::harness_env())
        .envs(values)
        .env("TMPDIR", tmp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // What Windows calls it. The user's own would be shared, and Codex lets a command write there.
    #[cfg(windows)]
    command.env("TEMP", tmp).env("TMP", tmp);
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}

/// Ask a Worker to end now.
pub(crate) async fn leave(writer: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
    tell(writer, LEAVE).await
}

/// What a daemon keeps about a Worker for the one after it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    /// Of a Worker on this machine.
    pid: u32,
    /// The other machine it runs on.
    #[serde(default)]
    host: Option<HostId>,
    session: DelegatedSession,
    /// `None` for a Bot.
    project: Option<ProjectId>,
    env: Vec<String>,
    harness: String,
    native_session: Option<String>,
    context: Value,
    /// Hashes of the permissions it has at the credential proxy.
    #[serde(default)]
    leases: std::collections::BTreeMap<String, String>,
}

/// How a turn on a Worker ended for this daemon.
pub(crate) enum Ended {
    /// The Worker's final report. It waits for [`Runtime::settle`] to say it is stored.
    Reported(Value),
    /// The Worker left without one.
    Gone,
    /// It goes on, for the next daemon.
    Parked,
    /// The machine it was on has been away for too long.
    Lost,
    /// It was ended because the disk was nearly full and nothing could make it stand still.
    Full,
}

/// A `WorkerOnly` connection reaches only the Worker methods; every management method is
/// refused whatever the Worker sends.
fn admit(method: &str) -> Result<(), SeiError> {
    match method {
        "worker.claim" | "worker.report" | "worker.events" | "worker.delta" | "worker.blob"
        | "worker.process" | "worker.check" | "worker.candidate" | "worker.steer"
        | "worker.steered" | "worker.running" | "worker.opened" | "worker.handed_over"
        | "worker.diary" | "worker.tool" => Ok(()),
        _ => Err(SeiError {
            code: ErrorCode::ScopeForbidden,
            message: format!("a Worker connection cannot call {method}"),
            retryable: false,
            details: None,
        }),
    }
}

/// Read a Worker's frames for as long as the link lasts. What runs without a turn is noted on
/// `hold` as it arrives; everything else waits for the next turn or sweep.
///
/// Unbounded, so a full queue never hides a changed count. During a turn a Worker waits for
/// each reply, so little can queue up.
fn read_link<R>(mut reader: R, hold: Arc<Hold>) -> mpsc::UnboundedReceiver<Envelope>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(frame)) = frame::read(&mut reader).await {
            if let Envelope::Event { data, .. } = &frame {
                hold.set(data["pending"].as_array().map_or(0, Vec::len));
                if data["facts"].as_array().is_none_or(Vec::is_empty) {
                    continue;
                }
            }
            if tx.send(frame).is_err() {
                break;
            }
        }
        // The Worker is gone, and its work with it.
        hold.set(0);
    });
    rx
}

/// The facts a background event carries.
fn facts(mut data: Value) -> Vec<Value> {
    match data["facts"].take() {
        Value::Array(facts) => facts,
        _ => Vec::new(),
    }
}

/// The daemon's end of one Worker link.
struct Link {
    frames: mpsc::UnboundedReceiver<Envelope>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    /// A claim the Worker made that has no activity yet.
    claim: Option<String>,
    /// A final report that has no answer yet.
    report: Option<String>,
    /// Facts about work that ended without a turn, not yet stored.
    late: Vec<Value>,
}

/// Resolves once the daemon leaves its work to a successor.
pub(crate) async fn left(leaving: &mut watch::Receiver<bool>) {
    if leaving.wait_for(|l| *l).await.is_err() {
        std::future::pending().await
    }
}

/// Resolves once an editor takes back what it lent.
async fn taken_back(lent: &mut Option<watch::Receiver<()>>) {
    match lent {
        Some(over) => while over.changed().await.is_ok() {},
        None => std::future::pending().await,
    }
}

/// Resolves once a tool of the project answered.
async fn answered(desk: &mut Option<crate::daemon::Desk>) -> Value {
    match desk {
        Some(desk) => desk.answered().await,
        None => std::future::pending().await,
    }
}

/// Tell the Worker something it does not answer.
async fn tell(writer: &mut (impl AsyncWrite + Unpin), topic: &str) -> io::Result<()> {
    tell_of(writer, topic, Value::Null).await
}

async fn tell_of(
    writer: &mut (impl AsyncWrite + Unpin),
    topic: &str,
    data: Value,
) -> io::Result<()> {
    let event = Envelope::Event {
        sub_id: String::new(),
        topic: topic.into(),
        position: Position::Live { ephemeral: Flag },
        data,
    };
    frame::write(writer, &event).await
}

/// What a Worker says of itself to whoever joins it.
struct Greeted {
    link: Link,
    groups: Groups,
    /// Tools that run in it now.
    tools: Value,
}

impl Link {
    fn over(
        read: impl AsyncRead + Unpin + Send + 'static,
        write: impl AsyncWrite + Unpin + Send + 'static,
        hold: &Arc<Hold>,
        late: Vec<Value>,
    ) -> Self {
        Self {
            frames: read_link(read, hold.clone()),
            writer: Box::new(write),
            claim: None,
            report: None,
            late,
        }
    }

    /// Without anybody at the other end.
    fn none() -> Self {
        Self::over(
            tokio::io::empty(),
            tokio::io::sink(),
            &Arc::default(),
            Vec::new(),
        )
    }

    /// Go on with a Worker that has this turn, or ask it to end if it has another.
    async fn join(
        mut read: impl AsyncRead + Unpin + Send + 'static,
        mut write: impl AsyncWrite + Unpin + Send + 'static,
        session: &DelegatedSession,
        hold: &Arc<Hold>,
    ) -> io::Result<Greeted> {
        let said = tokio::time::timeout(GREETING, frame::read(&mut read)).await;
        let turn = session.physical_session_id.to_string();
        let data = match said {
            Ok(Ok(Some(Envelope::Event { data, .. }))) if data["turn"] == turn => data,
            // Such as a connection that ended again.
            Ok(Err(e)) => return Err(e),
            Ok(Ok(None)) => return Err(io::ErrorKind::UnexpectedEof.into()),
            _ => {
                let _ = tell(&mut write, LEAVE).await;
                return Err(io::Error::other("it does not have the turn on record"));
            }
        };
        hold.set(data["pending"].as_array().map_or(0, Vec::len));
        let group = |report: &str| {
            let pid = data["last"][report]["pid"].as_u64()?;
            u32::try_from(pid).ok()
        };
        let groups = Groups {
            harness: group("worker.process"),
            check: group("worker.check"),
        };
        let tools = data["last"]["worker.running"]["tools"].clone();
        let link = Self::over(read, write, hold, facts(data));
        Ok(Greeted {
            link,
            groups,
            tools,
        })
    }

    /// Take in what arrived without a turn. `false` when the Worker is gone.
    fn drain(&mut self) -> bool {
        loop {
            match self.frames.try_recv() {
                Ok(Envelope::Event { data, .. }) => self.late(data),
                Ok(Envelope::Request { id, method, .. }) if method == "worker.claim" => {
                    self.claim = Some(id);
                }
                // The last daemon stored the turn's end but could not say so any more.
                Ok(Envelope::Request { id, method, .. }) if method == "worker.report" => {
                    self.report = Some(id);
                }
                // An idle Worker has nothing else to ask.
                Ok(_) => return false,
                Err(mpsc::error::TryRecvError::Empty) => return true,
                Err(mpsc::error::TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn late(&mut self, data: Value) {
        self.late.extend(facts(data));
    }

    async fn reply(&mut self, id: String, result: Result<Value, SeiError>) -> io::Result<()> {
        let reply = match result {
            Ok(result) => Reply::Success { ok: Flag, result },
            Err(error) => Reply::Failure { ok: Flag, error },
        };
        frame::write(&mut self.writer, &Envelope::Response { id, reply }).await
    }

    /// Hand out `activity`, pass what the Worker reports during the turn to `host`, return its
    /// end. Without an activity the Worker has its turn already. `given` says whether it had
    /// taken the activity by the end.
    async fn serve(
        &mut self,
        activity: Option<Value>,
        host: &mut TurnHost<'_>,
        given: &mut bool,
    ) -> io::Result<Ended> {
        *given |= activity.is_none();
        if let (Some(activity), Some(id)) = (&activity, self.claim.take()) {
            *given = true;
            self.reply(id, Ok(activity.clone())).await?;
        }
        let turn = host.turn.clone();
        let mut cancel = turn.cancel.subscribe();
        let mut leaving = host.leaving.clone();
        let mut cancelled = false;
        let mut lent = turn.lent.get().map(|lent| lent.over.clone());
        loop {
            // Between two requests, so none is ever cut in half. One that waits here unread is
            // sent again to the next daemon.
            let frame = tokio::select! {
                biased;
                // Only a turn that it has can be reported as cancelled.
                () = async { drop(cancel.wait_for(|c| *c).await) }, if *given && !cancelled => {
                    cancelled = true;
                    tell(&mut self.writer, CANCEL).await?;
                    continue;
                }
                () = taken_back(&mut lent), if *given => {
                    lent = None;
                    let turn = json!(host.session.physical_session_id);
                    tell_of(&mut self.writer, TOOLS_END, turn).await?;
                    continue;
                }
                () = left(&mut leaving), if *given => return Ok(Ended::Parked),
                answer = answered(&mut host.desk) => {
                    tell_of(&mut self.writer, TOOL_ANSWER, answer).await?;
                    continue;
                }
                () = turn.steer.notified() => {
                    // Only a nudge. The Worker asks for the guidance while its turn runs.
                    tell(&mut self.writer, "turn.steer").await?;
                    continue;
                }
                frame = self.frames.recv() => frame,
            };
            let Some(frame) = frame else {
                return Ok(Ended::Gone);
            };
            let (id, method, params) = match frame {
                Envelope::Request {
                    id, method, params, ..
                } => (id, method, params),
                Envelope::Event { data, .. } => {
                    self.late(data);
                    continue;
                }
                _ => return Ok(Ended::Gone),
            };
            if method == "worker.report" {
                self.report = Some(id);
                return Ok(Ended::Reported(params));
            }
            let result = match admit(&method) {
                Err(e) => Err(e),
                Ok(()) => match method.as_str() {
                    "worker.claim" => match &activity {
                        Some(activity) => {
                            *given = true;
                            Ok(activity.clone())
                        }
                        // It has nothing of the turn this daemon was told it runs.
                        None => return Ok(Ended::Gone),
                    },
                    _ => host.handle(&method, params).await,
                },
            };
            self.reply(id, result).await?;
        }
    }
}

/// A Worker with its vendor process loaded, serving one Session's turns.
pub(crate) struct Runtime {
    /// The last turn it was given.
    pub session: DelegatedSession,
    pub project: Option<ProjectId>,
    /// The approved variables it was started with.
    pub env: Vec<String>,
    /// The harness it runs, and the native session that is open in it.
    pub harness: String,
    pub native_session: Option<String>,
    /// What the next daemon needs to go on with the turn, as the caller gave it.
    pub context: Value,
    /// Tools that ran when this daemon joined the Worker.
    pub tools: Value,
    /// Set when the next daemon could not join it.
    pub pinned: bool,
    /// What it may ask the credential proxy for.
    pub leases: crate::daemon::proxy::Leases,
    /// The harness of a plugin as it was tried out when this was started with it.
    pub print: Option<String>,
    /// The plugin that this harness comes from, and which version of that.
    pub engine: Option<(sei_types::id::PluginId, String)>,
    running: Option<Running>,
}

/// The Worker's process, and how to reach it.
#[cfg_attr(
    windows,
    expect(
        clippy::large_enum_variant,
        reason = "there is one for each Worker, not many"
    )
)]
enum Process {
    Here {
        /// Its own for as long as the link is open.
        pid: u32,
        /// `None` when an earlier daemon started it.
        child: Option<tokio::process::Child>,
        /// It and all that it started, which Windows ends when this daemon is gone, however that
        /// came. No other daemon joins it: nothing there proves which Worker a process is.
        #[cfg(windows)]
        tree: Option<sei_worker::process::Guard>,
    },
    There {
        remote: Remote,
        id: String,
        window: Duration,
    },
}

impl Process {
    /// Suspend it with all it started, or let it go on. `true` once all of it stands still.
    async fn suspend(&self, on: bool) -> bool {
        match self {
            Self::Here { pid, .. } => {
                matches!(sei_worker::process::suspend(*pid, on).await, Ok(true))
            }
            Self::There { remote, id, .. } => {
                let suspend = Ask::Suspend { id: id.clone(), on };
                (remote.ask(&suspend).await).is_ok_and(|said| said["still"] == true)
            }
        }
    }

    /// Whether something can make it stand still. Windows has no documented way to do that.
    fn can_be_held(&self) -> bool {
        cfg!(unix) || matches!(self, Self::There { .. })
    }

    /// Only while the link is open.
    async fn kill(&self) {
        match self {
            #[cfg(windows)]
            Self::Here {
                tree: Some(tree), ..
            } => tree.kill(),
            Self::Here { pid, .. } => drop(kill(*pid)),
            Self::There { remote, id, .. } => {
                drop(remote.ask(&Ask::Kill { id: id.clone() }).await);
            }
        }
    }
}

struct Running {
    process: Process,
    link: Link,
    hold: Arc<Hold>,
    /// The process groups the Worker started. If it dies, their guards stop them; this end
    /// only looks whether they are gone.
    groups: Groups,
    /// Temporary files of the Worker and everything it runs.
    tmp: PathBuf,
    post: Post,
}

/// The vendor's process group and the running check's.
#[derive(Clone, Copy, Default)]
pub(crate) struct Groups {
    harness: Option<u32>,
    check: Option<u32>,
}

impl Running {
    /// Close the link, which asks the Worker to stop its vendor process and leave. Returns
    /// the facts not stored yet, including what it said on the way out, and whether every
    /// process it started was seen gone.
    async fn stop(self) -> (Vec<Value>, bool) {
        let Self {
            process,
            mut link,
            groups,
            tmp,
            post,
            ..
        } = self;
        link.drain();
        let Link {
            mut frames,
            mut writer,
            mut late,
            ..
        } = link;
        #[cfg(windows)]
        let own;
        let (pid, mut child) = match process {
            #[cfg(unix)]
            Process::Here { pid, child } => (pid, child),
            #[cfg(windows)]
            Process::Here { pid, child, tree } => {
                own = tree;
                (pid, child)
            }
            Process::There { remote, id, .. } => {
                let _ = tell(&mut writer, LEAVE).await;
                let groups = [groups.harness, groups.check];
                let groups = groups.into_iter().flatten().collect();
                let saying = async {
                    while let Some(frame) = frames.recv().await {
                        if let Envelope::Event { data, .. } = frame {
                            late.extend(facts(data));
                        }
                    }
                };
                let stop = Ask::Stop { id, groups };
                let _ = tokio::join!(
                    tokio::time::timeout(STOP_GRACE * 2, saying),
                    remote.ask(&stop),
                );
                post.remove();
                // Nothing of it runs on this machine. What does there, if it is out of reach now,
                // is ended when that connects again.
                return (late, true);
            }
        };
        let left = tokio::time::timeout(STOP_GRACE, async {
            let _ = tell(&mut writer, LEAVE).await;
            match &mut child {
                Some(child) => child.wait().await.is_ok_and(|status| status.success()),
                // Its end of the link closes when it goes. How it went is not known.
                None => {
                    while let Some(frame) = frames.recv().await {
                        if let Envelope::Event { data, .. } = frame {
                            late.extend(facts(data));
                        }
                    }
                    false
                }
            }
        })
        .await;
        match &mut child {
            // Not waited on yet, so this is still our child.
            Some(child) if left.is_err() => drop(child.kill().await),
            None if left.is_err() => drop(kill(pid)),
            _ => {}
        }
        drop(writer);
        post.remove();
        // Nobody gets the files that it worked on before all of it is gone.
        #[cfg(windows)]
        let left = match own {
            Some(tree) => {
                tree.end().await;
                Ok(true)
            }
            None => left,
        };
        let mut clean = true;
        if !matches!(left, Ok(true)) {
            for group in [groups.harness, groups.check].into_iter().flatten() {
                clean &= sei_worker::process::gone_within(group, STOP_GRACE).await;
            }
        }
        // What is left here if this fails goes when the next daemon starts.
        if clean {
            let _ = sei_worker::process::clear(&tmp).await;
        }
        while let Ok(frame) = frames.try_recv() {
            if let Envelope::Event { data, .. } = frame {
                late.extend(facts(data));
            }
        }
        (late, clean)
    }
}

/// Only for a Worker whose link is still open, which proves that the PID is its own.
#[cfg(unix)]
pub(crate) fn kill(pid: u32) -> io::Result<()> {
    use nix::{sys::signal, unistd::Pid};
    Ok(signal::kill(
        Pid::from_raw(pid as i32),
        signal::Signal::SIGKILL,
    )?)
}

/// Nothing is ended by its PID on Windows, where that may be another process's by now.
#[cfg(windows)]
pub(crate) fn kill(_: u32) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// What names a Worker of this Session in paths. Short, because some tools put sockets there and
/// those paths are limited.
fn short(session: &DelegatedSession) -> String {
    let id = session.session_id.to_string();
    id[id.len() - 10..].to_owned()
}

/// Find a Worker again whose connection ended. `None` once its machine has been away for longer
/// than the Worker goes on alone, or says that it is gone. Being out of reach is no proof that it
/// stopped, so while an emergency stop holds the turn only the machine itself can end the wait.
async fn find(
    remote: &Remote,
    id: &str,
    window: Duration,
    session: &DelegatedSession,
    hold: &Arc<Hold>,
    turn: &crate::live::Turn,
) -> Option<Greeted> {
    let mut held = turn.hold.subscribe();
    let until = tokio::time::Instant::now() + window;
    let late = async {
        tokio::time::sleep_until(until).await;
        let _ = held.wait_for(|held| !*held).await;
    };
    let found = async {
        loop {
            remote.back().await;
            let rejoin = Ask::Rejoin { id: id.to_owned() };
            let joined = match remote.stream(&rejoin).await {
                Ok((_, stream)) => {
                    let (read, write) = tokio::io::split(stream);
                    Link::join(read, write, session, hold).await
                }
                Err(e) => Err(e),
            };
            match joined {
                Ok(found) => return Some(found),
                Err(e) if e.kind() == io::ErrorKind::Other => return None,
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    };
    tokio::select! {
        found = found => found,
        () = late => None,
    }
}

/// A Worker from an earlier daemon, and the permissions on its record.
type Joined = (
    sei_worker::session::Loaded<Runtime>,
    std::collections::BTreeMap<String, String>,
);

/// Join the Workers that an earlier daemon left at work. What is left of others is removed.
pub(crate) async fn rejoin(home: &Path, hosts: &Arc<Hosts>, window: Duration) -> Vec<Joined> {
    let mut joining = tokio::task::JoinSet::new();
    let posts = std::fs::read_dir(home.join(Post::DIR));
    for file in posts.into_iter().flatten().flatten() {
        let path = file.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("json") => {
                let tmp = home
                    .join(crate::daemon::TMP)
                    .join(path.file_stem().unwrap_or_default());
                let hosts = hosts.clone();
                joining.spawn(async move {
                    let post = Post(path);
                    match Runtime::join(&post, tmp, &hosts, window).await {
                        Ok(joined) => Some(joined),
                        Err(e) => {
                            crate::log!("sei: a Worker was not joined: {e}");
                            post.remove();
                            None
                        }
                    }
                });
            }
            Some("sock") if path.with_extension("json").exists() => {}
            Some("sock") => {
                // Nothing is known of its turn, which is settled as lost: it must not go on.
                if let Ok(mut stream) = sei_os::net::UnixStream::connect(&path).await {
                    let _ = tell(&mut stream, LEAVE).await;
                }
                let _ = std::fs::remove_file(path);
            }
            _ => drop(std::fs::remove_file(path)),
        }
    }
    joining.join_all().await.into_iter().flatten().collect()
}

impl Drop for Runtime {
    /// Covers every path that does not wait for the stop, including a cancelled request.
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            tokio::spawn(async move { running.stop().await });
        }
    }
}

impl Runtime {
    /// Start a Worker with the variables approved for this Session. Its temporary directory
    /// is in the Space at `home` and is removed with it. Without a daemon it goes on for `window`.
    #[allow(clippy::too_many_arguments)] // one per thing that differs
    pub(crate) fn start(
        session: &DelegatedSession,
        project: Option<ProjectId>,
        harness: String,
        env: Vec<String>,
        values: Vec<(std::ffi::OsString, std::ffi::OsString)>,
        home: &Path,
        window: Duration,
        host: Option<&Path>,
    ) -> io::Result<sei_worker::session::Loaded<Self>> {
        let id = short(session);
        let tmp = sei_os::fs::below(home, crate::daemon::TMP)?.join(&id);
        sei_os::fs::below(home, Post::DIR)?;
        let post = Post::at(home, &id);
        let command = command(&post, &tmp, values, window, host)?;
        #[cfg(unix)]
        let mut child = { command }.spawn()?;
        #[cfg(windows)]
        let (mut child, tree) = sei_worker::process::start(command)?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the Worker exited at start"))?;
        let hold = Arc::<Hold>::default();
        let (read, write) = (child.stdout.take(), child.stdin.take());
        let link = Link::over(
            read.expect("piped"),
            write.expect("piped"),
            &hold,
            Vec::new(),
        );
        let process = Process::Here {
            pid,
            child: Some(child),
            #[cfg(windows)]
            tree: Some(tree),
        };
        Ok(Self::fresh(
            session, project, harness, env, process, link, hold, tmp, post,
        ))
    }

    /// The same on another machine, in the copy of the checkout that it has.
    pub(crate) async fn start_there(
        session: &DelegatedSession,
        project: Option<ProjectId>,
        harness: String,
        given: Option<Value>,
        home: &Path,
        remote: Remote,
        window: Duration,
    ) -> io::Result<sei_worker::session::Loaded<Self>> {
        let id = short(session);
        let start = Ask::Start {
            id: id.clone(),
            given,
            window_secs: window.as_secs(),
        };
        let (_, stream) = remote.stream(&start).await?;
        let (read, write) = tokio::io::split(stream);
        let hold = Arc::<Hold>::default();
        let link = Link::over(read, write, &hold, Vec::new());
        let post = Post::at(home, &id);
        sei_os::fs::below(home, Post::DIR)?;
        let process = Process::There { remote, id, window };
        Ok(Self::fresh(
            session,
            project,
            harness,
            Vec::new(),
            process,
            link,
            hold,
            PathBuf::new(),
            post,
        ))
    }

    #[allow(clippy::too_many_arguments)] // one per field that differs
    fn fresh(
        session: &DelegatedSession,
        project: Option<ProjectId>,
        harness: String,
        env: Vec<String>,
        process: Process,
        link: Link,
        hold: Arc<Hold>,
        tmp: PathBuf,
        post: Post,
    ) -> sei_worker::session::Loaded<Self> {
        sei_worker::session::Loaded {
            runtime: Self {
                session: session.clone(),
                project,
                env,
                harness,
                native_session: None,
                context: Value::Null,
                tools: Value::Null,
                pinned: false,
                leases: Default::default(),
                print: None,
                engine: None,
                running: Some(Running {
                    process,
                    link,
                    hold: hold.clone(),
                    groups: Groups::default(),
                    tmp,
                    post,
                }),
            },
            hold,
        }
    }

    /// The other machine it is on.
    pub(crate) fn host(&self) -> Option<HostId> {
        match &self.running.as_ref()?.process {
            Process::Here { .. } => None,
            Process::There { remote, .. } => Some(remote.host),
        }
    }

    /// Connect to a Worker that an earlier daemon started, once it proves to be the one on record.
    /// One on another machine is joined once that connects.
    async fn join(
        post: &Post,
        tmp: PathBuf,
        hosts: &Arc<Hosts>,
        window: Duration,
    ) -> io::Result<Joined> {
        let record = tokio::fs::read(post.0.with_extension("json")).await?;
        let record: Record = serde_json::from_slice(&record)?;
        if cfg!(windows) && record.host.is_none() {
            let why = "on Windows itself a Worker ends with the daemon that started it";
            return Err(io::Error::other(why));
        }
        let hold = Arc::<Hold>::default();
        let (process, greeted) = match record.host {
            Some(host) => {
                let remote = Remote {
                    hosts: hosts.clone(),
                    host,
                };
                let id = short(&record.session);
                let greeted = Greeted {
                    link: Link::none(),
                    groups: Groups::default(),
                    tools: Value::Null,
                };
                (Process::There { remote, id, window }, greeted)
            }
            None => {
                let stream = sei_os::net::UnixStream::connect(post.socket()).await?;
                if sei_os::net::is_of_another_user(&stream)
                    || sei_os::net::process_of(&stream)? != Some(record.pid)
                {
                    return Err(io::Error::other("another process answers in its place"));
                }
                let (read, write) = stream.into_split();
                let greeted = Link::join(read, write, &record.session, &hold).await?;
                let process = Process::Here {
                    pid: record.pid,
                    child: None,
                    #[cfg(windows)]
                    tree: None,
                };
                (process, greeted)
            }
        };
        let runtime = Self {
            session: record.session,
            project: record.project,
            env: record.env,
            harness: record.harness,
            native_session: record.native_session,
            print: (record.context["print"].as_str()).map(str::to_owned),
            engine: serde_json::from_value(record.context["plugin"].clone()).unwrap_or_default(),
            context: record.context,
            tools: greeted.tools,
            pinned: false,
            leases: Default::default(),
            running: Some(Running {
                process,
                link: greeted.link,
                hold: hold.clone(),
                groups: greeted.groups,
                tmp,
                post: Post(post.0.clone()),
            }),
        };
        Ok((sei_worker::session::Loaded { runtime, hold }, record.leases))
    }

    /// Write down what the next daemon must know, for `session`'s turn. Best effort: without it
    /// the turn ends with this daemon.
    pub(crate) fn note(&mut self, session: &DelegatedSession) {
        let running = self.running.as_ref().expect("not stopped");
        self.session = session.clone();
        let (pid, host) = match &running.process {
            Process::Here { pid, .. } => (*pid, None),
            Process::There { remote, .. } => (0, Some(remote.host)),
        };
        if cfg!(windows) && host.is_none() {
            self.pinned = true;
            return;
        }
        let record = Record {
            pid,
            host,
            session: self.session.clone(),
            project: self.project,
            env: self.env.clone(),
            harness: self.harness.clone(),
            native_session: self.native_session.clone(),
            context: self.context.clone(),
            leases: self.leases.hashes.clone(),
        };
        let write = || {
            if host.is_none() && running.post.socket().as_os_str().len() > MAX_SOCKET_PATH {
                return Err(io::Error::other("this Space's path is too long"));
            }
            let staged = running.post.0.with_extension("new");
            let mut file = std::fs::OpenOptions::new();
            let file = sei_os::fs::private(file.write(true).create(true).truncate(true));
            io::Write::write_all(&mut file.open(&staged)?, &serde_json::to_vec(&record)?)?;
            std::fs::rename(staged, running.post.0.with_extension("json"))
        };
        let written = write();
        self.pinned = written.is_err();
        if let Err(e) = written {
            crate::log!("sei: this turn cannot outlive the daemon: {e}");
        }
    }

    /// Let what an earlier daemon suspended go on, now that the link proved whose it is.
    pub(crate) async fn thaw(&self) {
        if let Some(running) = &self.running {
            running.process.suspend(false).await;
        }
    }

    pub(crate) fn tmp(&self) -> Option<&Path> {
        self.running.as_ref().map(|r| r.tmp.as_path())
    }

    /// Have what still works after a turn stand still, or go on. `false` when it could only be
    /// ended, and is to be unloaded.
    pub(crate) async fn pause(&mut self, on: bool) -> bool {
        let Some(running) = &self.running else {
            return true;
        };
        match &running.process {
            Process::There { .. } => true,
            process if process.can_be_held() => {
                process.suspend(on).await;
                true
            }
            process => {
                process.kill().await;
                false
            }
        }
    }

    /// Let the Worker go on with its work without this daemon.
    pub(crate) fn leave(mut self) {
        drop(self.running.take());
    }

    /// Give the Worker one turn and return how it ended. Without an `activity` it has the turn
    /// already. A cancelled turn is still reported. `given` is false when it never got the turn.
    pub(crate) async fn turn(
        &mut self,
        activity: Option<Value>,
        host: &mut TurnHost<'_>,
        given: &mut bool,
    ) -> io::Result<Ended> {
        let running = self.running.as_mut().expect("not stopped");
        self.session = host.session.clone();
        host.groups = Groups {
            check: running.groups.check.filter(|_| activity.is_none()),
            ..running.groups
        };
        let turn = host.turn.clone();
        let mut leaving = host.leaving.clone();
        let mut brake = host.brake.clone();
        let mut activity = activity;
        // Nothing could hold it once it works, so it does not begin before there is room.
        if let (Some(_), false, Some(brake)) =
            (&activity, running.process.can_be_held(), &mut brake)
        {
            let mut cancel = turn.cancel.subscribe();
            tokio::select! {
                biased;
                _ = cancel.wait_for(|cancelled| *cancelled) => {
                    // Do not hand out the pending claim just to send a cancel after it.
                    return Ok(Ended::Reported(json!({
                        "outcome": { "end": { "status": "cancelled" } }
                    })));
                }
                room = brake.wait_for(|low| !*low) => {
                    room.map_err(|_| io::Error::other("disk monitoring stopped"))?;
                }
            }
        }
        let ended = loop {
            let mut cancel = turn.cancel.subscribe();
            let mut hold = turn.hold.subscribe();
            let process = &running.process;
            let stuck = async {
                let _ = cancel.wait_for(|c| *c).await;
                tokio::time::sleep(STOP_GRACE).await;
                // What cannot be made to stand still is ended: a stop leaves nothing that works on.
                if *hold.borrow() && process.can_be_held() {
                    let still = process.suspend(true).await;
                    (turn.frozen).store(still, std::sync::atomic::Ordering::Relaxed);
                    let _ = hold.wait_for(|held| !*held).await;
                    (turn.frozen).store(false, std::sync::atomic::Ordering::Relaxed);
                    process.suspend(false).await;
                }
                // Without it the link ends, and so does the turn.
                process.kill().await;
                std::future::pending::<()>().await;
            };
            // Another machine looks after its own disk.
            let mut brake = (brake.as_mut()).filter(|_| matches!(process, Process::Here { .. }));
            let full = std::sync::atomic::AtomicBool::new(false);
            let braked = async {
                while let Some(brake) = &mut brake
                    && brake.wait_for(|low| *low).await.is_ok()
                {
                    if !process.can_be_held() {
                        full.store(true, std::sync::atomic::Ordering::Relaxed);
                        process.kill().await;
                        break;
                    }
                    process.suspend(true).await;
                    let _ = brake.wait_for(|low| !*low).await;
                    // An emergency stop may hold it for longer.
                    if !*turn.hold.borrow() {
                        process.suspend(false).await;
                    }
                }
                std::future::pending::<()>().await;
            };
            let ended = tokio::select! {
                ended = running.link.serve(activity.take(), host, given) => ended,
                () = stuck => unreachable!(),
                () = braked => unreachable!(),
            };
            (turn.frozen).store(false, std::sync::atomic::Ordering::Relaxed);
            // Before anybody hears that the turn is over.
            #[cfg(windows)]
            if let Process::Here {
                tree: Some(tree), ..
            } = &running.process
                && matches!(ended, Ok(Ended::Gone) | Err(_))
            {
                tree.end().await;
            }
            if full.load(std::sync::atomic::Ordering::Relaxed)
                && matches!(ended, Ok(Ended::Gone) | Err(_))
            {
                break Ok(Ended::Full);
            }
            let Process::There { remote, id, window } = &running.process else {
                break ended;
            };
            if !*given || !matches!(ended, Ok(Ended::Gone) | Err(_)) {
                break ended;
            }
            let late = std::mem::take(&mut running.link.late);
            // What is left of a connection keeps the port of the Space, which has to open that anew
            // before this Worker can come again.
            running.link = Link::none();
            let found = tokio::select! {
                biased;
                () = left(&mut leaving) => {
                    running.link.late = late;
                    break Ok(Ended::Parked);
                }
                found = find(remote, id, *window, host.session, &running.hold, &turn) => found,
            };
            match found {
                Some(mut found) => {
                    found.link.late.splice(0..0, late);
                    host.groups = found.groups;
                    if let Ok(tools) = serde_json::from_value(found.tools) {
                        *turn.tools.lock().unwrap() = tools;
                    }
                    running.link = found.link;
                }
                None => {
                    running.link.late = late;
                    break Ok(Ended::Lost);
                }
            }
        };
        running.groups = host.groups;
        self.native_session = match &ended {
            Ok(Ended::Reported(report)) => report["outcome"]["native_session_id"]
                .as_str()
                .map(str::to_owned),
            _ => None,
        };
        ended
    }

    /// Take in and store what happened without a turn, and answer the last turn's report, which
    /// must be stored by now. `false` when the Worker is gone.
    pub(crate) async fn settle(&mut self, store: &StorePool) -> Result<bool, SeiError> {
        let alive = self.alive();
        let link = &self.running.as_ref().expect("not stopped").link;
        let events = self.late_events(&link.late);
        if !events.is_empty() {
            store.append_late(&self.session, events).await?;
        }
        let link = &mut self.running.as_mut().expect("not stopped").link;
        link.late.clear();
        if let Some(id) = link.report.take() {
            let _ = link.reply(id, Ok(json!({}))).await;
        }
        Ok(alive)
    }

    /// Whether the Worker is still there. What it said stays queued for [`Self::settle`].
    pub(crate) fn alive(&mut self) -> bool {
        self.running.as_mut().is_some_and(|r| r.link.drain())
    }

    /// Stop the Worker and everything it started, and wait until it is gone. Returns the
    /// events it left to store, and whether every process was seen gone.
    pub(crate) async fn shutdown(mut self) -> (Vec<NewEvent>, bool) {
        match self.running.take() {
            Some(running) => {
                let (late, clean) = running.stop().await;
                (self.late_events(&late), clean)
            }
            None => (Vec::new(), true),
        }
    }

    /// Facts about work that ended without a turn, as events.
    fn late_events(&self, facts: &[Value]) -> Vec<NewEvent> {
        facts
            .iter()
            // One malformed fact does not hold back the rest.
            .filter_map(|fact| new_event(&self.session, fact, &HashSet::new()).ok())
            .collect()
    }
}

/// Largest object a Worker may upload, the capture policy's hard limit.
const MAX_BLOB: usize = 64 * 1024 * 1024;

/// The daemon's half of one delegated turn: it commits what the Worker reports, before
/// acknowledging it, and publishes live text and committed facts to every subscriber.
pub(crate) struct TurnHost<'a> {
    pub store: &'a StorePool,
    pub session: &'a DelegatedSession,
    pub turn: Arc<crate::live::Turn>,
    /// Told when what is known about an input changes.
    queues: &'a watch::Sender<()>,
    blobs: HashMap<String, String>,
    uploaded: HashSet<String>,
    groups: Groups,
    checkpoints: Option<&'a crate::checkpoint::Checkpoints>,
    /// Set when the turn is on another machine: then its files are, too.
    pub there: Option<&'a crate::daemon::Elsewhere>,
    /// The code the turn left, captured before its check ran.
    pub candidate: Option<sei_types::id::CheckpointId>,
    /// Set when the turn is to go on under the next daemon.
    leaving: watch::Receiver<bool>,
    /// Set while the disk is nearly full: then what works on this machine stands still.
    pub brake: Option<watch::Receiver<bool>>,
    /// The user's IANA zone, which decides where a day ends.
    zone: &'a str,
    /// What turns that no plan pays for may cost in a day.
    pub daily: Option<sei_types::policy::SpendingLimit>,
    /// Set for a Bot's turn, which may suggest Tasks. What it writes is stored without secrets.
    pub bot: Option<Arc<sei_worker::stream::Redactor>>,
    /// Takes the secrets known here out of what one Session tells another.
    pub clean: Option<Arc<sei_worker::stream::Redactor>>,
    /// Set for a question that leaves no trace. It is about this one, which is charged for it.
    pub aside: Option<sei_types::id::AgentId>,
    /// Asks the tools that the user connected to the project. Whoever has none waits for nothing.
    pub desk: Option<crate::daemon::Desk>,
    /// Set for work that only reads: the repository, and the commit of it that counts.
    pub code: Option<(std::path::PathBuf, String)>,
    /// Makes a copy of one more repository, where the harness can take that.
    pub reach: Option<(&'a crate::workspace::Workspaces, sei_types::id::HostId)>,
    /// What finds the results that others share.
    pub derived: Option<&'a crate::derived::Derived>,
    /// The folder of the Space, for what `@sei` is told of this machine.
    pub home: Option<&'a std::path::Path>,
    /// Has the daemon look at once at what is due.
    pub alarm: Option<&'a tokio::sync::Notify>,
    /// Takes the panels of an agent that runs somewhere else.
    pub panels: Option<crate::daemon::Taker>,
    /// What the turn began to be paid with, if this daemon chose that.
    pub account: Option<sei_types::store::Account>,
    /// Where Sei itself sends what the model is told, if that goes through it.
    pub to: Option<sei_types::store::Destination>,
    /// Who pays for an aside, once its native session was open.
    pub opened: Option<sei_types::store::Opened>,
    /// What its harness was seen to do. Outside of a sandbox that holds for one login.
    pub tried: Option<Tried>,
    /// It turned out to be another login, so nothing was sent.
    pub another: std::sync::atomic::AtomicBool,
}

/// Which harness was tried out, and what stands for all that it was then.
pub(crate) struct Tried {
    pub harness: String,
    pub print: String,
}

impl<'a> TurnHost<'a> {
    pub(crate) fn new(
        store: &'a StorePool,
        session: &'a DelegatedSession,
        turn: Arc<crate::live::Turn>,
        queues: &'a watch::Sender<()>,
        checkpoints: Option<&'a crate::checkpoint::Checkpoints>,
        leaving: watch::Receiver<bool>,
        zone: &'a str,
    ) -> Self {
        Self {
            store,
            session,
            turn,
            queues,
            blobs: HashMap::new(),
            uploaded: HashSet::new(),
            groups: Groups::default(),
            checkpoints,
            there: None,
            candidate: None,
            leaving,
            brake: None,
            zone,
            daily: None,
            bot: None,
            code: None,
            reach: None,
            clean: None,
            aside: None,
            desk: None,
            home: None,
            alarm: None,
            derived: None,
            panels: None,
            account: None,
            to: None,
            opened: None,
            tried: None,
            another: Default::default(),
        }
    }

    /// Who is signed in is known only once it runs. Nothing was sent yet.
    async fn untried(
        &self,
        opened: &sei_types::store::Opened,
    ) -> Result<Option<sei_types::store::Refused>, SeiError> {
        use sei_store::PluginStore;
        let (Some(tried), Some(who)) = (&self.tried, &opened.who) else {
            return Ok(None);
        };
        let holds = self
            .store
            .harness_check_holds(&tried.harness, &tried.print, who);
        let another = !holds.await?;
        self.another
            .store(another, std::sync::atomic::Ordering::Relaxed);
        Ok(another.then(|| sei_types::store::Refused {
            why: sei_types::store::Limit::Untried,
            reason: format!(
                "somebody else is signed in to {0} now than when it was tried out, so nothing was \
                 sent. Do it again, and Sei tries {0} out first",
                tried.harness
            ),
        }))
    }

    /// The same for an aside: whatever it reports is dropped here.
    async fn overheard(
        &mut self,
        about: sei_types::id::AgentId,
        params: Value,
    ) -> Result<Value, SeiError> {
        let opened: sei_types::store::Opened = serde_json::from_value(params)
            .map_err(|_| invalid("an open native session needs to say if it was resumed"))?;
        let refused = match self.untried(&opened).await? {
            None => (self.store.may_ask(about, opened.subscription, self.daily)).await?,
            refused => refused,
        };
        self.opened = Some(opened);
        Ok(json!(sei_types::store::Handover {
            refused,
            ..Default::default()
        }))
    }

    pub(crate) async fn handle(&mut self, method: &str, params: Value) -> Result<Value, SeiError> {
        if let Some(about) = self.aside {
            match method {
                "worker.process" => {}
                "worker.opened" => return self.overheard(about, params).await,
                "worker.diary" | "worker.tool" => return Err(invalid("no such tool")),
                _ => return Ok(Value::Null),
            }
        }
        match method {
            "worker.process" | "worker.check" => {
                let pid = params["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                if method == "worker.check" {
                    self.groups.check = pid;
                } else {
                    self.groups.harness = pid;
                }
                Ok(json!({}))
            }
            "worker.running" => {
                *self.turn.tools.lock().unwrap() = serde_json::from_value(params["tools"].clone())
                    .map_err(|_| invalid("running tools need a name and a start"))?;
                Ok(json!({}))
            }
            "worker.delta" => {
                let (Some(block), Some(revision), Some(offset), Some(text)) = (
                    params["block"].as_str(),
                    params["revision"].as_u64(),
                    params["offset"]
                        .as_u64()
                        .and_then(|o| usize::try_from(o).ok()),
                    params["text"].as_str(),
                ) else {
                    return Err(invalid("a delta needs block, revision, offset and text"));
                };
                self.turn.delta(block, revision, offset, text);
                Ok(json!({}))
            }
            "worker.candidate" => {
                let (checkpoints, workspace) = self
                    .checkpoints
                    .zip(self.session.workspace_id)
                    .ok_or_else(|| invalid("this turn has no check"))?;
                if let Some(there) = self.there {
                    there.bring_back(self.store, self.session).await?;
                }
                let captured = checkpoints
                    .capture(
                        workspace,
                        self.session.session_id.agent(),
                        sei_types::schema::CheckpointKind::TurnEnd,
                        params["turn_id"].as_str().map(str::to_owned),
                    )
                    .await?;
                self.candidate = Some(captured.id);
                Ok(json!({ "candidate_revision": captured.id }))
            }
            "worker.blob" => self.blob(&params).await,
            "worker.events" => self.events(&params).await,
            "worker.steer" => {
                let steer = self.store.take_steer(self.session).await?;
                if steer.is_some() {
                    self.told();
                }
                Ok(json!(steer))
            }
            "worker.steered" => {
                let item = params["queue_item_id"]
                    .as_str()
                    .and_then(|id| id.parse().ok());
                let state = serde_json::from_value(params["state"].clone()).ok();
                let (Some(item), Some(state)) = (item, state) else {
                    return Err(invalid("guidance needs its ID and what became of it"));
                };
                let reason = params["reason"].as_str().unwrap_or_default().to_owned();
                let end = self
                    .store
                    .note_steer(self.session, item, state, reason)
                    .await?;
                self.told();
                Ok(json!({ "expected_end_seq": end }))
            }
            "worker.tool" => {
                let desk = self.desk.as_mut().ok_or_else(|| invalid("no such tool"))?;
                desk.ask(params);
                Ok(Value::Null)
            }
            // Who asks is this turn, whatever the arguments say.
            "worker.diary" => {
                let mut answer = self.look_up(&params).await?;
                if params["tool"] != sei_worker::harness::TEAM {
                    crate::talk::hint(self.store, self.session.physical_session_id, &mut answer)
                        .await;
                }
                Ok(answer)
            }
            "worker.opened" => {
                let opened: sei_types::store::Opened =
                    serde_json::from_value(params).map_err(|_| {
                        invalid("an open native session needs to say if it was resumed")
                    })?;
                // Only now is it known who pays, and where it goes. Nothing was sent yet.
                let to = (self.to.clone()).unwrap_or_else(|| sei_types::store::Destination {
                    endpoint: opened.endpoint.clone(),
                    account: opened.account_ref.clone(),
                    ..Default::default()
                });
                let turn = self.session.physical_session_id;
                let mut refused = self.untried(&opened).await?;
                if refused.is_none() {
                    refused = self.store.may_go(turn, &to).await?;
                }
                if refused.is_none() {
                    let may = self
                        .store
                        .may_send(self.session, opened.subscription, self.daily);
                    refused = may.await?;
                }
                if refused.is_some() {
                    let given = sei_types::store::Handover {
                        refused,
                        ..Default::default()
                    };
                    return Ok(json!(given));
                }
                let given = self.store.hand_over(self.session, &opened).await?;
                self.told();
                Ok(json!(given))
            }
            "worker.handed_over" => {
                let state = serde_json::from_value(params["state"].clone()).ok();
                let (Some(state), Some(native_session)) =
                    (state, params["native_session_id"].as_str())
                else {
                    return Err(invalid(
                        "a handover needs its native session and what became of it",
                    ));
                };
                let next = self
                    .store
                    .note_handover(self.session, state, native_session)
                    .await?;
                self.told();
                Ok(json!(next))
            }
            _ => Err(invalid("unknown Worker method")),
        }
    }

    /// Answer one of Sei's own tools. Who asks is this turn, whatever the arguments say.
    async fn look_up(&mut self, params: &Value) -> Result<Value, SeiError> {
        use sei_types::store::SliceReader;
        let turn = self.session.physical_session_id;
        let asked = &params["params"];
        match params["tool"].as_str() {
            Some(sei_worker::harness::TEAM) => {
                let clean = self.bot.as_ref().or(self.clean.as_ref());
                let clean = clean.ok_or_else(|| invalid("no such tool"))?;
                let answer = crate::talk::answer(self.store, turn, clean, asked).await?;
                if let Some(alarm) = self.alarm {
                    alarm.notify_one();
                }
                Ok(answer)
            }
            Some(tool @ ("sei_diary_read" | "sei_diary_event_payload")) => {
                let (reader, source) = match &self.bot {
                    Some(_) if !asked["task"].is_null() => {
                        crate::bots::about(self.store, turn, &asked["task"]).await?
                    }
                    _ => (SliceReader::Turn(turn), self.session.session_id.agent()),
                };
                let own = Some(source);
                let answer = match tool {
                    "sei_diary_read" => {
                        crate::diary::read(self.store, reader, own, self.zone, asked).await
                    }
                    _ => crate::diary::event_payload(self.store, reader, own, asked).await,
                };
                answer.map_err(|e| match reader {
                    SliceReader::Task { .. } if e.code == ErrorCode::ScopeForbidden => {
                        crate::bots::not_yours()
                    }
                    _ => e,
                })
            }
            Some(sei_worker::harness::PANEL) => {
                let (Some(panels), Some(redactor)) = (&self.panels, &self.bot) else {
                    return Err(invalid("no such tool"));
                };
                panels.take(redactor, asked).await
            }
            Some(sei_worker::harness::ASKS) => {
                let (Some(panels), Some(redactor)) = (&self.panels, &self.bot) else {
                    return Err(invalid("no such tool"));
                };
                panels.ask(redactor, asked).await
            }
            Some("sei_find_results") => {
                let derived = self.derived.ok_or_else(|| invalid("no such tool"))?;
                let project = match &self.bot {
                    Some(_) => {
                        let who = (self.session.session_id.agent(), turn);
                        Some(crate::bots::project_of(self.store, who, asked).await?)
                    }
                    None => None,
                };
                crate::results::find(self.store, derived, turn, project, asked).await
            }
            Some(sei_worker::harness::LIBRARY) => {
                let project = match &self.bot {
                    Some(_) => {
                        let who = (self.session.session_id.agent(), turn);
                        Some(crate::bots::project_of(self.store, who, asked).await?)
                    }
                    None => None,
                };
                let bot = self.bot.is_some();
                crate::library::answer(self.store, turn, bot, project, asked).await
            }
            Some(sei_worker::harness::CODE) => {
                let (Some((root, commit)), Some(clean)) = (&self.code, &self.clean) else {
                    return Err(invalid("no such tool"));
                };
                crate::ways::code(root, commit, clean, asked).await
            }
            Some("sei_maintain") => {
                let (Some(home), Some(clean)) = (self.home, &self.bot) else {
                    return Err(invalid("no such tool"));
                };
                crate::upkeep::answer(self.store, self.session, (home, clean), asked).await
            }
            tool => match &self.bot {
                Some(redactor) => {
                    crate::bots::answer(self.store, self.session, redactor, tool, asked).await
                }
                None if tool == Some("sei_session_message") => {
                    let who = (self.session.session_id.agent(), turn);
                    crate::links::message(self.store, who, &self.clean, asked).await
                }
                None if tool == Some("sei_share_finding") => {
                    let clean = self.clean.as_ref().ok_or_else(|| invalid("no such tool"))?;
                    crate::results::share(self.store, turn, clean, asked).await
                }
                None if tool == Some("sei_project_notes") => {
                    use sei_store::BriefStore;
                    let brief = self.store.look_at_brief(turn).await?;
                    let topic = asked["topic"].as_str().map(str::trim);
                    let notes = (brief.notes.iter())
                        .filter(|note| note.topic.is_none() || note.topic.as_deref() == topic);
                    let notes: Vec<_> = notes.map(crate::bots::note).collect();
                    Ok(json!({ "from_the_user": brief.instructions, "notes": notes }))
                }
                None if tool == Some("sei_delegate") => {
                    let clean = self.clean.as_ref().ok_or_else(|| invalid("no such tool"))?;
                    crate::ways::delegate(self.store, turn, clean, asked).await
                }
                None if tool == Some(sei_types::store::ADD_REPOSITORY) => {
                    let ready = self.reach.zip(self.clean.as_ref());
                    let ((at, on), clean) = ready.ok_or_else(|| {
                        invalid("only codex and claude on this machine can get a folder more")
                    })?;
                    crate::reach::add(self.store, at, on, turn, clean, asked).await
                }
                None if tool == Some("sei_reply") => {
                    use sei_store::ChannelStore;
                    let clean = self.clean.as_ref().ok_or_else(|| invalid("no such tool"))?;
                    let text = clean.all(asked["text"].as_str().unwrap_or_default()).text;
                    self.store.draft_reply(turn, &text).await?;
                    self.told();
                    Ok(
                        json!({ "suggested": true, "note": "It goes out once the user has \
                        approved it. Do not wait for that, and do not say it was sent." }),
                    )
                }
                None => Err(invalid("no such tool")),
            },
        }
    }

    /// The host itself wrote about an input: followers read it from history.
    fn told(&self) {
        self.turn.committed([]);
        self.queues.send_replace(());
    }

    async fn blob(&mut self, params: &Value) -> Result<Value, SeiError> {
        let sha = params["sha256"]
            .as_str()
            .ok_or_else(|| invalid("sha256 is required"))?;
        let text = params["text"]
            .as_str()
            .ok_or_else(|| invalid("text is required"))?;
        let buffer = self.blobs.entry(sha.to_owned()).or_default();
        if buffer.len() + text.len() > MAX_BLOB {
            self.blobs.remove(sha);
            return Err(invalid("the object exceeds the capture limit"));
        }
        buffer.push_str(text);
        if params["done"] == true {
            let bytes = self.blobs.remove(sha).unwrap_or_default();
            // The digest the event will cite must be the digest of what was stored.
            let digest = self.store.put(bytes.as_bytes()).await?;
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            if hex != sha {
                return Err(invalid("the uploaded object does not match its digest"));
            }
            self.uploaded.insert(hex);
        }
        Ok(json!({}))
    }

    /// Commit one batch, then acknowledge it. A Worker reports only what it observed: messages,
    /// tool calls and results, and its own lost observations. Settling the turn is the host's.
    async fn events(&mut self, params: &Value) -> Result<Value, SeiError> {
        let head = &params["head"];
        let field = |name: &str| {
            head[name]
                .as_i64()
                .ok_or_else(|| invalid("head is incomplete"))
        };
        let expected = ExpectedHead {
            agent_id: self.session.session_id.agent(),
            head_segment_id: field("segment_id")?,
            path_version: field("path_version")?,
            stream_seq: field("expected_end_seq")?,
        };
        let facts = params["facts"]
            .as_array()
            .ok_or_else(|| invalid("facts are required"))?;
        let mut events = Vec::with_capacity(facts.len());
        for fact in facts {
            events.push(new_event(self.session, fact, &self.uploaded)?);
        }
        let (receipt, end) = self
            .store
            .append_turn(self.session.physical_session_id, expected, events)
            .await?;
        // Only what is committed ends live text.
        let ended = (facts.iter()).filter_map(|fact| fact["raw_event_id"].as_str());
        (self.turn).committed(ended.filter_map(sei_link::live::block_of));
        // Further than what came, when the host noted something too.
        Ok(json!({ "appended": receipt.appended, "expected_end_seq": end }))
    }
}

/// A Worker's fact as an event of `session`'s vendor session. The kinds that are the host's to
/// state are refused.
fn new_event(
    session: &DelegatedSession,
    fact: &Value,
    uploaded: &HashSet<String>,
) -> Result<NewEvent, SeiError> {
    let text = |name: &str| fact[name].as_str().map(str::to_owned);
    let id: EventId = text("id")
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| invalid("a fact needs an event ID"))?;
    let occurred_at = text("occurred_at")
        .filter(|t| t.parse::<jiff::Timestamp>().is_ok())
        .ok_or_else(|| invalid("a fact needs a timestamp"))?;
    let content: EventContent = serde_json::from_value(fact["content"].clone())
        .map_err(|e| invalid(format!("invalid fact: {e}")))?;
    let actor_kind = match &content {
        EventContent::Assistant { .. } | EventContent::ToolCall(_) => ActorKind::Agent,
        EventContent::ToolResult { result, .. } => {
            if let Some(sha) = &result.content.blob_sha256
                && !uploaded.contains(sha)
            {
                return Err(invalid("a result cites an object that was not uploaded"));
            }
            ActorKind::Tool
        }
        EventContent::ExecutionObserved(o)
            if matches!(o.observation().capture.source, Source::Harness)
                // How the turn itself ended is the host's to say.
                && (!matches!(o.observation().subject, Subject::Turn)
                    || o.observation().phase == Phase::Progress)
                && matches!(
                    o.observation().phase,
                    Phase::ObservationLost | Phase::Progress | Phase::Settled
                ) =>
        {
            ActorKind::Tool
        }
        EventContent::Compaction(_) => ActorKind::System,
        _ => {
            return Err(SeiError {
                code: ErrorCode::ScopeForbidden,
                message: "a Worker cannot report this kind of fact".into(),
                retryable: false,
                details: None,
            });
        }
    };
    Ok(NewEvent {
        id,
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: text("turn_id"),
        causation_event_id: None,
        trace_id: None,
        physical_session_id: Some(session.physical_session_id),
        raw_event_id: text("raw_event_id"),
        actor_kind,
        is_state_block: false,
        content,
        occurred_at,
    })
}

/// How the host settles a turn from the Worker's report, or from its absence.
pub(crate) fn settlement(report: Option<&Value>, session: &DelegatedSession) -> TurnSettlement {
    let outcome = report.map(|r| &r["outcome"]);
    // A harness that names a blank native session has named none.
    let opened = outcome
        .and_then(|o| o["native_session_id"].as_str())
        .filter(|id| !id.trim().is_empty());
    if let Some(why) = outcome.and_then(|o| o["not_sent"].as_str()) {
        return TurnSettlement {
            outcome: Outcome::NotRun,
            reason: outcome
                .and_then(|o| o["end"]["reason"].as_str())
                .unwrap_or("the prompt was not sent")
                .to_owned(),
            // Kept unless the vendor said the native session is gone, so a later try can continue it.
            // One that was opened in its place got nothing worth continuing.
            native_session_id: session
                .resume_native_session_id
                .clone()
                .filter(|native_session| {
                    matches!(
                        why,
                        "over_budget" | "circuit_open" | "elsewhere" | "not_started"
                    ) || why == "unavailable"
                        && opened.is_none_or(|opened| opened == native_session)
                }),
            turn_id: None,
            model: None,
            verification: None,
            usage: None,
            cause: None,
        };
    }
    let end = outcome.map(|o| &o["end"]);
    let (outcome_kind, reason) = match end.and_then(|e| e["status"].as_str()) {
        Some("completed") => (
            Outcome::Succeeded,
            "the vendor reported the turn completed".to_owned(),
        ),
        Some("cancelled") => (Outcome::Cancelled, "the turn was cancelled".to_owned()),
        Some("interrupted") => (
            Outcome::Interrupted,
            "the vendor interrupted the turn".to_owned(),
        ),
        Some("blocked") => (
            Outcome::Failed,
            "a request needed an approval nobody could give".to_owned(),
        ),
        // It may have worked on the prompt, so this must not read as a failure to try again.
        Some("unknown") => (
            Outcome::Unknown,
            end.and_then(|e| e["reason"].as_str())
                .unwrap_or("nobody saw how the turn ended")
                .to_owned(),
        ),
        Some(_) => (
            Outcome::Failed,
            end.and_then(|e| e["reason"].as_str())
                .unwrap_or("the turn failed")
                .to_owned(),
        ),
        None => (
            Outcome::Unknown,
            "the Worker exited during the turn; nothing was run again".to_owned(),
        ),
    };
    TurnSettlement {
        outcome: outcome_kind,
        reason,
        native_session_id: opened.map(str::to_owned),
        turn_id: outcome
            .and_then(|o| o["turn_id"].as_str())
            .map(str::to_owned),
        model: outcome.and_then(|o| o["model"].as_str()).map(str::to_owned),
        verification: None,
        // A harness that names something else is not refused for it; it stays unknown.
        usage: outcome.and_then(|o| serde_json::from_value(o["usage"].clone()).ok()),
        cause: outcome.and_then(|o| serde_json::from_value(o["cause"].clone()).ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_types::envelope::Envelope;
    #[cfg(unix)]
    use std::str::FromStr;

    #[cfg(windows)]
    #[tokio::test]
    async fn cancelling_while_waiting_for_disk_space_never_answers_a_claim_with_work() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, session) = delegated(&dir.path().join("space")).await;
        let (daemon, mut worker) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(daemon);
        let hold = Arc::default();
        let mut link = Link::over(reader, writer, &hold, Vec::new());
        link.claim = Some("ready".into());
        let process = Process::Here {
            pid: 0,
            child: None,
            tree: None,
        };
        let mut loaded = Runtime::fresh(
            &session,
            None,
            String::new(),
            Vec::new(),
            process,
            link,
            hold,
            dir.path().join("tmp"),
            Post::at(dir.path(), "test"),
        );
        let queues = watch::channel(()).0;
        let turn = crate::live::Turn::new(
            session.session_id.agent(),
            session.physical_session_id,
            true,
        );
        let mut host = TurnHost::new(
            &pool,
            &session,
            turn.clone(),
            &queues,
            None,
            watch::channel(false).1,
            "UTC",
        );
        let (_low, brake) = watch::channel(true);
        host.brake = Some(brake);
        let mut given = false;
        {
            let run = loaded
                .runtime
                .turn(Some(json!({"prompt":"never"})), &mut host, &mut given);
            tokio::pin!(run);
            tokio::select! {
                biased;
                _ = &mut run => panic!("did not wait for disk space"),
                () = tokio::task::yield_now() => turn.stop(),
            }
            tokio::select! {
                biased;
                frame = frame::read(&mut worker) => panic!("sent {frame:?}"),
                end = &mut run => assert!(matches!(end, Ok(Ended::Reported(r)) if r["outcome"]["end"]["status"] == "cancelled")),
                () = tokio::time::sleep(Duration::from_secs(5)) => panic!("did not stop"),
            }
        }
        assert!(!given);
        loaded.runtime.leave();
    }

    #[tokio::test]
    async fn worker_role_connection_is_confined_to_worker_only_methods() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, session) = delegated(&dir.path().join("space")).await;
        let (daemon, worker) = tokio::io::duplex(64 * 1024);
        let (daemon_r, daemon_w) = tokio::io::split(daemon);
        let served = tokio::spawn(async move {
            let mut link = Link::over(daemon_r, daemon_w, &Arc::default(), Vec::new());
            let queues = watch::channel(()).0;
            let turn = crate::live::Turn::new(
                session.session_id.agent(),
                session.physical_session_id,
                true,
            );
            let leaving = watch::channel(false).1;
            let mut host = TurnHost::new(&pool, &session, turn, &queues, None, leaving, "UTC");
            let activity = Some(json!({ "prompt": "p" }));
            let ended = link.serve(activity, &mut host, &mut false).await;
            // The answer comes only once the turn's end is stored.
            link.reply(link.report.clone().unwrap(), Ok(json!({ "stored": true })))
                .await
                .unwrap();
            ended
        });
        let (mut r, mut w) = tokio::io::split(worker);
        let mut ask = async |method: &str| {
            let request = Envelope::Request {
                id: method.into(),
                method: method.into(),
                idempotency_key: None,
                traceparent: None,
                params: json!({}),
            };
            frame::write(&mut w, &request).await.unwrap();
            match frame::read(&mut r).await.unwrap() {
                Some(Envelope::Response { reply, .. }) => reply,
                other => panic!("{other:?}"),
            }
        };
        for method in [
            "session.hello",
            "daemon.stop",
            "daemon.status",
            "project.register",
            "project.remove",
            "project.approve_config",
            "workspace.create",
            "workspace.archive",
            "workspace.approve_hooks",
            "session.exec",
            "access.grant",
            "device.list",
            "diary.read",
            "gate.answer",
        ] {
            match ask(method).await {
                Reply::Failure { error, .. } => {
                    assert_eq!(error.code, ErrorCode::ScopeForbidden, "{method}")
                }
                Reply::Success { .. } => panic!("{method} was allowed on a Worker connection"),
            }
        }
        assert!(
            matches!(ask("worker.claim").await, Reply::Success { result, .. } if result["prompt"] == "p")
        );
        assert!(
            matches!(ask("worker.report").await, Reply::Success { result, .. } if result["stored"] == true)
        );
        assert!(matches!(served.await.unwrap(), Ok(Ended::Reported(r)) if r == json!({})));
    }

    /// A Space with one delegated Session, as `sei exec` leaves it before the Worker starts.
    #[tokio::test]
    async fn a_turn_stopped_before_its_worker_had_it_is_given_and_then_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, session) = delegated(&dir.path().join("space")).await;
        let (daemon, mut worker) = tokio::io::duplex(64 * 1024);
        let (daemon_r, daemon_w) = tokio::io::split(daemon);
        let turn = crate::live::Turn::new(
            session.session_id.agent(),
            session.physical_session_id,
            false,
        );
        // Nobody listens yet.
        turn.stop();
        let served = tokio::spawn(async move {
            let mut link = Link::over(daemon_r, daemon_w, &Arc::default(), Vec::new());
            let queues = watch::channel(()).0;
            let leaving = watch::channel(false).1;
            let mut host = TurnHost::new(&pool, &session, turn, &queues, None, leaving, "UTC");
            let mut given = false;
            let ended = link.serve(Some(json!({})), &mut host, &mut given).await;
            (matches!(ended, Ok(Ended::Reported(_))), given)
        });
        let mut ask = async |method: &str| {
            let request = json!({ "t": "req", "id": method, "method": method, "params": {} });
            let request = serde_json::from_value(request).unwrap();
            frame::write(&mut worker, &request).await.unwrap();
            let wait = Duration::from_secs(10);
            let said = tokio::time::timeout(wait, frame::read(&mut worker)).await;
            said.expect("it was told nothing").unwrap().unwrap()
        };
        let first = ask("worker.claim").await;
        assert!(matches!(first, Envelope::Response { .. }), "{first:?}");
        let then = ask("worker.report").await;
        assert!(
            matches!(&then, Envelope::Event { topic, .. } if topic == CANCEL),
            "{then:?}"
        );
        assert_eq!(served.await.unwrap(), (true, true));
    }

    async fn delegated(space: &std::path::Path) -> (StorePool, DelegatedSession) {
        use sei_store::{ProjectStore, WorkspaceStore};
        use sei_types::{
            schema::{CheckoutKind, ProjectKind},
            store::{ProjectRegistration, SessionDelegation, StoreCaller, WorkspaceCreate},
        };
        let pool = StorePool::open(space).unwrap();
        pool.init_space().await.unwrap();
        let root = std::path::absolute("/work/demo").unwrap();
        let root = root.to_str().unwrap().to_owned();
        let registration = ProjectRegistration {
            idempotency_key: "p".into(),
            canonical_key: "git:h/a/demo".into(),
            kind: ProjectKind::Git,
            title: "Demo".into(),
            root_path: root.clone(),
        };
        let project = pool
            .register_project(&StoreCaller::Host, &registration)
            .await
            .unwrap();
        let create = WorkspaceCreate {
            idempotency_key: "w".into(),
            project_id: project.project_id,
            title: "w".into(),
            kind: CheckoutKind::LocalCheckout,
            root_path: root.clone(),
            branch: None,
            base_ref: None,
            managed: false,
            repos: None,
        };
        let workspace = pool
            .create_workspace(&StoreCaller::Host, &create)
            .await
            .unwrap();
        let delegation = SessionDelegation {
            attach: Vec::new(),
            idempotency_key: "s".into(),
            workspace_id: workspace.workspace_id,
            title: "t".into(),
            provider: "codex".into(),
            model: None,
            effort: None,
            prompt: "fix the build".into(),
            verify: None,
        };
        let session = pool
            .delegate_session(&StoreCaller::Host, &delegation)
            .await
            .unwrap();
        (pool, session)
    }

    #[tokio::test]
    async fn a_thread_is_given_up_only_when_the_vendor_says_it_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let (_pool, mut session) = delegated(&dir.path().join("space")).await;
        session.resume_native_session_id = Some("t1".into());
        let kept = |outcome: Value| {
            settlement(Some(&json!({ "outcome": outcome })), &session).native_session_id
        };
        for why in [
            "not_started",
            "unavailable",
            "over_budget",
            "circuit_open",
            "elsewhere",
        ] {
            for blank in [json!(null), json!(""), json!(" ")] {
                let outcome = json!({ "not_sent": why, "native_session_id": blank });
                assert_eq!(kept(outcome).as_deref(), Some("t1"), "{why} {blank}");
            }
        }
        for why in ["native_session_gone", "history_changed", "handover_lost"] {
            assert_eq!(kept(json!({ "not_sent": why })), None, "{why}");
        }
        let done = json!({ "end": { "status": "completed" }, "native_session_id": " " });
        assert_eq!(
            kept(done),
            None,
            "a blank name must not replace the known one"
        );
    }

    #[tokio::test]
    async fn a_worker_cannot_settle_the_turn_or_cite_objects_it_did_not_upload() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, session) = delegated(&dir.path().join("space")).await;
        let turn = crate::live::Turn::new(
            session.session_id.agent(),
            session.physical_session_id,
            true,
        );
        let (mut frames, _) = turn.subscribe();
        let queues = watch::channel(()).0;
        let leaving = watch::channel(false).1;
        let mut host = TurnHost::new(&pool, &session, turn, &queues, None, leaving, "UTC");
        // The turn's prompt is already on the stream.
        let start = pool.stream_head(session.session_id.agent()).await.unwrap();
        let head = json!({ "segment_id": start.head_segment_id,
                           "path_version": start.path_version, "expected_end_seq": start.stream_seq });
        let now = jiff::Timestamp::now().to_string();
        let fact =
            |id: &str, content: Value| json!({ "id": id, "occurred_at": now, "content": content });
        let batch = |facts: Vec<Value>| json!({ "head": head, "facts": facts });

        // Settling the turn is the host's: a Worker's claim that it succeeded is refused.
        let forged = fact(
            "evt_01KD0000000000000000000001",
            json!({ "kind": "execution.observed", "payload_json": {
            "scope": "turn", "phase": "settled", "outcome": "succeeded", "reason": "trust me",
            "capture": { "source": "host", "completeness": "complete" } } }),
        );
        let err = host
            .handle("worker.events", batch(vec![forged]))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ScopeForbidden);

        // A result may cite only an object this turn uploaded, under its true digest.
        let cited = |sha: &str| {
            fact(
                "evt_01KD0000000000000000000002",
                json!({ "kind": "tool.result", "payload_json": {
            "tool_call_id": "c1", "is_error": false, "content_blocks": [{ "type": "text", "text": "preview" }],
            "blob_sha256": sha } }),
            )
        };
        let sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"; // sha256("hello")
        let err = host
            .handle("worker.events", batch(vec![cited(sha)]))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        let lie = json!({ "sha256": sha, "text": "not hello", "done": true });
        assert!(host.handle("worker.blob", lie).await.is_err());
        let err = host
            .handle("worker.events", batch(vec![cited(sha)]))
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::InvalidParams,
            "a refused upload is not citable"
        );
        for (text, done) in [("hel", false), ("lo", true)] {
            host.handle(
                "worker.blob",
                json!({ "sha256": sha, "text": text, "done": done }),
            )
            .await
            .unwrap();
        }
        assert!(
            frames.try_recv().is_err(),
            "nothing reaches the client before a commit"
        );
        host.handle("worker.events", batch(vec![cited(sha)]))
            .await
            .unwrap();
        // Subscribers are told only now, and read it from history.
        assert!(matches!(
            frames.try_recv(),
            Ok(crate::live::News::Committed)
        ));
        assert_eq!(
            pool.get(&{
                let mut d = [0u8; 32];
                for (i, b) in d.iter_mut().enumerate() {
                    *b = u8::from_str_radix(&sha[2 * i..2 * i + 2], 16).unwrap();
                }
                d
            })
            .await
            .unwrap()
            .as_deref(),
            Some(&b"hello"[..])
        );

        // The model reads as this turn, so not once the turn is over.
        let read = json!({ "tool": "sei_diary_read", "params": {} });
        let found = host.handle("worker.diary", read.clone()).await.unwrap();
        assert_eq!(found["entries"].as_array().unwrap().len(), 2);
        // A day is the user's. When one has begun here, it has not there, 25 hours behind.
        let here = "Pacific/Kiritimati";
        let today = jiff::Timestamp::now().in_tz(here).unwrap().date();
        let day = json!({ "tool": "sei_diary_read", "params": { "date_from": today.to_string() } });
        for (zone, count) in [(here, 2), ("Pacific/Pago_Pago", 0)] {
            host.zone = zone;
            let found = host.handle("worker.diary", day.clone()).await.unwrap();
            assert_eq!(found["entries"].as_array().unwrap().len(), count, "{zone}");
        }
        pool.reconcile_sessions(&[]).await.unwrap();
        assert!(host.handle("worker.diary", read).await.is_err());
    }

    // Windows does not say which process answers, so nobody is joined there.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_worker_on_record_with_its_turn_is_joined() {
        let dir = tempfile::tempdir().unwrap();
        let (_pool, session) = delegated(&dir.path().join("space")).await;
        let post = Post(dir.path().join("w"));
        let listener = sei_os::net::UnixListener::bind(post.socket()).unwrap();
        let turn = session.physical_session_id.to_string();
        // Who answers says it has `says`. Returns what it was told, if anything.
        let join = async |pid: u32, says: &str| {
            let record = json!({ "pid": pid, "session": session, "project": ProjectId::from_str("prj_01KD0000000000000000000001").unwrap(),
                "env": [], "harness": "codex", "native_session": null, "context": {} });
            std::fs::write(post.0.with_extension("json"), record.to_string()).unwrap();
            let answering = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let hello = Envelope::Event {
                    sub_id: String::new(),
                    topic: "worker.background".into(),
                    position: Position::Live { ephemeral: Flag },
                    data: json!({ "turn": says, "pending": [], "facts": [], "last": {} }),
                };
                let _ = frame::write(&mut stream, &hello).await;
                match frame::read(&mut stream).await {
                    Ok(Some(Envelope::Event { topic, .. })) => Some(topic),
                    _ => None,
                }
            };
            let joining = async {
                let joined = Runtime::join(
                    &post,
                    dir.path().join("tmp"),
                    &Arc::default(),
                    Duration::ZERO,
                )
                .await;
                joined.map(|(loaded, _)| loaded.runtime.leave()).is_ok()
            };
            tokio::join!(joining, answering)
        };
        let me = std::process::id();
        assert_eq!(join(me + 1, &turn).await, (false, None), "an impostor");
        assert_eq!(
            join(me, "psn_other").await,
            (false, Some(LEAVE.to_owned())),
            "the turn on record is settled as lost, so whatever it does must end"
        );
        assert_eq!(join(me, &turn).await, (true, None));
    }
}
