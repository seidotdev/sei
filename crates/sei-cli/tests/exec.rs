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
    git_repo(&repo);
    let id = add(dir.path(), &repo);
    allow(dir.path(), &id, &["FAKE_CODEX"]);
    (dir, repo, id)
}

/// An Owner approves these launching-environment variables for the project's harnesses.
fn allow(dir: &Path, project: &str, names: &[&str]) {
    let mut args = vec!["project", "env", project];
    for name in names {
        args.extend(["--allow", name]);
    }
    let out = sei(dir, "edit", &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_repo(path: &Path) {
    fs::create_dir(path).unwrap();
    let commit = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ];
    for args in [&["init", "-q"][..], &commit] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(path)
                .status()
                .unwrap()
                .success()
        );
    }
}

fn add(dir: &Path, path: &Path) -> String {
    let out = sei(dir, "edit", &["project", "add", path.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let project: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    project["project_id"].as_str().unwrap().to_owned()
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

#[test]
fn a_warm_daemon_gives_each_project_only_its_approved_variables() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    git_repo(&a);
    git_repo(&b);
    // The daemon starts from a terminal holding two credentials and an unrelated variable.
    let started = command(dir.path(), "env", &["daemon", "start"])
        .env("SECRET_A", "marker-a-7f3c")
        .env("SECRET_B", "marker-b-91d2")
        .env("UNRELATED_TOKEN", "marker-u-55e0")
        .output()
        .unwrap();
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    // The daemon itself holds no credential in its environment, so nothing it starts without
    // clearing (git run by a library, a repository's git hooks) can inherit one.
    let env = daemon_environment(&dir.path().join("space"));
    assert!(env.contains("PATH=") && !env.contains("marker-"), "{env}");
    let (pa, pb) = (add(dir.path(), &a), add(dir.path(), &b));
    allow(dir.path(), &pa, &["FAKE_CODEX", "SECRET_A"]);
    allow(dir.path(), &pb, &["FAKE_CODEX"]);

    // The requesting terminal's own value is never used: only names cross the RPC.
    let args = [
        "exec",
        "--project",
        &pa,
        "--pass-env",
        "SECRET_A",
        "--pass-env",
        "FAKE_CODEX",
        "go",
    ];
    let out = command(dir.path(), "env", &args)
        .env("SECRET_A", "client-side-value")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env: serde_json::Value =
        serde_json::from_slice(&fs::read(a.join("env.json")).unwrap()).unwrap();
    assert_eq!(env["SECRET_A"], "marker-a-7f3c");
    assert!(env.get("SECRET_B").is_none() && env.get("UNRELATED_TOKEN").is_none());

    // Another project cannot ask for it; nothing is delegated or run.
    let args = [
        "exec",
        "--project",
        &pb,
        "--pass-env",
        "SECRET_A",
        "--pass-env",
        "FAKE_CODEX",
        "go",
    ];
    let refused = sei(dir.path(), "env", &args);
    assert_eq!(
        refused.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(String::from_utf8_lossy(&refused.stderr).contains("SECRET_A"));
    assert!(refused.stdout.is_empty() && !b.join("env.json").exists());
    let out = sei(
        dir.path(),
        "env",
        &["exec", "--project", &pb, "--pass-env", "FAKE_CODEX", "go"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env: serde_json::Value =
        serde_json::from_slice(&fs::read(b.join("env.json")).unwrap()).unwrap();
    for name in ["SECRET_A", "SECRET_B", "UNRELATED_TOKEN", "SEI_CODEX_BIN"] {
        assert!(env.get(name).is_none(), "{name} reached project B");
    }
    // `SEI_` names are reserved and cannot be approved.
    let reserved = sei(
        dir.path(),
        "edit",
        &["project", "env", &pb, "--allow", "SEI_CODEX_BIN"],
    );
    assert!(!reserved.status.success());

    assert!(
        sei(dir.path(), "edit", &["daemon", "stop"])
            .status
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !daemon_gone(dir.path()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    // No value reached the Space's database, its log or any other file there.
    for path in walk(&dir.path().join("space")) {
        let bytes = fs::read(&path).unwrap_or_default();
        for marker in ["marker-a-7f3c", "marker-b-91d2", "marker-u-55e0"] {
            let found = bytes.windows(marker.len()).any(|w| w == marker.as_bytes());
            assert!(!found, "{marker} in {}", path.display());
        }
    }
}

/// The environment of the daemon serving `space`, as the OS reports it.
fn daemon_environment(space: &Path) -> String {
    let pattern = format!("{} daemon run", space.display());
    let out = Command::new("pgrep")
        .args(["-f", &pattern])
        .output()
        .unwrap();
    let pid = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .expect("a daemon")
        .trim()
        .to_owned();
    match fs::read(format!("/proc/{pid}/environ")) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).replace('\0', "\n"),
        // macOS: `ps -E` appends the environment to the command line.
        Err(_) => {
            let out = Command::new("ps")
                .args(["-E", "-ww", "-o", "command=", "-p", &pid])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
    }
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn reported_changes_are_verified_and_never_guessed() {
    let (dir, repo, project) = space();
    // Dirty before the turn: one file the turn changes again, one it leaves alone.
    fs::write(repo.join("notes.txt"), "draft\n").unwrap();
    fs::write(repo.join("same.txt"), "untouched\n").unwrap();
    let out = sei(
        dir.path(),
        "edit",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "go",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        result["outcome"]["workspace_changes"],
        serde_json::json!(["hello.txt", "notes.txt"])
    );

    // Without git the changes are unknown, not empty.
    let plain = dir.path().join("plain");
    fs::create_dir(&plain).unwrap();
    let folder = add(dir.path(), &plain);
    allow(dir.path(), &folder, &["FAKE_CODEX"]);
    let out = sei(
        dir.path(),
        "edit",
        &[
            "exec",
            "--project",
            &folder,
            "--pass-env",
            "FAKE_CODEX",
            "go",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(result["outcome"]["workspace_changes"].is_null());
    assert!(
        result["outcome"]["workspace_check_error"]
            .as_str()
            .is_some()
    );
}

const SECRET: &str = "SYNTH-MARKER-7f3a9c";

/// After the daemon has exited: the only delegated Session's status, its vendor session's
/// status, and its stream as `(kind, payload, batch end)`, oldest first.
fn session_stream(dir: &Path, nth: i64) -> (String, String, Vec<(String, serde_json::Value, i64)>) {
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    let (agent, status, physical): (String, String, String) = db
        .query_row(
            "SELECT a.id,a.status,p.status FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
             WHERE a.kind='session' ORDER BY a.created_at, a.id LIMIT 1 OFFSET ?",
            [nth],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    let mut query = db
        .prepare("SELECT kind,payload_json,batch_end_stream_seq FROM timeline_events WHERE agent_id=? ORDER BY stream_seq")
        .unwrap();
    let events = query
        .query_map([agent], |r| {
            let payload: String = r.get(1)?;
            Ok((
                r.get(0)?,
                serde_json::from_str(&payload).unwrap(),
                r.get(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    (status, physical, events)
}

/// Collect a child's stderr as it arrives.
fn watch_stderr(child: &mut std::process::Child) -> std::sync::Arc<std::sync::Mutex<String>> {
    use std::io::Read;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let (mut pipe, shared) = (child.stderr.take().unwrap(), seen.clone());
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            shared
                .lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    seen
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: i64) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

#[test]
fn a_streamed_secret_never_reaches_the_terminal_or_the_history() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "SYNTH_SECRET"]);
    let out = command(
        dir.path(),
        "stream",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "--pass-env",
            "SYNTH_SECRET",
            "go",
        ],
    )
    .env("SYNTH_SECRET", SECRET)
    .output()
    .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{stderr}");
    // The live text reached the terminal as it streamed, redacted across frame boundaries.
    assert!(
        stderr.contains("Token: [REDACTED] and a long draft"),
        "{stderr}"
    );
    assert!(!stdout.contains("MARKER") && !stderr.contains("MARKER"));
    let (status, physical, events) = session_stream(dir.path(), 0);
    assert_eq!((status.as_str(), physical.as_str()), ("idle", "closed"));
    let kinds: Vec<&str> = events.iter().map(|e| e.0.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "tool.call",
            "tool.result",
            "message.assistant",
            "execution.observed"
        ]
    );
    for (_, payload, _) in &events {
        assert!(!payload.to_string().contains("MARKER"), "{payload}");
    }
    // The final frame replaced the streamed draft in the history.
    assert_eq!(events[2].1["text"], "Final: [REDACTED].");
    // The large output was stored redacted, under the digest the result cites.
    let sha = events[1].1["blob_sha256"].as_str().unwrap();
    let stored = fs::read(
        dir.path()
            .join("space/blobs")
            .join(&sha[..2])
            .join(&sha[2..4])
            .join(sha),
    )
    .expect("the cited blob is stored");
    assert!(!String::from_utf8_lossy(&stored).contains("MARKER"));
    assert_eq!(
        (
            events[3].1["phase"].as_str(),
            events[3].1["outcome"].as_str()
        ),
        (Some("settled"), Some("succeeded"))
    );
}

#[test]
fn turn_interrupt_preserves_streamed_partial_output_in_timeline_and_diary() {
    let (dir, _repo, project) = space();
    let mut child = command(
        dir.path(),
        "hang",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "migrate",
        ],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let seen = watch_stderr(&mut child);
    wait_for("the live partial output", || {
        seen.lock().unwrap().contains("Applying migration 3")
    });
    // The caller goes away, as on Ctrl-C: the turn is cancelled, and still settled.
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for("the daemon to exit", || daemon_gone(dir.path()));
    let (status, physical, events) = session_stream(dir.path(), 0);
    assert_eq!((status.as_str(), physical.as_str()), ("idle", "closed"));
    let kinds: Vec<&str> = events.iter().map(|e| e.0.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "message.assistant",
            "execution.observed",
            "execution.observed"
        ]
    );
    let (_, partial, partial_end) = &events[0];
    assert_eq!(partial["text"], "Applying migration 3");
    assert_eq!(partial["capture"]["completeness"], "partial");
    // The frozen output and the unfinished command land in one batch; no tool was called.
    let (_, lost, lost_end) = &events[1];
    assert_eq!(partial_end, lost_end);
    assert_eq!(
        (lost["scope"].as_str(), lost["outcome"].as_str()),
        (Some("tool"), Some("unknown"))
    );
    let settled = &events[2].1;
    assert_eq!(
        (settled["phase"].as_str(), settled["outcome"].as_str()),
        (Some("settled"), Some("cancelled"))
    );
    assert_eq!(settled["capture"]["source"], "host");
    // The partial is a root-stream message row, the rows the diary reads.
    let db = rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
    let diary: i64 = db
        .query_row(
            "SELECT count(*) FROM timeline_events WHERE kind='message.assistant' AND subagent_key IS NULL
             AND codec=0 AND schema_version=1 AND json_extract(payload_json,'$.text')='Applying migration 3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(diary, 1);
}

/// A resident daemon started with `env`, so its launching environment is fixed.
fn resident(dir: &Path, log: &Path) {
    let out = command(dir, "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", log)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn turns(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn hanging_exec(dir: &Path, project: &str, log: &Path) -> (std::process::Child, serde_json::Value) {
    let mut child = command(
        dir,
        "hang",
        &[
            "exec",
            "--project",
            project,
            "--pass-env",
            "FAKE_CODEX",
            "--pass-env",
            "FAKE_TURNS_LOG",
            "migrate",
        ],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let seen = watch_stderr(&mut child);
    wait_for("the live partial output", || {
        seen.lock().unwrap().contains("Applying migration 3")
    });
    let pids = fs::read_to_string(log.with_extension("log.pids")).unwrap();
    (child, serde_json::from_str(&pids).unwrap())
}

#[test]
fn worker_crash_leaves_daemon_serving_and_marks_turn_interrupted_without_rerunning_tools() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    resident(dir.path(), &log);
    let (child, pids) = hanging_exec(dir.path(), &project, &log);
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pids["worker"].as_i64().unwrap() as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    // The daemon stops the dead Worker's harness, with the tool it was running, and keeps serving.
    let tool = pids["tool"].as_i64().unwrap();
    wait_for("the orphaned harness and its tool to stop", || !alive(tool));
    let status = sei(dir.path(), "hang", &["daemon", "status"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    // The next turn gets a new Worker.
    let next = sei(
        dir.path(),
        "hang",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "--pass-env",
            "FAKE_TURNS_LOG",
            "fake:edit",
        ],
    );
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    assert!(
        sei(dir.path(), "hang", &["daemon", "stop"])
            .status
            .success()
    );
    wait_for("the daemon to exit", || daemon_gone(dir.path()));
    // The crashed turn ran its tools once and was never rerun.
    assert_eq!(turns(&log), ["hang", "edit"]);
    let (status, physical, events) = session_stream(dir.path(), 0);
    assert_eq!((status.as_str(), physical.as_str()), ("error", "failed"));
    let last = &events.last().unwrap().1;
    assert_eq!(
        (last["phase"].as_str(), last["outcome"].as_str()),
        (Some("observation_lost"), Some("unknown"))
    );
    assert!(last["reason"].as_str().unwrap().contains("Worker exited"));
}

#[test]
fn a_turn_left_running_when_the_daemon_dies_is_settled_on_restart_without_rerunning() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    resident(dir.path(), &log);
    let (child, pids) = hanging_exec(dir.path(), &project, &log);
    let worker = pids["worker"].as_i64().unwrap();
    let ps = Command::new("ps")
        .args(["-o", "ppid=", "-p", &worker.to_string()])
        .output()
        .unwrap();
    let daemon: i32 = String::from_utf8_lossy(&ps.stdout).trim().parse().unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(daemon),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let _ = child.wait_with_output().unwrap();
    // The Worker loses its link, cancels and stops its harness on its own.
    wait_for("the Worker to stop", || !alive(worker));
    wait_for("the harness and its tool to stop", || {
        !alive(pids["tool"].as_i64().unwrap())
    });
    wait_for("the lock to free", || daemon_gone(dir.path()));
    // A new daemon settles the abandoned turn before serving; nothing reruns it.
    let next = command(
        dir.path(),
        "hang",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "--pass-env",
            "FAKE_TURNS_LOG",
            "fake:edit",
        ],
    )
    .env("FAKE_TURNS_LOG", &log)
    .output()
    .unwrap();
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    assert_eq!(turns(&log), ["hang", "edit"]);
    let (status, physical, events) = session_stream(dir.path(), 0);
    assert_eq!((status.as_str(), physical.as_str()), ("error", "failed"));
    let last = &events.last().unwrap().1;
    assert_eq!(last["phase"], "observation_lost");
    assert!(
        last["reason"].as_str().unwrap().contains("daemon stopped"),
        "{last}"
    );
}
