//! Agents of a Space on Windows itself: what may run there, and that all of it ends. Codex is a
//! stand-in, so no vendor account is involved. What a turn does on any system is tested with
//! `exec`.
#![cfg(windows)]
use sei_worker::process::is_there;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const STAND_IN: [(&str, &str); 3] = [
    (
        "fake-codex.py",
        include_str!("../../sei-worker/tests/fixtures/fake-codex.py"),
    ),
    (
        "fake_trial.py",
        include_str!("../../sei-worker/tests/fixtures/fake_trial.py"),
    ),
    (
        "fake_web.py",
        include_str!("../../sei-worker/tests/fixtures/fake_web.py"),
    ),
];

/// Python itself, and not the name that opens the store.
fn python() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    std::env::split_paths(&path)
        .filter(|dir| !dir.ends_with("WindowsApps"))
        .map(|dir| dir.join("python.exe"))
        .find(|python| python.exists())
        .expect("the stand-in for Codex needs Python")
}

/// A program that runs `script` with what it is given, since only a program is started there.
fn program(at: &Path, script: &Path) {
    let source = format!(
        r#"using System; using System.Diagnostics; using System.Text.RegularExpressions;
class P {{ static int Main(string[] args) {{
    string line = "\"" + @"{}" + "\"";
    foreach (string arg in args)
        line += " \"" + Regex.Replace(Regex.Replace(arg, "(\\\\*)\"", "$1$1\\\""), "(\\\\+)$", "$1$1") + "\"";
    var child = Process.Start(new ProcessStartInfo(@"{}", line) {{ UseShellExecute = false }});
    child.WaitForExit();
    return child.ExitCode;
}} }}"#,
        script.display(),
        python().display()
    );
    let file = at.with_extension("cs");
    fs::write(&file, source).unwrap();
    let made = format!(
        "Add-Type -OutputType ConsoleApplication -OutputAssembly '{}' -Path '{}'",
        at.display(),
        file.display()
    );
    let mut shell = Command::new("powershell");
    let out = shell.args(["-NoProfile", "-Command", &made]).output();
    let out = out.unwrap();
    assert!(out.status.success(), "{out:?}");
}

struct Space {
    dir: tempfile::TempDir,
    project: String,
    daemon: Option<Child>,
}

impl Space {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for part in ["repo", "user", "codex"] {
            fs::create_dir(dir.path().join(part)).unwrap();
        }
        let mut space = Self {
            dir,
            project: String::new(),
            daemon: None,
        };
        for (name, text) in STAND_IN {
            fs::write(space.at("codex").join(name), text).unwrap();
        }
        program(
            &space.at("codex/codex.exe"),
            &space.at("codex/fake-codex.py"),
        );
        let first = ["commit", "-q", "--allow-empty", "-m", "first"];
        for args in [&["init", "-q"][..], &first] {
            let mut git = Command::new("git");
            git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
            git.args(args).current_dir(space.at("repo"));
            assert!(git.status().unwrap().success());
        }
        space.start();
        let repo = space.at("repo");
        let project = space.done(&["project", "add", repo.to_str().unwrap()]);
        let project: serde_json::Value = serde_json::from_str(&project).unwrap();
        space.project = project["project_id"].as_str().unwrap().to_owned();
        let allow = ["--allow", "FAKE_CODEX", "--allow", "FAKE_TURNS_LOG"];
        space.done(&[&["project", "env", &space.project][..], &allow].concat());
        space
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn sei(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sei"));
        command.arg("--home").arg(self.at("space")).args(args);
        command.env("USERPROFILE", self.at("user"));
        command.env("LOCALAPPDATA", self.at("user"));
        command.env("SEI_CODEX_BIN", self.at("codex/codex.exe"));
        command.env("SEI_CLAUDE_BIN", self.at("codex/codex.exe"));
        command.env("FAKE_TURNS_LOG", self.at("turns.log"));
        if self.at("floor").exists() {
            command.env("SEI_DISK_FLOOR_FILE", self.at("floor"));
        }
        command
    }

    /// A daemon that stays, as the one behind the desktop application does.
    fn start(&mut self) {
        let mut daemon = self.sei(&["daemon", "run"]);
        sei_link::local::prepare_home(&self.at("space")).unwrap();
        daemon.stdin(Stdio::null()).stdout(Stdio::null());
        self.daemon = Some(daemon.stderr(Stdio::null()).spawn().unwrap());
        self.done(&["daemon", "start"]);
    }

    fn run(&self, args: &[&str]) -> Output {
        self.sei(args).output().unwrap()
    }

    fn done(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Why that is refused.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    }

