//! Terminals in workspaces, used here and from a paired device. They run a plain `sh` that reads
//! nobody's settings.
use super::remote::{configure, paired, run, there};
use super::*;
use sei_link::terminal::Said;
use sei_types::id::WorkspaceSurfaceId;
use std::{
    io::Write,
    sync::{Arc, Mutex},
};

fn plain(dir: &Path, args: &[&str]) -> Command {
    let mut command = command(dir, "hang", args);
    command.env("SHELL", "/bin/sh").env("HOME", dir);
    command
}

/// A resident daemon that gives its terminals the plain shell.
pub(super) fn start(dir: &Path) -> Resident {
    done(plain(dir, &["daemon", "start"]));
    Resident(dir.to_owned())
}

fn done(mut command: Command) -> String {
    let out = command.output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout).trim().to_owned()
}

pub(super) fn workspace(dir: &Path, project: &str) -> String {
    let made = done(plain(dir, &["workspace", "new", project]));
    let made: serde_json::Value = serde_json::from_str(&made).unwrap();
    let workspace = made["workspace"]["workspace_id"].as_str();
    workspace.unwrap_or_else(|| panic!("{made}")).to_owned()
}

pub(super) fn open(dir: &Path, workspace: &str, more: &[&str]) -> String {
    let args = [&["terminal", "open", workspace, "--detach"], more].concat();
    done(plain(dir, &args))
}

fn listed(dir: &Path) -> Vec<String> {
    let list = done(plain(dir, &["terminal", "list"]));
    let ids = list.lines().map(|line| line.split("  ").next().unwrap());
    ids.map(str::to_owned).collect()
}

/// A command that uses a terminal, with pipes in place of a screen and keys.
pub(super) struct Used {
    child: std::process::Child,
    shows: Arc<Mutex<String>>,
    says: Arc<Mutex<String>>,
}

impl Used {
    fn of(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (shows, says) = (watch_stdout(&mut child), watch_stderr(&mut child));
        Self { child, shows, says }
    }

    pub(super) fn at(dir: &Path, id: &str) -> Self {
        Self::of(plain(dir, &["terminal", "attach", id]))
    }

    pub(super) fn types(&mut self, line: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(format!("{line}\r").as_bytes()).unwrap();
    }

    fn shown(&self) -> String {
        self.shows.lock().unwrap().clone()
    }

