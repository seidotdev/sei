//! One terminal in a workspace, hosted in a process of its own, so that it outlives a change of
//! daemon. It decides nothing about who may use it: only the daemon reaches its socket.
//!
//! The host also keeps what the terminal shows. A viewer that falls behind, or comes back, gets
//! that instead of the output it missed, and the program in the terminal never waits for one.
use crate::{process::base_env, sandbox::Sandbox};
use portable_pty::{CommandBuilder, MasterPty, PtySize};
use sei_link::{
    frame,
    terminal::{self, Said},
    uds,
};
use sei_os::net::{UnixListener, UnixStream};
use sei_types::id::WorkspaceSurfaceId;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, mpsc, watch};

#[cfg(unix)]
#[path = "terminal/unix.rs"]
mod system;
#[cfg(windows)]
#[path = "terminal/windows.rs"]
mod system;
#[cfg(windows)]
pub use system::keep;

/// What may wait for one viewer.
const BEHIND: usize = 512 * 1024;

/// How the first process ended, once it has.
type Exit = tokio::sync::oneshot::Receiver<Option<u32>>;

pub struct Spec {
    pub surface: WorkspaceSurfaceId,
    pub socket: PathBuf,
    /// How long it goes on without a daemon.
    pub window: Duration,
    pub cols: u16,
    pub rows: u16,
    /// What runs in it, or else the user's login shell.
    pub program: Vec<String>,
}

/// What the terminal shows.
struct Screen {
    parser: vt100::Parser,
    size: (u16, u16),
}