    fn exec<'a>(&'a self, more: &[&'a str]) -> Vec<&'a str> {
        let pass = ["--pass-env", "FAKE_TURNS_LOG", "--project", &self.project];
        [&["exec"][..], &pass, more].concat()
    }

    /// The prompts that Codex was given.
    fn prompts(&self) -> usize {
        let log = fs::read_to_string(self.at("turns.log.sent")).unwrap_or_default();
        log.matches("prompt:").count()
    }

    /// Work that would go on for five minutes, and the processes it has.
    fn busy(&self) -> (String, Vec<u32>) {
        let pids = self.at("turns.log.pids");
        let _ = fs::remove_file(&pids);
        let pass = ["--pass-env", "FAKE_TURNS_LOG", "fake:hang"];
        let session = self.done(&[&["--bg", "--project", &self.project], &pass[..]].concat());
        wait_for("the work to begin", || pids.exists());
        let pids: serde_json::Value = serde_json::from_slice(&fs::read(pids).unwrap()).unwrap();
        let pid = |name: &str| u32::try_from(pids[name].as_u64().unwrap()).unwrap();
        // Between the Worker and Codex is only the program made here.
        let all = vec![pid("tool"), pid("codex"), pid("worker")];
        assert!(all.iter().all(|pid| is_there(*pid)));
        (session, all)
    }

    fn kill(&mut self) {
        let mut daemon = self.daemon.take().unwrap();
        daemon.kill().unwrap();
        daemon.wait().unwrap();
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
    }
}

fn wait_for(what: &str, mut there: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !there() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn codex_works_only_while_its_own_sandbox_holds() {
    let space = Space::new();
    let about = space.at("codex/windows-sandbox");
    fs::write(&about, "notConfigured").unwrap();
    let why = space.refused(&space.exec(&["fake:edit"]));
    assert!(why.contains("sandbox is not set up"), "{why}");
    // It says that all is well, and then would only read, and run without a sandbox what is allowed.
    fs::write(&about, "lost").unwrap();
    let why = space.refused(&["provider", "check", "codex"]);
    assert!(why.contains("gave readOnly"), "{why}");
    assert_eq!(space.prompts(), 0);

    fs::remove_file(&about).unwrap();
    space.done(&["provider", "check", "codex"]);
    space.done(&space.exec(&["fake:edit"]));
    let made = fs::read_to_string(space.at("repo/hello.txt")).unwrap();
    assert_eq!(made.trim(), "hello");
    assert_eq!(space.prompts(), 1);

    // It was seen to do all it has to, but that says nothing about today.
    fs::write(&about, "updateRequired").unwrap();
    let why = space.refused(&space.exec(&["fake:edit"]));
    assert!(why.contains("sandbox is not set up"), "{why}");
    assert_eq!(space.prompts(), 1);
}

#[test]
fn what_nothing_holds_is_refused_before_it_starts() {
    let space = Space::new();
    let sandbox = ["workspace", "new", &space.project, "--checkout", "sandbox"];
    let why = space.refused(&sandbox);
    assert!(
        why.contains("sandbox cannot run in a Space on Windows"),
        "{why}"
    );
    let why = space.refused(&space.exec(&["--harness", "claude", "go"]));
    assert!(why.contains("Claude Code has no sandbox"), "{why}");
    for harness in ["pi", "opencode"] {
        space.refused(&space.exec(&["--harness", harness, "go"]));
    }
    assert_eq!(space.prompts(), 0);
}

#[test]
fn a_script_in_place_of_codex_is_not_even_asked_for_its_version() {
    let mut space = Space::new();
    space.kill();
    let ran = space.at("ran");
    let script = space.at("codex/codex.cmd");
    let text = format!(
        "@echo ran>\"{}\"\r\n@echo codex-cli 9.9.9\r\n",
        ran.display()
    );
    fs::write(&script, text).unwrap();
    // Named by the user, and found.
    for told in [true, false] {
        let mut exec = space.sei(&space.exec(&["go"]));
        exec.env_remove("SEI_CODEX_BIN");
        if told {
            exec.env("SEI_CODEX_BIN", &script);
        } else {
            fs::remove_file(space.at("codex/codex.exe")).unwrap();
            let path = std::env::var_os("PATH").unwrap();
            let all = std::iter::once(space.at("codex")).chain(std::env::split_paths(&path));
            exec.env("PATH", std::env::join_paths(all).unwrap());
        }
        let out = exec.output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && said.contains("not a script"),
            "{said}"
        );
        assert!(!ran.exists());
        space.run(&["daemon", "stop"]);
    }
}

#[test]
fn a_stop_and_an_emergency_stop_end_all_of_it() {
    let space = Space::new();
    let (session, all) = space.busy();
    space.done(&["stop", &session]);
    assert!(all[..2].iter().all(|pid| !is_there(*pid)));

    let (_, all) = space.busy();
    space.done(&["estop"]);
    wait_for("the end of it", || all.iter().all(|pid| !is_there(*pid)));
    let why = space.refused(&space.exec(&["fake:edit"]));
    assert!(why.contains("stop"), "{why}");
    assert_eq!(space.prompts(), 2);
}

#[test]
fn nothing_goes_on_without_the_daemon_and_nothing_is_done_twice() {
    let mut space = Space::new();
    let (session, all) = space.busy();
    space.kill();
    wait_for("the end of it", || all.iter().all(|pid| !is_there(*pid)));
    space.start();
    let shown = space.done(&["logs", &session]);
    assert!(shown.contains("nothing was run again"), "{shown}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(space.prompts(), 1);
}

/// Nothing can be made to stand still on Windows, so what runs is ended and its changes are kept.
#[test]
fn a_nearly_full_disk_ends_what_runs_and_lets_nothing_new_begin() {
    let mut space = Space::new();
    space.kill();
    let floor = space.at("floor");
    fs::write(&floor, "1").unwrap();
    space.start();
    fs::write(space.at("repo/kept.txt"), "mine").unwrap();
    let (session, all) = space.busy();
    fs::write(&floor, "999999999").unwrap();
    wait_for("the end of it", || all.iter().all(|pid| !is_there(*pid)));
    let logs = || space.done(&["logs", &session]);
    wait_for("its end to be told", || logs().contains("interrupted"));
    assert_eq!(
        fs::read_to_string(space.at("repo/kept.txt")).unwrap(),
        "mine"
    );

    let pass = ["--pass-env", "FAKE_TURNS_LOG", "fake:edit"];
    space.done(&[&["--bg", "--project", &space.project], &pass[..]].concat());
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        space.prompts(),
        1,
        "nothing begins, and nothing begins again"
    );
    fs::write(&floor, "1").unwrap();
    wait_for("the new work", || space.at("repo/hello.txt").exists());
    assert_eq!(space.prompts(), 2);
}