    pub(super) fn sees(&self, text: &str) {
        let start = Instant::now();
        while !self.shown().contains(text) {
            let waited = start.elapsed();
            assert!(waited < Duration::from_secs(20), "{:?}", self.shown());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The number that follows `name=`.
    pub(super) fn number(&self, name: &str) -> i64 {
        let read = || {
            let shown = self.shown();
            let (_, after) = shown.rsplit_once(&format!("{name}="))?;
            let (number, _) = after.split_once('\r')?;
            number.parse().ok()
        };
        let start = Instant::now();
        while read().is_none() && start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        read().unwrap_or_else(|| panic!("{name}: {:?}", self.shown()))
    }

    fn ends(&mut self, code: i32) -> String {
        wait_for("the command to end", || {
            self.child.try_wait().unwrap().is_some()
        });
        let status = self.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let says = self.says.lock().unwrap().clone();
        assert_eq!(status.code(), Some(code), "{says}");
        says
    }
}

impl Drop for Used {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn terminals_are_apart_and_outlive_who_uses_them_and_their_daemon() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    let _daemon = start(dir);
    let (first, second) = (workspace(dir, &project), workspace(dir, &project));
    let (one, two) = (
        open(dir, &first, &["--name", "one"]),
        open(dir, &second, &[]),
    );
    assert_eq!(listed(dir).len(), 2);
    let (mut a, mut b) = (Used::at(dir, &one), Used::at(dir, &two));
    a.types("x=one; echo $x-$((40+2))");
    b.types("x=two; echo $x-$((40+2)); pwd");
    a.sees("one-42");
    b.sees("two-42");
    b.sees("demo");

    // Each has a size of its own.
    let resize = |id: &str, cols: u16, rows: u16| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let link = sei_link::local::connect(&dir.join("space"), false, None).await;
            let params = serde_json::json!({ "surface_id": id, "cols": cols, "rows": rows });
            let mut link = link.unwrap().unwrap();
            link.call("surface.resize", params).await.unwrap();
        });
    };
    resize(&one, 97, 31);
    wait_for("the new size", || {
        a.types("stty size");
        std::thread::sleep(Duration::from_millis(100));
        a.shown().contains("31 97")
    });
    b.types("stty size");
    b.sees("24 80");
    assert!(!a.shown().contains("two") && !b.shown().contains("one"));

    // Who comes back sees what the terminal shows now, though it was said to somebody else.
    drop(a);
    let mut a = Used::at(dir, &one);
    a.sees("one-42");
    // It has seen nothing but this terminal, and types into nothing else.
    // The job does not end when it is only asked to.
    a.types("sh -c 'trap \"\" HUP TERM; echo job=$$; sleep 300; true' &");
    a.types("echo shell=$$; echo run-by-$SEI_CLI_RUN.");
    a.sees("run-by-terminal.");
    let (job, shell) = (a.number("job"), a.number("shell"));

    // A new version takes them over as they are.
    let before = daemon_pid(dir);
    done(plain(dir, &["daemon", "upgrade"]));
    assert_ne!(daemon_pid(dir), before);
    let (mut a, mut b) = (Used::at(dir, &one), Used::at(dir, &two));
    a.types("echo shell=$$");
    assert_eq!(a.number("shell"), shell);
    b.sees("two-42");

    // What runs in them does not notice that the daemon died. A command that used one says so.
    signal(daemon_pid(dir), nix::sys::signal::Signal::SIGKILL);
    for used in [&mut a, &mut b] {
        let says = used.ends(4);
        assert!(says.contains("may not have arrived"), "{says}");
    }
    assert_eq!(listed(dir), [one.clone(), two.clone()]);
    let mut a = Used::at(dir, &one);
    a.types("echo still-$x-$((1+1)); echo shell=$$");
    a.sees("still-one-2");
    assert_eq!(a.number("shell"), shell);

    // Closing one ends all that runs in it, and nothing else.
    assert!(alive(job));
    done(plain(dir, &["terminal", "close", &one]));
    assert!(!alive(shell));
    wait_for("the background job to end", || !alive(job));
    a.ends(0);
    assert_eq!(listed(dir), [two.as_str()]);
    let (code, _, said) = run(dir, &["terminal", "attach", &one]);
    assert!(
        code == 1 && said.contains("no such terminal"),
        "{code} {said}"
    );
    // One that ends by itself says how.
    let mut b = Used::at(dir, &two);
    b.types("echo $x; exit 7");
    b.ends(7);
    // Looked at before a command starts another daemon, which would tidy up too.
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    let rows = "SELECT count(*) FROM workspace_surfaces";
    wait_for("the last terminal to be forgotten", || {
        db.query_row(rows, [], |r| r.get::<_, i64>(0)).unwrap() == 0
    });
    assert!(listed(dir).is_empty());

    // None of it is history.
    for file in ["sei.db", "sei.db-wal"] {
        let bytes = fs::read(dir.join("space").join(file)).unwrap_or_default();
        assert!(!bytes.windows(6).any(|bytes| bytes == b"one-42"), "{file}");
    }
}

#[test]
fn a_terminal_does_not_get_what_the_daemon_was_started_with() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    wait_for("no daemon", || daemon_gone(dir));
    let _stop = Resident(dir.to_owned());
    // As a service manager starts it, and not a command that hands its variables over.
    let mut daemon = plain(dir, &["daemon", "run"]);
    let mut daemon = daemon.env("SYNTH_SECRET", SECRET).spawn().unwrap();
    wait_for("the daemon", || !daemon_gone(dir));
    let id = open(dir, &workspace(dir, &project), &[]);
    let mut used = Used::at(dir, &id);
    used.types("echo has-[$SYNTH_SECRET]");
    used.sees("has-[]");
    done(plain(dir, &["daemon", "stop"]));
    daemon.wait().unwrap();
}

