//! `sei exec` through a real daemon and Worker in a temporary Space, against a fake
//! `codex app-server`, so no vendor account is involved.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

const SEI: &str = env!("CARGO_BIN_EXE_sei");

fn fake_codex() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../sei-worker/tests/fixtures/fake-codex.py")
}

/// A Space with one registered git project; returns the Space, the project root and its ID.
fn space() -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("demo");
    fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
    }
    let out = sei(
        dir.path(),
        "edit",
        &["project", "add", repo.to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let project: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    (
        dir,
        repo,
        project["project_id"].as_str().unwrap().to_owned(),
    )
}

fn command(dir: &Path, mode: &str, args: &[&str]) -> Command {
    let mut command = Command::new(SEI);
    command
        .arg("--home")
        .arg(dir.join("space"))
        .args(args)
        .env("SEI_CODEX_BIN", fake_codex())
        .env("FAKE_CODEX", mode)
        .env("OPENAI_API_KEY", "sk-must-not-reach-codex");
    command
}

fn sei(dir: &Path, mode: &str, args: &[&str]) -> Output {
    command(dir, mode, args).output().unwrap()
}

/// The daemon has exited: its single-writer lock on the Space is free right now.
fn daemon_gone(dir: &Path) -> bool {
    fs::File::open(dir.join("space/sei.lock"))
        .unwrap()
        .try_lock()
        .is_ok()
}

#[test]
fn exec_delegates_a_session_that_edits_the_project_and_leaves_nothing_running() {
    let (dir, repo, project) = space();
    let out = sei(
        dir.path(),
        "env",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "create hello.txt",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        result["session"]["session_id"]
            .as_str()
            .unwrap()
            .starts_with("agt_")
    );
    assert_eq!(result["outcome"]["end"]["status"], "completed");
    assert_eq!(result["outcome"]["changed_files"][0], "hello.txt");
    // The Worker checks the workspace itself; the fake's notes are new untracked files too.
    let verified = result["outcome"]["workspace_changes"].as_array().unwrap();
    assert!(verified.iter().any(|p| p == "hello.txt"), "{verified:?}");
    assert_eq!(
        fs::read_to_string(repo.join("hello.txt")).unwrap(),
        "hello\n"
    );
    // Only allowed variables reached the vendor; the credential the caller did not pass is absent.
    let env: serde_json::Value =
        serde_json::from_slice(&fs::read(repo.join("env.json")).unwrap()).unwrap();
    assert!(env.get("OPENAI_API_KEY").is_none() && env["FAKE_CODEX"] == "env");
    // The command returned only after the daemon it started had exited.
    assert!(daemon_gone(dir.path()));
}

#[test]
fn cli_non_interactive_approval_fails_closed_with_exit_code_3() {
    let (dir, repo, project) = space();
    let started = Instant::now();
    let out = sei(
        dir.path(),
        "ask",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "clean up",
        ],
    );
    let elapsed = started.elapsed();
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!repo.join("ran.txt").exists());
    assert_eq!(
        fs::read_to_string(repo.join("decision")).unwrap(),
        "decline"
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        result["outcome"]["end"]["requests"][0]
            .as_str()
            .unwrap()
            .contains("touch ran.txt")
    );
    // Refusal itself takes milliseconds; the rest is the daemon's cold start and exit.
    assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
    assert!(daemon_gone(dir.path()));
}

#[test]
fn cancelling_exec_stops_the_harness_and_its_descendants() {
    let (dir, repo, project) = space();
    let mut child = command(
        dir.path(),
        "noisy",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "loop",
        ],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let grandchild = repo.join("grandchild");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !grandchild.exists() {
        assert!(Instant::now() < deadline, "the harness never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    // The caller goes away, as on Ctrl-C.
    child.kill().unwrap();
    child.wait().unwrap();
    let pid: i32 = fs::read_to_string(&grandchild)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
        assert!(
            Instant::now() < deadline,
            "a harness descendant outlived the cancelled turn"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while !daemon_gone(dir.path()) {
        assert!(
            Instant::now() < deadline,
            "the daemon stayed up after its last client left"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