fn some(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

fn parser((cols, rows): (u16, u16)) -> vt100::Parser {
    vt100::Parser::new(some(rows), some(cols), 0)
}

impl Screen {
    /// Output is anything at all. Should the parser fail on it, the terminal goes on and only
    /// what it showed is lost.
    fn guarded(&mut self, change: impl FnOnce(&mut vt100::Parser)) {
        let changed = std::panic::AssertUnwindSafe(|| change(&mut self.parser));
        if std::panic::catch_unwind(changed).is_err() {
            self.parser = parser(self.size);
        }
    }

    fn draw(&self) -> Vec<u8> {
        let screen = self.parser.screen();
        let which = match screen.alternate_screen() {
            true => "\x1b[?1049h",
            false => "\x1b[?1049l",
        };
        [which, &screen.state_formatted()].concat().into_bytes()
    }
}

/// Somebody who watches.
#[derive(Default)]
struct Viewer {
    waiting: Mutex<Waiting>,
    news: Notify,
}

#[derive(Default)]
struct Waiting {
    bytes: Vec<u8>,
    /// It missed something, or saw nothing yet.
    lost: bool,
}

struct Host {
    surface: WorkspaceSurfaceId,
    /// Locked before any viewer's `waiting`.
    shown: Mutex<(Screen, Vec<Arc<Viewer>>)>,
    /// There until the terminal is closed.
    pty: Mutex<Option<Box<dyn MasterPty + Send>>>,
    keys: mpsc::Sender<Vec<u8>>,
    /// Daemons connected now, and when the last one left.
    owners: watch::Sender<usize>,
    stop: watch::Sender<bool>,
    /// Whether the first process said that what it had started came to its end.
    done: AtomicBool,
    /// How what ran in it ended, once it has.
    ended: watch::Sender<Option<Option<u32>>>,
}

impl Host {
    fn output(&self, bytes: &[u8]) {
        let mut shown = self.shown.lock().unwrap();
        let (screen, viewers) = &mut *shown;
        screen.guarded(|parser| parser.process(bytes));
        for viewer in viewers {
            let mut waiting = viewer.waiting.lock().unwrap();
            if waiting.lost {
                // It is about to see all of it.
            } else if waiting.bytes.len() + bytes.len() > BEHIND {
                *waiting = Waiting {
                    lost: true,
                    ..Waiting::default()
                };
            } else {
                waiting.bytes.extend(bytes);
            }
            viewer.news.notify_one();
        }
    }

    fn resize(&self, cols: u16, rows: u16, by: Option<&Arc<Viewer>>) {
        let mut shown = self.shown.lock().unwrap();
        let (screen, viewers) = &mut *shown;
        if screen.size == (cols, rows) {
            return;
        }
        let pty = self.pty.lock().unwrap();
        if let Some(Err(e)) = pty.as_ref().map(|pty| pty.resize(size(cols, rows))) {
            eprintln!("sei: the terminal was not resized: {e}");
            return;
        }
        screen.size = (cols, rows);
        screen.guarded(|parser| parser.set_size(some(rows), some(cols)));
        for viewer in (viewers.iter()).filter(|v| !by.is_some_and(|by| Arc::ptr_eq(v, by))) {
            viewer.waiting.lock().unwrap().lost = true;
            viewer.news.notify_one();
        }
    }

    /// What `viewer` gets next, which is nothing once it saw everything.
    fn next(&self, viewer: &Viewer) -> Vec<Vec<u8>> {
        let shown = self.shown.lock().unwrap();
        let waiting = std::mem::take(&mut *viewer.waiting.lock().unwrap());
        let screen = &shown.0;
        let (cols, rows) = screen.size;
        match (waiting.lost, waiting.bytes.is_empty()) {
            (true, _) => vec![
                Said::Resize(cols, rows).frame(self.surface),
                Said::Redraw(&screen.draw()).frame(self.surface),
            ],
            (false, true) => Vec::new(),
            (false, false) => vec![Said::Data(&waiting.bytes).frame(self.surface)],
        }
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        cols,
        rows,
        ..PtySize::default()
    }
}

fn failed(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// Host the terminal until what runs in it ends, it is closed, or no daemon came for too long.
pub async fn host(spec: Spec) -> io::Result<()> {
    let _ = std::fs::remove_file(&spec.socket);
    let listener = UnixListener::bind(&spec.socket)?;
    let _socket = Socket(spec.socket.clone());
    let pair = portable_pty::native_pty_system()
        .openpty(size(spec.cols, spec.rows))
        .map_err(failed)?;
    let cwd = std::env::current_dir()?;
    let sandbox = Sandbox::of(&cwd)?;
    let mut command = match (&sandbox, spec.program.split_first()) {
        (Some(sandbox), program) => {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
            let (program, args) = program.unwrap_or((&shell, &[]));
            let line = sandbox.prefix(program.as_ref(), &cwd)?;
            let mut command = CommandBuilder::new(&line[0]);
            command.args(&line[1..]);
            command.args(args);
            command
        }
        (None, program) => system::command(&spec.socket, program)?,
    };
    command.cwd(cwd);
    // Only what the daemon gave this process, and no credential in a sandbox.
    command.env_clear();
    let given: Vec<_> = match sandbox {
        Some(_) => base_env(),
        None => std::env::vars_os().collect(),
    };
    for (name, value) in given {
        command.env(name, value);
    }
    command.env("SEI_CLI_RUN", "terminal");
    command.env("TERM", "xterm-256color");
    let mut child = pair.slave.spawn_command(command).map_err(failed)?;
    drop(pair.slave);
    let first = system::first(&*child).ok_or_else(|| failed("the terminal's program is gone"))?;
    let mut output = pair.master.try_clone_reader().map_err(failed)?;
    let mut input = pair.master.take_writer().map_err(failed)?;
    system::begin(&mut input)?;
    let (keys, mut typed) = mpsc::channel::<Vec<u8>>(64);
    let screen = Screen {
        parser: parser((spec.cols, spec.rows)),
        size: (spec.cols, spec.rows),
    };
    let host = Arc::new(Host {
        surface: spec.surface,
        shown: Mutex::new((screen, Vec::new())),
        pty: Mutex::new(Some(pair.master)),
        keys,
        owners: watch::Sender::new(0),
        stop: watch::Sender::new(false),
        done: AtomicBool::new(false),
        ended: watch::Sender::new(None),
    });
    // The terminal's own reads and writes block, each in a thread that ends with this process.
    let (read_all, all_read) = tokio::sync::oneshot::channel::<()>();
    let to = host.clone();
    std::thread::spawn(move || {
        let mut buffer = [0; 16 * 1024];
        // At the end macOS reads nothing and Linux fails.
        while let Ok(n @ 1..) = output.read(&mut buffer) {
            to.output(&buffer[..n]);
        }
        let _ = read_all.send(());
    });
    std::thread::spawn(move || {
        while let Some(keys) = typed.blocking_recv() {
            if input.write_all(&keys).is_err() {
                break;
            }
        }
        // Dropped, it would type an end of input.
        std::mem::forget(input);
    });
    let (exited, mut exit) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = exited.send(child.wait().ok().map(|status| status.exit_code()));
    });

    let mut connections = tokio::task::JoinSet::new();
    let mut owners = host.owners.subscribe();
    let mut stop = host.stop.subscribe();
    let mut code = None;
    loop {
        let alone = *owners.borrow_and_update() == 0;
        tokio::select! {
            // Whoever wants it closed wants an end of all in it, also when it just ends by itself.
            biased;
            _ = stop.changed() => break,
            exit = &mut exit => {
                code = Some(exit.ok().flatten());
                break;
            }
            accepted = uds::accept(&listener) => {
                if let Ok(Some(stream)) = accepted {
                    connections.spawn(serve(host.clone(), stream));
                }
            }
            Some(_) = connections.join_next() => {}
            _ = owners.changed() => {}
            () = tokio::time::sleep(spec.window), if alone => break,
        }
    }
    if code.is_none() || !system::is_over(&host) {
        system::end(&host, first, &mut exit).await;
        // It did not end by itself, so its code says nothing.
        code = Some(None);
    }
    system::over(&host);
    // What it said last is still on the way, unless something it left behind keeps the terminal.
    let _ = tokio::time::timeout(Duration::from_millis(500), all_read).await;
    host.ended.send_replace(code);
    let told = async { while connections.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(Duration::from_secs(1), told).await;
    Ok(())
}

/// Removes the socket it is the name of.
struct Socket(PathBuf);

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn ended(host: &Host) -> Value {
    let mut ended = host.ended.subscribe();
    let code = ended.wait_for(Option::is_some).await.map(|code| *code);
    json!({ "exit_code": code.ok().flatten().flatten() })
}

async fn say(write: &mut (impl tokio::io::AsyncWrite + Unpin), said: Value) -> io::Result<()> {
    frame::write_body(write, said.to_string().as_bytes()).await
}

async fn serve(host: Arc<Host>, mut stream: UnixStream) -> io::Result<()> {
    let Some(role) = frame::read_body(&mut stream).await? else {
        return Ok(());
    };
    let role: Value = serde_json::from_slice(&role)?;
    if role["keep"] == true {
        // Only Windows asks. Nobody is served before the first process is where it can be ended.
        say(&mut stream, json!({})).await?;
        if let Some(body) = frame::read_body(&mut stream).await?
            && serde_json::from_slice::<Value>(&body)?["done"] == true
        {
            host.done.store(true, Ordering::Release);
            say(&mut stream, json!({})).await?;
        }
        return Ok(());
    }
    if role["owner"] == true {
        return own(&host, stream).await;
    }
    let viewer = Arc::new(Viewer::default());
    viewer.waiting.lock().unwrap().lost = true;
    viewer.news.notify_one();
    host.shown.lock().unwrap().1.push(viewer.clone());
    let result = watch(&host, stream, &viewer).await;
    (host.shown.lock().unwrap().1).retain(|v| !Arc::ptr_eq(v, &viewer));
    result
}

/// The daemon's own connection. As long as there is one, the terminal goes on.
async fn own(host: &Host, stream: UnixStream) -> io::Result<()> {
    host.owners.send_modify(|n| *n += 1);
    let (mut read, mut write) = stream.into_split();
    let asked = async {
        while let Ok(Some(body)) = frame::read_body(&mut read).await {
            match terminal::parse(host.surface, &body) {
                Some(Said::Resize(cols, rows)) => host.resize(cols, rows, None),
                _ => {
                    host.stop.send_replace(true);
                }
            }
        }
    };
    tokio::select! {
        () = asked => {}
        how = ended(host) => { let _ = say(&mut write, how).await; }
    }
    host.owners.send_modify(|n| *n -= 1);
    Ok(())
}

async fn watch(host: &Host, stream: UnixStream, viewer: &Arc<Viewer>) -> io::Result<()> {
    let (mut read, mut write) = stream.into_split();
    let told = async {
        while let Some(body) = frame::read_body(&mut read).await? {
            match terminal::parse(host.surface, &body) {
                Some(Said::Data(keys)) => {
                    if host.keys.send(keys.to_vec()).await.is_err() {
                        break;
                    }
                }
                Some(Said::Resize(cols, rows)) => host.resize(cols, rows, Some(viewer)),
                // Closing the connection is the answer to one that leaves.
                _ => break,
            }
        }
        io::Result::Ok(())
    };
    let shown = async {
        let ended = ended(host);
        tokio::pin!(ended);
        loop {
            let how = tokio::select! {
                () = viewer.news.notified() => None,
                how = &mut ended => Some(how),
            };
            for frame in host.next(viewer) {
                frame::write_body(&mut write, &frame).await?;
            }
            if let Some(how) = how {
                return say(&mut write, how).await;
            }
        }
    };
    tokio::select! {
        result = told => result,
        result = shown => result,
    }
}

/// Start a host for `spec` in `cwd`, with `env` besides the base variables. It is ready once its
/// socket answers.
pub fn start(
    spec: &Spec,
    cwd: &Path,
    env: Vec<(OsString, OsString)>,
) -> io::Result<tokio::process::Child> {
    let mut command = system::starts(spec)?;
    let base = if spec.program.is_empty() {
        base_env()
    } else {
        crate::process::harness_env()
    };
    command
        .args(["pty-host", "--surface", &spec.surface.to_string()])
        .arg("--socket")
        .arg(&spec.socket)
        .args(["--window-secs", &spec.window.as_secs().to_string()])
        .args(["--cols", &spec.cols.to_string()])
        .args(["--rows", &spec.rows.to_string()])
        .arg("--")
        .args(&spec.program)
        .current_dir(cwd)
        .env_clear()
        .envs(base)
        .envs(env)
        // Nothing started in it counts as the Owner at a terminal of their own: a device may be
        // the one that types.
        .env("SEI_CLI_RUN", "terminal")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}