/// Types into a command at a terminal of its own, waits for `seen`, and then types `last`.
const AT_KEYS: &str = r#"
import fcntl, os, pty, signal, struct, sys, termios
signal.alarm(30)
seen, last = sys.argv[1].encode(), sys.argv[2].encode().decode("unicode_escape").encode()
pid, fd = pty.fork()
if pid == 0:
    os.execvp(sys.argv[4], sys.argv[4:])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 33, 101, 0, 0))
os.write(fd, sys.argv[3].encode() + b"\r")
shown = b""
while seen not in shown:
    shown += os.read(fd, 4096)
while last:
    last = last[os.write(fd, last):]
try:
    while more := os.read(fd, 4096):
        shown += more
except OSError:
    pass
sys.stdout.buffer.write(shown)
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
"#;

#[test]
fn at_a_keyboard_every_key_goes_there_but_the_one_that_leaves() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    let _daemon = start(dir);
    let id = open(dir, &workspace(dir, &project), &[]);
    let keys = |seen: &str, last: &str, typed: &str| {
        let sei = plain(dir, &["terminal", "attach", &id]);
        let mut python = Command::new("python3");
        python.args(["-c", AT_KEYS, seen, last, typed]);
        python.arg(sei.get_program()).args(sei.get_args());
        let out = python.stdin(Stdio::null()).output().unwrap();
        (out.status.code().unwrap(), text(&out.stdout))
    };
    // Ctrl-C ends the program there, not this command.
    // It speaks from the program itself: a shell that is about to start one can miss the key.
    let program = "sh -c 'echo up-$((40+2)); exec sleep 300'";
    let (code, shown) = keys("up-42", r"\x03\x1d", program);
    assert!(code == 0 && shown.contains("left it running"), "{shown}");
    let mut again = Used::at(dir, &id);
    again.types("echo after-$((40+2))");
    again.sees("after-42");
    // All that was typed before leaving gets there, however much that is.
    let program =
        "stty raw -echo; echo go-$((40+2)); echo got-$(($(head -c 60000 | wc -c))); stty sane";
    let (code, shown) = keys("go-42", &("x".repeat(60_000) + r"\x1d"), program);
    assert!(code == 0 && shown.contains("left it running"), "{shown}");
    again.sees("got-60000");
    // It took the size of the window it is shown in.
    let (code, shown) = keys("33 101", r"\x1d", "sleep 0.3; stty size");
    assert!(code == 0 && shown.contains("left it running"), "{shown}");
    assert_eq!(listed(dir), [id.as_str()]);
}

#[test]
fn a_terminal_ends_with_its_workspace_or_when_sei_is_stopped() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    let _stop = Resident(dir.to_owned());
    wait_for("no daemon", || daemon_gone(dir));
    let first = workspace(dir, &project);
    let shell = |id: &str| {
        let mut used = Used::at(dir, id);
        used.types("echo shell=$$");
        used.number("shell")
    };
    let kept = open(dir, &first, &["--keep"]);
    let (kept_shell, usual_shell) = (shell(&kept), shell(&open(dir, &first, &[])));
    // Nobody uses Sei, but the terminals still run.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!daemon_gone(dir));
    let settled = done(plain(dir, &["workspace", "settle", &first]));
    assert!(settled.contains("terminal: shell"), "{settled}");
    assert_eq!(listed(dir), [kept.as_str()]);
    assert!(alive(kept_shell) && !alive(usual_shell));
    done(plain(dir, &["workspace", "archive", &first]));
    assert!(!alive(kept_shell));
    let (code, _, _) = run(dir, &["terminal", "open", &first, "--detach"]);
    assert_eq!(code, 1);
    assert!(listed(dir).is_empty());
    wait_for("the daemon to leave", || daemon_gone(dir));

    let last = shell(&open(dir, &workspace(dir, &project), &[]));
    done(plain(dir, &["daemon", "stop"]));
    wait_for("the daemon to leave", || daemon_gone(dir));
    assert!(!alive(last));
    assert!(listed(dir).is_empty());
}

