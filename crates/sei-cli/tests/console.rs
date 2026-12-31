//! Terminals of a Space on Windows itself, in its real shell. What they do on any system is tested
//! with the agents.
#![cfg(windows)]
use sei_link::uds;
use sei_worker::process::is_there;
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

struct Space {
    dir: tempfile::TempDir,
    workspace: String,
    daemon: Child,
}

impl Space {
    /// With a resident daemon and one workspace.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("space");
        sei_link::local::prepare_home(&home).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_sei"));
        command.arg("--home").arg(&home).args(["daemon", "run"]);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        let daemon = command.stderr(Stdio::null()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while uds::is_dead(&home.join(uds::SOCKET)).unwrap() {
            assert!(Instant::now() < deadline, "the daemon did not start");
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut space = Self {
            dir,
            workspace: String::new(),
            daemon,
        };
        let repo = space.dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let first = ["commit", "-q", "--allow-empty", "-m", "first"];
        for args in [&["init", "-q"][..], &first] {
            let mut git = Command::new("git");
            git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
            assert!(
                git.args(args)
                    .current_dir(&repo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        space.done(&["daemon", "start"]);
        let read = |said: String| serde_json::from_str::<serde_json::Value>(&said).unwrap();
        let project = read(space.done(&["project", "add", repo.to_str().unwrap()]));
        let id = project["project_id"].as_str().unwrap();
        let made = read(space.done(&["workspace", "new", id]));
        let workspace = &made["workspace"]["workspace_id"];
        space.workspace = workspace.as_str().unwrap().to_owned();
        space
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("space")
    }

    fn sei(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sei"));
        command.arg("--home").arg(self.home()).args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.sei(args).output().unwrap()
    }

    fn done(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn open(&self) -> String {
        self.done(&["terminal", "open", &self.workspace, "--detach"])
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
    }
}

/// `sei terminal attach`, with pipes in place of a screen and keys.
struct Used {
    child: Child,
    shows: Arc<Mutex<Vec<u8>>>,
}

impl Used {
    fn at(space: &Space, id: &str) -> Self {
        let mut command = space.sei(&["terminal", "attach", id]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let shows = Arc::<Mutex<Vec<u8>>>::default();
        let (mut out, to) = (child.stdout.take().unwrap(), shows.clone());
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(n @ 1..) = out.read(&mut bytes) {
                to.lock().unwrap().extend(&bytes[..n]);
            }
        });
        Self { child, shows }
    }

    fn types(&mut self, line: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(format!("{line}\r").as_bytes()).unwrap();
    }

    /// What it shows between `<name=` and `>`, once it does.
    fn says(&self, name: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let shown = String::from_utf8_lossy(&self.shows.lock().unwrap()).into_owned();
            let after = shown.rsplit_once(&format!("<{name}="));
            if let Some((said, _)) = after.and_then(|(_, after)| after.split_once('>')) {
                return said.to_owned();
            }
            assert!(Instant::now() < deadline, "{name}: {shown:?}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn ends(&mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "the terminal goes on");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// The process between the host and the shell.
    fn first(&mut self) -> u32 {
        self.types(
            "$own = Get-CimInstance Win32_Process -Filter \"ProcessId=$PID\"; \
             '<{0}={1}>' -f 'first', $own.ParentProcessId",
        );
        self.says("first").parse().unwrap()
    }

    /// Start a program that goes on for ten minutes, and give its process ID.
    fn starts(&mut self) -> u32 {
        // The line itself does not have what is looked for.
        self.types(
            "$p = Start-Process -PassThru -WindowStyle Hidden ping.exe '-n','600','127.0.0.1'; \
             '<{0}={1}>' -f 'child', $p.Id",
        );
        self.says("child").parse().unwrap()
    }
}

impl Drop for Used {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Ends that one process, whatever comes of the test.
#[must_use]
struct Started(u32);

impl Drop for Started {
    fn drop(&mut self) {
        let mut end = Command::new("taskkill");
        end.args(["/F", "/PID", &self.0.to_string()]);
        let _ = end.stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

#[test]
fn a_terminal_outlives_its_daemon_and_ends_with_all_that_runs_in_it() {
    let mut space = Space::new();
    let id = space.open();
    let mut used = Used::at(&space, &id);
    used.types("$kept = 6 * 7; '<{0}={1}>' -f 'at', (Get-Location).Path");
    let at = PathBuf::from(used.says("at"));
    assert!(at.join(".git").exists(), "{at:?}");
    let child = Started(used.starts());
    assert!(is_there(child.0));

    space.daemon.kill().unwrap();
    space.daemon.wait().unwrap();
    assert_eq!(space.done(&["terminal", "list"]).lines().count(), 1);
    let mut used = Used::at(&space, &id);
    used.types("'<{0}={1}>' -f 'kept', $kept");
    assert_eq!(used.says("kept"), "42");

    space.done(&["terminal", "close", &id]);
    assert!(
        !is_there(child.0),
        "it was still there once the terminal was closed"
    );
    assert_eq!(used.ends(), Some(0));
    assert_eq!(space.done(&["terminal", "list"]), "");
}

#[test]
fn a_shell_that_ends_leaves_what_has_a_window_of_its_own() {
    let space = Space::new();
    let mut used = Used::at(&space, &space.open());
    let child = Started(used.starts());
    used.types("exit 7");
    assert_eq!(used.ends(), Some(7));
    assert_eq!(space.done(&["terminal", "list"]), "");
    // It has had the time that a closing console gives.
    std::thread::sleep(Duration::from_secs(6));
    assert!(
        is_there(child.0),
        "an editor would have lost what was not saved"
    );
}

#[test]
fn if_the_first_process_dies_the_rest_does_not_go_on() {
    let space = Space::new();
    let mut used = Used::at(&space, &space.open());
    let first = used.first();
    let child = Started(used.starts());
    drop(Started(first));
    assert_ne!(used.ends(), None);
    assert!(!is_there(child.0));
    assert_eq!(space.done(&["terminal", "list"]), "");
}

#[test]
fn closing_ends_all_even_if_the_first_process_hangs() {
    let space = Space::new();
    let id = space.open();
    let mut used = Used::at(&space, &id);
    let first = used.first();
    let child = Started(used.starts());
    let hang = format!(
        "$t = Add-Type -PassThru -Name N -Namespace W -MemberDefinition \
         '[DllImport(\"ntdll.dll\")] public static extern int NtSuspendProcess(IntPtr p);'; \
         exit $t::NtSuspendProcess((Get-Process -Id {first}).Handle)"
    );
    // A script in a file, since the quotes in a command would not arrive.
    let script = space.dir.path().join("hang.ps1");
    fs::write(&script, hang).unwrap();
    let mut shell = Command::new("powershell");
    shell.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]);
    assert!(shell.arg(&script).status().unwrap().success());
    space.done(&["terminal", "close", &id]);
    assert!(!is_there(child.0) && !is_there(first));
}