#[test]
fn a_device_types_only_with_the_whole_space_and_never_after_it_is_revoked() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    configure(dir, Some(&page::relay(None, None).0));
    let _daemon = start(dir);
    let other = dir.join("other");
    git_repo(&other);
    let other = add(dir, &other);
    let shown_in = workspace(dir, &project);
    let shown = open(dir, &shown_in, &[]);
    let hidden_in = workspace(dir, &other);
    let hidden = open(dir, &hidden_in, &[]);
    let (full, full_id) = paired(dir, "full", &[]);
    let (limited, _) = paired(dir, "limited", &["--scope", &project]);
    let (full, limited) = (full.path(), limited.path());
    let at = |device: &Path, id: &str| {
        Used::of(command(
            device,
            "hang",
            &["--host", "work", "terminal", "attach", id],
        ))
    };

    // Bytes that are no text arrive as they are, and so do those that come back.
    let mut a = at(full, &hidden);
    a.types("stty -echo; head -c 4 | od -An -tx1 | tr -s ' '; stty echo; echo over-$((40+2))");
    std::thread::sleep(Duration::from_millis(300));
    let stdin = a.child.stdin.as_mut().unwrap();
    stdin.write_all(b"\x01\xff\xc3(\r").unwrap();
    a.sees("ff c3 28");
    a.sees("over-42");

    // The other one sees the terminal of its project, and nothing of any other.
    assert_eq!(there(full, &["terminal", "list"]).1.lines().count(), 2);
    let list = there(limited, &["terminal", "list"]).1;
    assert!(
        list.starts_with(&shown) && list.lines().count() == 1,
        "{list}"
    );
    let mut local = Used::at(dir, &shown);
    local.types("echo seen-$((40+2))");
    let mut watching = at(limited, &shown);
    watching.sees("seen-42");
    // It cannot type there: what runs in a terminal is not confined to the project.
    watching.types("touch typed");
    let says = watching.ends(3);
    assert!(says.contains("only watch"), "{says}");
    for args in [
        &["attach", &hidden][..],
        &["open", &shown_in, "--detach"],
        &["open", &hidden_in, "--detach"],
        &["open", "wks_01KD0000000000000000000001", "--detach"],
        &["close", &shown],
        &["close", &hidden],
    ] {
        let (code, out, said) = there(limited, &[&["terminal"], args].concat());
        assert!(code == 3 && out.is_empty(), "{args:?}: {code} {out} {said}");
    }
    local.types("ls; echo listed-$((40+2))");
    local.sees("listed-42");
    assert!(!local.shown().contains("typed"));

    let revoke = ["device", "revoke", &full_id, "--reason", "lost_device"];
    assert_eq!(run(dir, &revoke).0, 0);
    let start = Instant::now();
    let says = a.ends(3);
    assert!(start.elapsed() < Duration::from_secs(1), "{says}");
    assert_eq!(listed(dir).len(), 2);
}

#[test]
fn a_viewer_that_does_not_read_holds_nothing_up_and_then_sees_what_is_there() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    let _daemon = start(dir);
    let id = open(dir, &workspace(dir, &project), &[]);
    let surface: WorkspaceSurfaceId = id.parse().unwrap();
    let over = dir.join("over");
    let flood = format!(
        "yes flooded | head -c 30000000; touch {}; echo last-$((40+2))\r",
        over.display()
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut bytes, mut redrawn, mut shown) = (0, 0, String::new());
    runtime.block_on(async {
        let link = sei_link::local::connect(&dir.join("space"), false, None).await;
        let mut link = link.unwrap().unwrap();
        let (say, said) = tokio::sync::mpsc::channel(4);
        let (last, mut seen) = tokio::sync::watch::channel(false);
        let using = link.terminal(surface, Some((80, 24)), said, |said| {
            match said {
                Said::Data(more) => {
                    bytes += more.len();
                    shown += &String::from_utf8_lossy(more);
                }
                Said::Redraw(screen) => {
                    redrawn += 1;
                    shown = String::from_utf8_lossy(screen).into_owned();
                }
                Said::Resize(..) | Said::Leave => return Ok(()),
            }
            if shown.contains("flooded\r\n") && !over.exists() {
                wait_for("the shell to be done with it", || over.exists());
            }
            last.send_replace(shown.contains("last-42"));
            Ok(())
        });
        say.send(Said::Data(flood.as_bytes()).frame(surface))
            .await
            .unwrap();
        tokio::select! {
            over = using => panic!("{over:?}"),
            _ = seen.wait_for(|seen| *seen) => {}
            () = tokio::time::sleep(Duration::from_secs(60)) => panic!("not all of it was shown"),
        }
    });
    // Once to begin with, and once for all that it missed.
    assert!(redrawn >= 2, "{redrawn}");
    assert!(bytes < 5_000_000, "{bytes}");
}

#[test]
fn a_harness_shows_its_own_screen_on_a_copy_that_leaves_the_session_as_it_was() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(
        dir,
        &project,
        &["FAKE_CODEX", "FAKE_TURNS_LOG", "SYNTH_SECRET"],
    );
    configure(dir, None);
    let log = dir.join("turns.log");
    let start = plain(dir, &["daemon", "start"])
        .env("FAKE_TURNS_LOG", &log)
        .env("SYNTH_SECRET", "only-if-asked")
        .output()
        .unwrap();
    assert!(start.status.success(), "{}", text(&start.stderr));
    let _daemon = Resident(dir.to_owned());
    for harness in ["codex", "claude"] {
        let args = [
            "exec",
            "--project",
            &project,
            "--harness",
            harness,
            "fake:edit first",
        ];
        let session = turn(dir, &args);
        let before = facts(dir, &session);
        let screen = |more: &[&str]| {
            let args = [&["attach", &session, "--ui", "tui"], more].concat();
            Used::of(command(dir, "hang", &args))
        };
        let mut used = screen(&[]);
        used.sees(&format!("{harness} screen"));
        assert!(!used.shown().contains("only-if-asked"));
        // It is not the chat, and says so.
        assert!(used.says.lock().unwrap().contains("a copy"));
        let list = done(plain(dir, &["terminal", "list", "--json"]));
        assert!(list.contains(&session), "{list}");
        used.types("");
        used.ends(0);
        if harness == "codex" {
            let mut used = screen(&["--pass-env", "SYNTH_SECRET"]);
            used.sees("only-if-asked");
            used.types("");
            used.ends(0);
            let says = screen(&["--pass-env", "AWS_SECRET_ACCESS_KEY"]).ends(3);
            assert!(says.contains("not approved"), "{says}");
        }
        // The chat shows what it did before, and goes on in the thread that Sei knows.
        assert_eq!(facts(dir, &session), before);
        let shown = run(dir, &["attach", &session]);
        assert!(shown.0 == 0 && shown.1.contains("first"), "{shown:?}");
        turn(dir, &["resume", &session, "fake:edit second"]);
    }
    assert!(sei_worker::harness::screen("pi", "thread", dir).is_none());

    // Also a device that may use every terminal gets no credentials this way.
    let (device, _) = paired(dir, "full", &[]);
    let session = turn(dir, &["exec", "--project", &project, "fake:edit first"]);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let params =
        serde_json::json!({ "session": session, "workspace_id": workspace(dir, &project) });
    let asked = runtime.block_on(async {
        let home = device.path().join("space");
        let mut link = sei_link::spaces::connect(&home, "work").await.unwrap();
        link.call("surface.open", params).await
    });
    let Err(sei_link::local::LinkError::Refused(e)) = asked else {
        panic!("{asked:?}")
    };
    assert_eq!(e.code, sei_types::error::ErrorCode::ScopeForbidden);
    assert!(e.message.contains("only on the Space's machine"), "{e}");
}

#[test]
fn a_harness_shows_no_screen_of_its_own_while_a_turn_runs() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let _daemon = resident(dir, &log);
    let busy = busy(dir, &project, "fake:hang first", &log);
    let (code, _, said) = run(dir, &["attach", &busy, "--ui", "tui"]);
    assert!(code == 1 && said.contains("running"), "{code} {said}");
}
