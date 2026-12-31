//! `sei exec` through a real daemon and Worker in a temporary Space, against a fake
//! `codex app-server`, so no vendor account is involved.
// Its stand-ins are scripts.
#![cfg(unix)]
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
    seen(dir);
    let project: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    project["project_id"].as_str().unwrap().to_owned()
}

type Seen = [String; 4];

/// What the stand-ins do when they are really tried out, once for all the tests here. Each Space
/// would come to the same, and only a few of them are about that.
fn evidence() -> &'static Vec<Seen> {
    static ALL: std::sync::OnceLock<Vec<Seen>> = std::sync::OnceLock::new();
    let one = |harness: &'static str| {
        let dir = tempfile::tempdir().unwrap();
        let _ = sei(
            dir.path(),
            "edit",
            &["provider", "check", harness, "--json"],
        );
        let all = {
            let db = rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
            let mut rows = db
                .prepare("SELECT harness,print,missing_json,checked_at FROM harness_checks")
                .unwrap();
            let of = |r: &rusqlite::Row| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]);
            rows.query_map([], of)
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<Seen>>()
        };
        let _ = sei(dir.path(), "edit", &["daemon", "stop"]);
        wait_for("the daemon to go", || daemon_gone(dir.path()));
        all
    };
    ALL.get_or_init(|| {
        let all = ["codex", "claude", "pi", "opencode"].map(|h| std::thread::spawn(move || one(h)));
        all.into_iter()
            .flat_map(|one| one.join().unwrap())
            .collect()
    })
}

fn seen(dir: &Path) {
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    db.busy_timeout(Duration::from_secs(20)).unwrap();
    for one in evidence() {
        let add = "INSERT OR IGNORE INTO harness_checks(harness,print,missing_json,checked_at) VALUES(?,?,?,?)";
        db.execute(add, rusqlite::params_from_iter(one)).unwrap();
    }
}

fn command(dir: &Path, mode: &str, args: &[&str]) -> Command {
    let mut command = Command::new(SEI);
    // Installed like the real ones, where a test needs that.
    let installed = dir.join("vendor/bin/fake-codex.py");
    let codex = Some(installed).filter(|file| file.exists());
    let codex = codex.unwrap_or_else(fake_codex);
    command
        .arg("--home")
        .arg(dir.join("space"))
        .args(args)
        .env("SEI_CODEX_BIN", &codex)
        .env("SEI_CLAUDE_BIN", codex.with_file_name("fake-claude.py"))
        .env("SEI_PI_BIN", codex.with_file_name("fake-pi.py"))
        .env("SEI_OPENCODE_BIN", codex.with_file_name("fake-acp.py"))
        .env("FAKE_CODEX", mode)
        // Session files are written there, and never where the real CLIs keep theirs.
        .env("CODEX_HOME", dir.join("codex"))
        .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
        .env("PI_CODING_AGENT_DIR", dir.join("pi"))
        .env("HOME", dir)
        // Set by the runner of these tests; a job of its own must be isolated.
        .env_remove("CI")
        .env("OPENAI_API_KEY", "sk-must-not-reach-codex");
    // These tests stand in for a person, whoever runs them.
    for agent in [
        "SEI_CLI_RUN",
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CODEX_SANDBOX_NETWORK_DISABLED",
        "CODEX_THREAD_ID",
        "CURSOR_AGENT",
        "GEMINI_CLI",
        "OPENCODE",
        "PI_CODING_AGENT",
    ] {
        command.env_remove(agent);
    }
    command
}

/// What approves the package in this file: what is in it, and who signed it.
fn approval(file: &str) -> Vec<String> {
    let package = sei_control::plugin::open(Path::new(file)).unwrap();
    let key = package.publisher.map(|key| ["--publisher".into(), key]);
    let digest = ["--approve".into(), package.digest];
    (digest.into_iter())
        .chain(key.into_iter().flatten())
        .collect()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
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
            .starts_with("ses_")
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
    // Refused on the spot, so it may be stopped before it has written down the answer.
    let decision = fs::read_to_string(repo.join("decision"));
    assert!(decision.map_or(true, |d| d == "decline"));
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
    let deadline = Instant::now() + Duration::from_secs(60);
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
        assert!(
            Instant::now() < deadline,
            "a harness descendant outlived the cancelled turn"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let deadline = Instant::now() + Duration::from_secs(60);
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
    let why = String::from_utf8_lossy(&reserved.stderr);
    assert!(
        !reserved.status.success() && why.contains("starts with SEI_"),
        "{why}"
    );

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
    environment_of(&pid)
}

fn environment_of(pid: &str) -> String {
    match fs::read(format!("/proc/{pid}/environ")) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).replace('\0', "\n"),
        // macOS: `ps -E` appends the environment to the command line.
        Err(_) => {
            let out = Command::new("ps")
                .args(["-E", "-ww", "-o", "command=", "-p", pid])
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
    // A plain folder stays one, and its Session goes on after everything has exited.
    let session = result["session"]["session_id"].as_str().unwrap();
    let out = command(
        dir.path(),
        "edit",
        &["-p", "-r", session, "--pass-env", "FAKE_CODEX", "again"],
    )
    .current_dir(&plain)
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!plain.join(".git").exists());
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
        .prepare("SELECT kind,payload_json,batch_end_stream_seq FROM timeline_events WHERE agent_id='agt_'||substr(?,5) ORDER BY stream_seq")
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
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: i64) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

#[test]
fn a_variable_the_daemon_does_not_have_stops_the_prompt_instead_of_going_missing() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_TURNS_LOG", "SYNTH_SECRET"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let exec = |name: &str| {
        let args = [
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_TURNS_LOG",
        ];
        command(dir.path(), "edit", &args)
            .args(["--pass-env", name, "go"])
            .env("SYNTH_SECRET", SECRET)
            .output()
            .unwrap()
    };
    let out = exec("SYNTH_SECRET");
    assert_eq!(out.status.code(), Some(1));
    let said = text(&out.stderr);
    assert!(said.contains("started without SYNTH_SECRET"), "{said}");
    assert!(turns(&log).is_empty());
    assert!(said.contains("the prompt was not sent"), "{said}");
    let (_, _, events) = session_stream(dir.path(), 0);
    assert_eq!(events.last().unwrap().1["outcome"], "not_run");
    assert!(exec("FAKE_TURNS_LOG").status.success());
}

#[test]
fn a_command_that_ends_leaves_no_daemon_for_the_next_one_to_catch() {
    let (dir, ..) = space();
    for _ in 0..20 {
        assert!(sei(dir.path(), "edit", &["agents"]).status.success());
        let out = sei(dir.path(), "edit", &["daemon", "status"]);
        assert_eq!(text(&out.stdout), "Sei daemon is not running.\n");
    }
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
            &format!("go; the key is {SECRET}"),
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
            "message.user",
            "tool.call",
            "tool.result",
            "message.assistant",
            "native.confirmed",
            "execution.observed"
        ]
    );
    for (_, payload, _) in &events {
        assert!(!payload.to_string().contains("MARKER"), "{payload}");
    }
    // The prompt is redacted as a whole before its title, history row or receipt is written.
    assert_eq!(events[0].1["text"], "go; the key is [REDACTED]");
    // Nothing was redacted after the fact: the raw bytes of the database and its WAL never
    // held the value, in the title, the receipt, the workspace or the history.
    for file in ["sei.db", "sei.db-wal"] {
        let bytes = fs::read(dir.path().join("space").join(file)).unwrap_or_default();
        assert!(!bytes.windows(6).any(|w| w == b"MARKER"), "{file}");
    }
    // The final frame replaced the streamed draft in the history.
    assert_eq!(events[3].1["text"], "Final: [REDACTED].");
    // The large output was stored redacted, under the digest the result cites.
    let sha = events[2].1["blob_sha256"].as_str().unwrap();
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
            events[5].1["phase"].as_str(),
            events[5].1["outcome"].as_str()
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
            "message.user",
            "message.assistant",
            "execution.observed",
            "execution.observed"
        ]
    );
    let (_, partial, partial_end) = &events[1];
    assert_eq!(partial["text"], "Applying migration 3");
    assert_eq!(partial["capture"]["completeness"], "partial");
    // The frozen output and the unfinished command land in one batch; no tool was called.
    let (_, lost, lost_end) = &events[2];
    assert_eq!(partial_end, lost_end);
    assert_eq!(
        (lost["scope"].as_str(), lost["outcome"].as_str()),
        (Some("tool"), Some("unknown"))
    );
    let settled = &events[3].1;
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
/// Stops the resident daemon when the test ends, passed or not, so none outlives its Space.
struct Resident(PathBuf);

impl Drop for Resident {
    fn drop(&mut self) {
        let _ = sei(&self.0, "hang", &["daemon", "stop"]);
        // The command returns while the daemon still holds the Space.
        let start = Instant::now();
        while !daemon_gone(&self.0) && start.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[must_use]
fn resident(dir: &Path, log: &Path) -> Resident {
    let out = command(dir, "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", log)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Resident(dir.to_owned())
}

/// The daemon reads its settings when it starts.
fn configure(dir: &Path, log: &Path, up: Resident, config: &str) -> Resident {
    drop(up);
    fs::write(dir.join("space/config.toml"), config).unwrap();
    resident(dir, log)
}

fn turns(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn daemon_of(worker: i64) -> nix::unistd::Pid {
    let ps = Command::new("ps")
        .args(["-o", "ppid=", "-p", &worker.to_string()])
        .output()
        .unwrap();
    let daemon: i32 = String::from_utf8_lossy(&ps.stdout).trim().parse().unwrap();
    assert!(daemon > 1, "its daemon still runs");
    nix::unistd::Pid::from_raw(daemon)
}

/// End the daemon that started this Worker, without giving it time for anything.
fn kill_daemon(worker: i64) {
    let kill = nix::sys::signal::Signal::SIGKILL;
    nix::sys::signal::kill(daemon_of(worker), kill).unwrap();
}

/// The client goes and then the daemon, before that can notice. Alone, a client would start the
/// next daemon.
fn kill_daemon_and_client(worker: i64, mut client: std::process::Child) {
    use nix::sys::signal::{Signal, kill};
    let daemon = daemon_of(worker);
    kill(daemon, Signal::SIGSTOP).unwrap();
    client.kill().and_then(|()| client.wait()).unwrap();
    // The system already hangs up on a stopped daemon that this client had started.
    let _ = kill(daemon, Signal::SIGKILL);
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
    let _daemon = resident(dir.path(), &log);
    let (child, pids) = hanging_exec(dir.path(), &project, &log);
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pids["worker"].as_i64().unwrap() as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    // The dead Worker's harness stops with the tool it was running; the daemon keeps serving.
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
    let out = command(dir.path(), "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", &log)
        .env("SEI_ORPHAN_SECS", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let _daemon = Resident(dir.path().to_owned());
    let (child, pids) = hanging_exec(dir.path(), &project, &log);
    let worker = pids["worker"].as_i64().unwrap();
    kill_daemon_and_client(worker, child);
    // No daemon comes in time, so the Worker cancels and stops its harness on its own.
    wait_for("the Worker to stop", || !alive(worker));
    wait_for("the harness and its tool to stop", || {
        !alive(pids["codex"].as_i64().unwrap()) && !alive(pids["tool"].as_i64().unwrap())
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

fn watch_stdout(child: &mut std::process::Child) -> std::sync::Arc<std::sync::Mutex<String>> {
    use std::io::Read;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let (mut pipe, shared) = (child.stdout.take().unwrap(), seen.clone());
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

/// Every thread action and prompt the fake Codex received, in order.
fn sent(log: &Path) -> Vec<String> {
    turns(&log.with_extension("log.sent"))
}

fn live(dir: &Path, session: &str) -> bool {
    let out = sei(dir, "hang", &["agents", "--json"]);
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    list.as_array()
        .unwrap()
        .iter()
        .any(|s| s["session_id"] == session && s["live"] == true)
}

#[test]
fn background_work_outlives_its_terminal_and_any_client_can_follow_detach_and_stop_it() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
    // The first terminal returns once the work is durably accepted, and is gone.
    let mut args = vec!["--bg", "--project", &project];
    args.extend(pass);
    args.push("migrate the db");
    let out = sei(dir.path(), "hang", &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let session = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    assert!(session.starts_with("ses_"), "{session}");
    wait_for("the turn to start", || turns(&log).len() == 1);
    // Two clients follow at once; each joins the live text from its snapshot.
    let follower = || {
        let mut child = command(dir.path(), "hang", &["attach", &session])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let seen = watch_stdout(&mut child);
        (child, seen)
    };
    let (mut first, first_seen) = follower();
    let (second, second_seen) = follower();
    for seen in [&first_seen, &second_seen] {
        wait_for("a follower to catch up", || {
            let seen = seen.lock().unwrap();
            seen.contains("> migrate the db") && seen.contains("Applying migration 3")
        });
    }
    // The live text was shown once, though both history and the live stream carry the turn.
    assert_eq!(
        second_seen
            .lock()
            .unwrap()
            .matches("Applying migration 3")
            .count(),
        1
    );
    // One client detaches; the turn goes on. A cancelled fake turn settles well within this.
    first.kill().unwrap();
    first.wait().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(live(dir.path(), &session));
    assert!(
        !second_seen.lock().unwrap().contains("[turn"),
        "{}",
        second_seen.lock().unwrap()
    );
    // A name never stops work, even a unique one.
    let out = sei(dir.path(), "hang", &["stop", "migrate the db"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(live(dir.path(), &session));
    // The full ID stops exactly this turn, and the remaining follower sees it settle.
    let out = sei(dir.path(), "hang", &["stop", &session]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stopped: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stopped["stopped"], true);
    let out = second.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(
        second_seen.lock().unwrap().contains("[turn cancelled"),
        "{}",
        second_seen.lock().unwrap()
    );
    // `logs` prints the history once without following: the prompt, the partial, the end.
    let out = sei(dir.path(), "hang", &["logs", &session]);
    let logs = String::from_utf8(out.stdout).unwrap();
    for line in [
        "> migrate the db",
        "Applying migration 3",
        "[turn cancelled",
    ] {
        assert_eq!(logs.matches(line).count(), 1, "{logs}");
    }
    assert_eq!(turns(&log).len(), 1, "the turn ran once");
    assert!(!live(dir.path(), &session));
}

/// `sei stop`, which also releases a loaded process that has no turn.
fn run_stop(dir: &Path, session: &str) -> serde_json::Value {
    let out = sei(dir, "hang", &["stop", session]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn resume_sends_its_prompt_once_and_never_after_the_vendor_refuses() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
    let run = |cwd: &Path, args: &[&str]| {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(pass);
        command(dir.path(), "hang", &all)
            .current_dir(cwd)
            .output()
            .unwrap()
    };
    // A first turn from the project directory, as plain text for a pipe.
    let out = run(&repo, &["-p", "--project", &project, "fake:edit first"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // `-c` from the same directory continues that Session; a script gets one JSON object.
    let out = run(
        &repo,
        &["-c", "-p", "--output-format", "json", "fake:edit second"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let second: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let session = second["session"]["session_id"].as_str().unwrap().to_owned();
    assert_eq!(second["outcome"]["end"]["status"], "completed");
    assert_eq!(
        sent(&log),
        ["start", "prompt:fake:edit first", "prompt:fake:edit second"]
    );
    // Another directory has nothing to continue; nothing is sent.
    let out = run(dir.path(), &["-c", "-p", "fake:edit stray"]);
    assert_eq!(out.status.code(), Some(2));
    // The same key retried returns the original turn; the prompt is sent once.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut link = sei_link::local::connect(&dir.path().join("space"), false, None)
            .await
            .unwrap()
            .unwrap();
        let params = serde_json::json!({ "target": session, "prompt": "fake:edit third",
            "pass_env": ["FAKE_CODEX", "FAKE_TURNS_LOG"] });
        for fresh in [true, false] {
            let result = link
                .call_keyed("session.resume", params.clone(), Some("retry-1".into()))
                .await
                .unwrap();
            assert_eq!(result["session"]["fresh"], fresh);
        }
    });
    assert_eq!(
        sent(&log)
            .iter()
            .filter(|s| *s == "prompt:fake:edit third")
            .count(),
        1
    );
    // Once its process is gone, the thread has to be resumed. The vendor refuses: the prompt
    // is never sent and the history says why.
    let out = run_stop(dir.path(), &session);
    assert_eq!(out["stopped"], false);
    fs::write(log.with_extension("log.refuse"), "").unwrap();
    let out = run(&repo, &["-p", "-r", &session, "fake:edit fourth"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log_now = sent(&log);
    assert_eq!(
        log_now.last().map(String::as_str),
        Some("resume-refused:t1")
    );
    assert!(!log_now.iter().any(|s| s.contains("fourth")));
    let (status, _, events) = session_stream(dir.path(), 0);
    let tail: Vec<_> = events.iter().rev().take(2).collect();
    assert_eq!(
        (tail[1].0.as_str(), tail[1].1["text"].as_str()),
        ("message.user", Some("fake:edit fourth"))
    );
    assert_eq!(tail[0].1["outcome"], "not_run");
    assert!(
        tail[0].1["reason"]
            .as_str()
            .unwrap()
            .contains("prompt was not sent"),
        "{}",
        tail[0].1
    );
    assert_eq!(status, "error");
    // Two Sessions share a name: resuming by it picks neither.
    fs::remove_file(log.with_extension("log.refuse")).unwrap();
    for _ in 0..2 {
        let out = run(&repo, &["-p", "--project", &project, "fake:edit twin"]);
        assert!(out.status.success());
    }
    let before = sent(&log).len();
    let out = run(&repo, &["-p", "-r", "fake:edit twin", "fake:edit which"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("several Sessions"));
    assert_eq!(sent(&log).len(), before);
}

/// Decode a subscription cursor, change it with `edit`, and encode it again.
fn tamper(cursor: &str, edit: impl FnOnce(&mut serde_json::Value)) -> String {
    let hex = cursor.strip_prefix("c1.").unwrap();
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    edit(&mut value);
    let json = serde_json::to_vec(&value).unwrap();
    format!(
        "c1.{}",
        json.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

#[test]
fn stream_subscribe_validates_cursor_and_skips_stale_ephemeral_deltas() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let daemon = resident(dir.path(), &log);
    let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
    let run = |args: &[&str]| {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(pass);
        let out = command(dir.path(), "hang", &all)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    let first = run(&[
        "-p",
        "--output-format",
        "json",
        "--project",
        &project,
        "fake:edit one",
    ]);
    let first: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    let session = first["session"]["session_id"].as_str().unwrap().to_owned();
    let other = run(&[
        "-p",
        "--output-format",
        "json",
        "--project",
        &project,
        "fake:edit other",
    ]);
    let other: serde_json::Value = serde_json::from_slice(&other.stdout).unwrap();
    let other = other["session"]["session_id"].as_str().unwrap().to_owned();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let home = dir.path().join("space");
    // Collect one subscription: committed events and the caught-up cursor, or its error.
    let subscribe = |target: &str, cursor: Option<&str>| {
        runtime.block_on(async {
            let mut link = sei_link::local::connect(&home, false, None)
                .await
                .unwrap()
                .unwrap();
            let (mut events, mut deltas, mut caught_up) = (Vec::new(), 0, None);
            let result = link
                .call_streaming(
                    "session.attach",
                    serde_json::json!({ "target": target, "cursor": cursor, "follow": true }),
                    None,
                    |topic, data| match topic {
                        "agent.event" => events.push(data["event"].clone()),
                        "agent.delta" => deltas += 1,
                        "stream.caught_up" => {
                            caught_up = data["cursor"].as_str().map(str::to_owned)
                        }
                        _ => {}
                    },
                )
                .await;
            result.map(|_| (events, deltas, caught_up.unwrap()))
        })
    };
    let (snapshot, deltas, cursor) = subscribe(&session, None).unwrap();
    let kinds: Vec<_> = snapshot
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds.first(), Some(&"message.user"));
    assert_eq!(kinds.last(), Some(&"execution.observed"));
    // No turn is running: a settled Session has no live text to send.
    assert_eq!(deltas, 0);
    // The same cursor resumes exactly where it was: nothing repeats.
    let (again, _, same) = subscribe(&session, Some(&cursor)).unwrap();
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(same, cursor);
    // After another turn, the cursor yields precisely the new batches, in order.
    run(&["-p", "-r", &session, "fake:edit two"]);
    let whole = loop {
        let (whole, _, _) = subscribe(&session, None).unwrap();
        if whole.len() >= snapshot.len() + 50 {
            break whole;
        }
        run(&["-p", "-r", &session, "fake:edit more"]);
    };
    let (after, _, newer) = subscribe(&session, Some(&cursor)).unwrap();
    assert_eq!(after, whole[snapshot.len()..]);
    let last_seen = snapshot.last().unwrap()["stream_seq"].as_i64().unwrap();
    let seqs: Vec<i64> = after
        .iter()
        .map(|e| e["stream_seq"].as_i64().unwrap())
        .collect();
    assert_eq!(
        seqs,
        ((last_seen + 1)..=*seqs.last().unwrap()).collect::<Vec<_>>()
    );
    assert_eq!(after[0]["payload_json"]["text"], "fake:edit two");
    assert_ne!(newer, cursor);
    // A cursor issued for another view needs a fresh snapshot: another Session, another
    // position, another path, or no cursor this daemon could have issued.
    let resync = |target: &str, cursor: &str| match subscribe(target, Some(cursor)) {
        Err(sei_link::local::LinkError::Refused(e)) => {
            assert_eq!(e.code, sei_types::error::ErrorCode::ResyncRequired)
        }
        other => panic!("expected a resync, got {:?}", other.map(|r| r.2)),
    };
    resync(&other, &cursor);
    resync(
        &session,
        &tamper(&cursor, |c| {
            c["seq"] = serde_json::json!(c["seq"].as_i64().unwrap() - 1)
        }),
    );
    resync(
        &session,
        &tamper(&cursor, |c| c["path_version"] = serde_json::json!(7)),
    );
    resync(&session, "c1.zz");
    resync(&session, "after_seq=3");

    // An unrelated restart keeps the cursor; each change below, made while no daemon runs,
    // ends every view issued before it and leaves a fresh snapshot readable.
    drop(daemon);
    let daemon = resident(dir.path(), &log);
    let (_, _, before) = subscribe(&session, Some(&newer)).unwrap();
    drop(daemon);
    // A purge keeps the event's id and place, so only the history version tells.
    let secret = snapshot[0]["id"].as_str().unwrap();
    purge(&home, &session, secret);
    let daemon = resident(dir.path(), &log);
    resync(&session, &before);
    let (after_purge, _, purged) = subscribe(&session, None).unwrap();
    assert_eq!(after_purge[0]["id"], secret);
    assert!(
        !serde_json::to_string(&after_purge)
            .unwrap()
            .contains("fake:edit one")
    );
    drop(daemon);
    // Switching to another path and back leaves the same head under a later path version.
    {
        let db = rusqlite::Connection::open(home.join("sei.db")).unwrap();
        let head: i64 = db
            .query_row(
                "SELECT head_segment_id FROM agents WHERE id='agt_'||substr(?,5)",
                [&session],
                |r| r.get(0),
            )
            .unwrap();
        db.execute_batch(
            "INSERT INTO segments(segment_uuid,created_at) VALUES('side','now');
             INSERT INTO segment_paths SELECT segment_id,segment_id,NULL FROM segments WHERE segment_uuid='side';",
        )
        .unwrap();
        let side: i64 = db
            .query_row(
                "SELECT segment_id FROM segments WHERE segment_uuid='side'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for to in [side, head] {
            db.execute(
                "UPDATE agents SET head_segment_id=?,path_version=path_version+1 WHERE id='agt_'||substr(?,5)",
                (to, &session),
            )
            .unwrap();
        }
    }
    let daemon = resident(dir.path(), &log);
    resync(&session, &purged);
    let (_, _, switched) = subscribe(&session, None).unwrap();
    drop(daemon);
    // A restored backup starts a new generation.
    edit(
        &home,
        "UPDATE space_state SET space_generation=space_generation+1 WHERE ?<>''",
        &session,
    );
    let _daemon = resident(dir.path(), &log);
    resync(&session, &switched);
    subscribe(&session, None).unwrap();
}

/// Change a Space's database directly while its daemon is stopped.
fn edit(home: &Path, sql: &str, param: &str) {
    let db = rusqlite::Connection::open(home.join("sei.db")).unwrap();
    assert_eq!(db.execute(sql, [param]).unwrap(), 1);
}

/// Permanently erase one event as an Owner device holding an explicit grant.
fn purge(home: &Path, session: &str, event: &str) {
    use sei_store::{PurgeStore, sqlite::StorePool};
    use sei_types::id::SessionId;
    use sei_types::store::StoreCaller;
    let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let session: SessionId = session.parse().unwrap();
    let grants =
        serde_json::json!([{"permission":"history.purge","target":{"agent":session.agent()}}]);
    edit(
        home,
        &format!(
            "INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
             SELECT '{device}',primary_host_id,'owner','phone','ios','key','owner',?,'local_approval','now' FROM space_state WHERE true
             ON CONFLICT DO UPDATE SET label=excluded.label"
        ),
        &grants.to_string(),
    );
    let store = StorePool::open(home).unwrap();
    let caller = StoreCaller::Device {
        id: device.parse().unwrap(),
        member_id: "owner".into(),
    };
    let target = sei_types::store::PurgeTarget::Event {
        agent: session.agent(),
        event: event.parse().unwrap(),
    };
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let review = store.purge_preview(&caller, &target).await.unwrap();
            let request = sei_types::store::PurgeRequest {
                target,
                idempotency_key: format!("erase-{event}"),
                confirmed_scope_sha256: review.scope_sha256,
                grant: None,
                vendor_copies: false,
            };
            store.purge(&caller, &request).await.unwrap();
        });
}

#[test]
fn a_subscriber_that_falls_behind_loses_no_fact_and_sees_none_twice() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let out = sei(
        dir.path(),
        "hang",
        &[
            "--bg",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "--pass-env",
            "FAKE_TURNS_LOG",
            "fake:flood",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let session = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let home = dir.path().join("space");
    let go = log.with_extension("log.go");
    let follow = |stall: bool| {
        runtime.block_on(async {
            let mut link = sei_link::local::connect(&home, false, None)
                .await
                .unwrap()
                .unwrap();
            let mut events = Vec::new();
            let result = link
                .call_streaming(
                    "session.attach",
                    serde_json::json!({ "target": session, "follow": true }),
                    None,
                    |topic, data| match topic {
                        // Stop reading while the turn commits far more than the backlog.
                        "stream.caught_up" if stall && !go.exists() => {
                            fs::write(&go, "").unwrap();
                            wait_for("the flood to settle", || !live(dir.path(), &session));
                        }
                        "agent.event" => {
                            events.push(data["event"]["id"].as_str().unwrap().to_owned())
                        }
                        _ => {}
                    },
                )
                .await;
            (result, events)
        })
    };
    let (result, behind) = follow(true);
    result.unwrap();
    let unique: std::collections::HashSet<_> = behind.iter().collect();
    assert_eq!(unique.len(), behind.len());
    // The prompt, 700 calls and results, the message, the vendor's receipt and the settlement.
    assert_eq!(behind.len(), 1 + 1400 + 1 + 2);
    // It saw what somebody sees who asks only now, in the same order.
    let (result, snapshot) = follow(false);
    result.unwrap();
    assert_eq!(behind, snapshot);
}

#[test]
fn a_subscriber_that_falls_behind_gets_the_live_text_anew() {
    use sei_link::live::{Applied, LiveView};
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let args = [&["--bg", "--project", &project][..], &PASS, &["fake:gush"]].concat();
    let out = sei(dir.path(), "hang", &args);
    let session = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let home = dir.path().join("space");
    let (mut view, mut said, mut stalled) = (LiveView::default(), String::new(), false);
    let (mut anew, mut last) = (0, String::new());
    runtime.block_on(async {
        let link = sei_link::local::connect(&home, false, None).await;
        let mut link = link.unwrap().unwrap();
        let params = serde_json::json!({ "target": session, "follow": true });
        let following = link.call_streaming("session.attach", params, None, |topic, data| {
            if topic == "agent.event" && data["event"]["kind"] == "message.assistant" {
                last = data["event"]["payload_json"]["text"].to_string();
            }
            if topic == "stream.caught_up" && !std::mem::replace(&mut stalled, true) {
                fs::write(log.with_extension("log.go"), "").unwrap();
                wait_for("all of it", || log.with_extension("log.sent").exists());
                std::thread::sleep(Duration::from_secs(1));
            }
            if topic != "agent.delta" {
                return;
            }
            let block = data["block"].as_str().unwrap();
            let revision = data["revision"].as_u64().unwrap();
            let text = data["text"].as_str().unwrap();
            let applied = if data["snapshot"] == true {
                anew += 1;
                view.snapshot(block, revision, text)
            } else {
                let offset = data["offset"].as_u64().unwrap() as usize;
                view.delta(block, revision, offset, text)
            };
            match applied {
                Applied::Append(more) => said.push_str(&more),
                Applied::Replace(all) => said = all,
                Applied::Ignored => {}
                Applied::Gap => panic!("text is missing"),
            }
            if said.ends_with("The end.") {
                fs::write(log.with_extension("log.seen"), "").unwrap();
            }
        });
        let following = tokio::time::timeout(Duration::from_secs(30), following);
        following.await.expect("the text never came").unwrap();
    });
    assert!(anew > 0, "it never fell behind");
    assert!(said.starts_with("The start. 0123") && said.len() == 19 + 3_000_000);
    assert_eq!(last, "\"Never mind.\"");
}

#[test]
fn each_turn_leaves_a_checkpoint_the_owner_can_roll_back_to_and_undo() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    // Already present before the first turn; every edit turn appends a line to it.
    fs::write(repo.join("notes.txt"), "start\n").unwrap();
    let json = |out: Output| -> serde_json::Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let turn = |args: &[&str]| {
        let mut all = vec!["-p", "--output-format", "json"];
        all.extend(args);
        all.extend(["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"]);
        json(
            command(dir.path(), "hang", &all)
                .current_dir(&repo)
                .output()
                .unwrap(),
        )
    };
    let first = turn(&["--project", &project, "fake:edit one"]);
    let session = first["session"]["session_id"].as_str().unwrap().to_owned();
    let workspace = first["workspace_id"].as_str().unwrap().to_owned();
    turn(&["-r", &session, "fake:edit two"]);
    assert_eq!(
        fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "start\nmore\nmore\n"
    );

    let list = json(sei(dir.path(), "hang", &["checkpoint", "list", &workspace]));
    let kinds: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["baseline", "turn_end", "turn_end"]);
    let after_one = list[1]["id"].as_str().unwrap();
    let between = serde_json::json!({ "from": list[0]["id"], "to": after_one });
    for (catalog, part) in [
        ("https://sei.dev/a2ui/catalogs/v1/catalog.json", "\"Diff\""),
        (
            "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json",
            "```diff",
        ),
    ] {
        let shown = agui::panel(dir.path(), catalog, between.clone());
        assert_eq!(shown["content"]["sei"]["summary"], "Changes in 2 files");
        let shown = shown["content"]["a2ui_operations"].to_string();
        assert!(shown.contains(part), "{shown}");
        assert!(
            shown.contains("+more") && !shown.contains("+start"),
            "{shown}"
        );
    }
    // Up to now, without what the project keeps secret, and not without end.
    let notes = repo.join("notes.txt");
    let kept = fs::read_to_string(&notes).unwrap();
    let secret = log.to_str().unwrap();
    let long = "a long line\n".repeat(40_000);
    fs::write(&notes, format!("{kept}{secret}\n{long}")).unwrap();
    let catalog = "https://sei.dev/a2ui/catalogs/v1/catalog.json";
    let since = serde_json::json!({ "from": list[2]["id"] });
    let shown = agui::panel(dir.path(), catalog, since)["content"]["a2ui_operations"].to_string();
    assert!(shown.contains("+a long line") && !shown.contains(secret));
    assert!(
        shown.contains("\"truncated\":true") && shown.len() < 400_000,
        "{}",
        shown.len()
    );
    fs::write(&notes, kept).unwrap();

    let back = json(sei(
        dir.path(),
        "hang",
        &["checkpoint", "rollback", after_one],
    ));
    assert_eq!(back["mode"], "in_place", "{back}");
    assert_eq!(
        fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "start\nmore\n"
    );
    let undo = json(sei(
        dir.path(),
        "hang",
        &[
            "checkpoint",
            "rollback",
            back["protection_checkpoint_id"].as_str().unwrap(),
        ],
    ));
    assert_eq!(undo["mode"], "in_place", "{undo}");
    assert_eq!(
        fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "start\nmore\nmore\n"
    );

    // While a turn runs in the checkout, a rollback is refused and changes nothing.
    let (mut running, _) = hanging_exec(dir.path(), &project, &log);
    let list = json(sei(dir.path(), "hang", &["checkpoint", "list", &workspace]));
    let base = list[0]["id"].as_str().unwrap();
    let refused = sei(dir.path(), "hang", &["checkpoint", "rollback", base]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("another session"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.join("notes.txt")).unwrap(),
        "start\nmore\nmore\n"
    );
    running.kill().unwrap();
    running.wait().unwrap();
}

#[test]
fn services_stop_when_their_daemon_is_killed_even_after_their_leader_left() {
    let (dir, repo, project) = space();
    let marker = format!("sleep 37{}", std::process::id() % 1000);
    fs::write(
        repo.join("sei.json"),
        // The shell that leads the group exits at once and leaves the server behind.
        format!(r#"{{"services": [{{"name": "web", "cmd": "{marker} & exit 0"}}]}}"#),
    )
    .unwrap();
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let json = |out: Output| -> serde_json::Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let first = json(sei(dir.path(), "hang", &["workspace", "new", &project]));
    let ws = first["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut approve = command(dir.path(), "hang", &["workspace", "approve-hooks", &ws])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    std::io::Write::write_all(approve.stdin.as_mut().unwrap(), b"y\n").unwrap();
    assert!(approve.wait().unwrap().success());
    let second = json(sei(dir.path(), "hang", &["workspace", "new", &project]));
    assert_eq!(second["hooks"]["services"][0], "web", "{second}");
    let service = || {
        !Command::new("pgrep")
            .args(["-f", &marker])
            .output()
            .unwrap()
            .stdout
            .is_empty()
    };
    wait_for("the service to start", service);

    // The daemon dies without stopping anything.
    let space_home = dir.path().join("space").canonicalize().unwrap();
    let pid = Command::new("pgrep")
        .args(["-f", &format!("{} daemon run", space_home.display())])
        .output()
        .unwrap();
    let pid: i32 = String::from_utf8_lossy(&pid.stdout)
        .lines()
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    wait_for("the lock to free", || daemon_gone(dir.path()));
    wait_for("the orphaned service to stop", || !service());
}

/// Run one verified turn; returns the output, the JSON result and the turns Codex was sent.
fn verified(
    dir: &Path,
    project: &str,
    prompt: &str,
    check: &str,
    extra: &[&str],
) -> (Output, serde_json::Value, Vec<String>) {
    let log = dir.join(format!("turns-{}.log", fs::read_dir(dir).unwrap().count()));
    let mut args = vec!["exec", "--project", project, "--verify", check];
    for name in ["FAKE_CODEX", "FAKE_TURNS_LOG", "SYNTH_SECRET"] {
        args.extend(["--pass-env", name]);
    }
    args.extend(extra);
    args.push(prompt);
    let out = command(dir, "edit", &args)
        .env("FAKE_TURNS_LOG", &log)
        .env("SYNTH_SECRET", SECRET)
        .output()
        .unwrap();
    let result = serde_json::from_slice(&out.stdout).unwrap_or_default();
    (out, result, sent(&log))
}

#[test]
fn exec_verify_repairs_on_failure_and_stops_at_repair_attempts_budget() {
    let (dir, repo, project) = space();
    allow(
        dir.path(),
        &project,
        &["FAKE_CODEX", "FAKE_TURNS_LOG", "SYNTH_SECRET"],
    );
    let prompts = |sent: &[String]| sent.iter().filter(|s| s.starts_with("prompt:")).count();
    let restart = || {
        let _ = fs::remove_file(repo.join("answer.txt"));
    };

    // Checking only is the default: a failure is reported once and nothing is repaired.
    let wants = |n: u8| format!("cat ../leak >&2; env > ../env; test $(cat answer.txt) = {n}");
    fs::write(dir.path().join("leak"), format!("saw {SECRET} here\n")).unwrap();
    let (out, result, sent) = verified(dir.path(), &project, "fake:count", &wants(2), &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("not verified (failed)"), "{stderr}");
    assert_eq!(prompts(&sent), 1);
    assert_eq!(result["outcome"]["end"]["status"], "completed");
    let check = &result["verification"];
    assert_eq!(
        (&check["status"], &check["repairs"]),
        (&"failed".into(), &0.into())
    );
    // The check runs without the harness's credentials, and what it prints is redacted.
    let env = fs::read_to_string(dir.path().join("env")).unwrap();
    assert!(
        !env.contains("SYNTH_SECRET") && !env.contains("sk-must-not"),
        "{env}"
    );
    assert!(
        check["runs"][0]["output"]
            .as_str()
            .unwrap()
            .contains("saw [REDACTED]")
    );
    assert!(!stderr.contains("MARKER"));

    // The second repair makes the original check pass.
    restart();
    let (out, result, sent) = verified(
        dir.path(),
        &project,
        "fake:count",
        &wants(3),
        &["--repair-attempts", "3"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(prompts(&sent), 3);
    // The repairs go to the same process, so nothing had to be resumed.
    assert_eq!(sent.iter().filter(|s| *s == "resume:t1").count(), 0);
    assert!(sent.iter().all(|s| !s.contains("MARKER")), "{sent:?}");
    let runs = result["verification"]["runs"].as_array().unwrap();
    let statuses: Vec<_> = runs.iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["failed", "failed", "passed"]);
    // Every run is a separate fact about its own candidate, against one start and one check.
    let (_, _, events) = session_stream(dir.path(), 1);
    let facts: Vec<_> = events
        .iter()
        .map(|e| &e.1)
        .filter(|p| p["scope"] == "verification")
        .collect();
    assert_eq!(facts.len(), 3);
    let distinct = |f: &dyn Fn(usize) -> String| {
        (0..3)
            .map(f)
            .collect::<std::collections::HashSet<_>>()
            .len()
    };
    assert_eq!(distinct(&|i| facts[i]["candidate_revision"].to_string()), 3);
    assert_eq!(distinct(&|i| facts[i]["check_id"].to_string()), 1);
    let start = |i: usize| facts[i]["content_blocks"][0]["start_revision"].to_string();
    assert_eq!(distinct(&start), 1);
    assert!(start(0).contains("cpk_"));
    assert_eq!(facts[2]["outcome"], "succeeded");
    assert_eq!(facts[0]["capture"]["source"], "verifier");

    // The limit stops it, with the last failure as the result.
    restart();
    let (out, result, sent) = verified(
        dir.path(),
        &project,
        "fake:count",
        &wants(9),
        &["--repair-attempts", "2"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(prompts(&sent), 3);
    assert_eq!(result["verification"]["repairs"], 2);
    assert_eq!(result["verification"]["status"], "failed");

    // A limit without a check, or above three, is a usage error.
    for args in [
        &["--repair-attempts", "1"][..],
        &["--verify", "true", "--repair-attempts", "4"],
    ] {
        let mut all = vec!["exec", "--project", &project];
        all.extend(args);
        all.push("x");
        assert_eq!(sei(dir.path(), "edit", &all).status.code(), Some(2));
    }
    assert!(daemon_gone(dir.path()));
}

#[test]
fn a_changed_check_or_a_withdrawn_approval_never_passes_or_repairs() {
    let (dir, repo, project) = space();
    let names = ["FAKE_CODEX", "FAKE_TURNS_LOG", "SYNTH_SECRET"];
    allow(dir.path(), &project, &names);
    fs::create_dir(repo.join("tests")).unwrap();
    let strict = repo.join("tests/strict.sh");
    fs::write(&strict, "exit 1\n").unwrap();
    let two = &["--repair-attempts", "2"];

    // Deleting an existing test would make this check pass; it is not run at all.
    let check = "test ! -e tests/strict.sh && touch ../passed";
    let (out, result, sent) = verified(dir.path(), &project, "fake:cheat", check, two);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(result["verification"]["status"], "unverified");
    assert_eq!(
        result["verification"]["runs"][0]["changed_files"][0],
        "tests/strict.sh"
    );
    assert!(!dir.path().join("passed").exists());
    assert_eq!(sent.iter().filter(|s| s.starts_with("prompt:")).count(), 1);

    // A command that cannot run says nothing about the code.
    let (_, result, sent) = verified(dir.path(), &project, "fake:count", "no-such-tool", two);
    assert_eq!(result["verification"]["status"], "unverified");
    assert_eq!(sent.iter().filter(|s| s.starts_with("prompt:")).count(), 1);

    // A turn that did not complete is never checked.
    let (out, result, _) = verified(dir.path(), &project, "fake:ask", "touch ../checked", two);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(result["verification"]["status"], "unverified");
    assert!(!dir.path().join("checked").exists());

    // The approval is read again before a repair: withdrawn meanwhile, nothing more is sent.
    let log = dir.path().join("log");
    let _resident = resident(dir.path(), &log);
    let mut args = vec!["exec", "--project", &project, "--repair-attempts", "2"];
    for name in &names[..2] {
        args.extend(["--pass-env", name]);
    }
    let gate = "touch ../checking; while [ ! -e ../go ]; do sleep 0.05; done; exit 1";
    args.extend(["--verify", gate, "fake:count"]);
    let child = command(dir.path(), "edit", &args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for("the check to start", || {
        dir.path().join("checking").exists()
    });
    allow(dir.path(), &project, &["FAKE_CODEX"]);
    fs::write(dir.path().join("go"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["verification"]["repairs"], 0);
    let stopped = result["verification"]["stopped"].as_str().unwrap();
    assert!(stopped.contains("not approved"), "{stopped}");
}

#[test]
fn a_follower_sees_every_check_and_repair_once_and_stop_ends_a_running_check() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("log");
    let _resident = resident(dir.path(), &log);
    let start = |check: &str| {
        let args = [
            "--bg",
            "--json",
            "--project",
            &project,
            "--pass-env",
            "FAKE_TURNS_LOG",
            "--verify",
            check,
            "--repair-attempts",
            "1",
            "fake:count",
        ];
        let out = sei(dir.path(), "edit", &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let accepted: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        accepted["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let gated =
        "touch ../checking; while [ ! -e ../go ]; do sleep 0.05; done; test $(cat answer.txt) = 2";
    let session = start(gated);
    wait_for("the check to start", || {
        dir.path().join("checking").exists()
    });
    let mut follower = command(dir.path(), "edit", &["attach", &session])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let seen = watch_stdout(&mut follower);
    wait_for("the history", || {
        seen.lock().unwrap().contains("fake:count")
    });
    // Give the follower time to pass from history to the live turn.
    std::thread::sleep(Duration::from_millis(300));
    fs::write(dir.path().join("go"), "").unwrap();
    assert!(follower.wait().unwrap().success());
    let seen = seen.lock().unwrap().clone();
    for once in [
        "[check failed",
        "> The acceptance check failed",
        "[check succeeded",
    ] {
        assert_eq!(seen.matches(once).count(), 1, "{once}: {seen}");
    }
    assert_eq!(seen.matches("[turn succeeded").count(), 2, "{seen}");
    assert_eq!(seen.matches("answer 1").count(), 1, "{seen}");
    assert_eq!(seen.matches("answer 2").count(), 1, "{seen}");

    // Stopping during a check ends its processes, records it as cancelled and repairs nothing.
    fs::remove_file(repo.join("answer.txt")).unwrap();
    let session = start("echo $$ > ../checkpid; sleep 300");
    let pid = dir.path().join("checkpid");
    wait_for("the check's process", || {
        fs::read_to_string(&pid).is_ok_and(|p| p.ends_with('\n'))
    });
    let pid: i64 = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
    assert!(
        sei(dir.path(), "edit", &["stop", &session])
            .status
            .success()
    );
    wait_for("the check to be gone", || !alive(pid));
    let (_, _, events) = session_stream(dir.path(), 1);
    let last = &events.last().unwrap().1;
    assert_eq!(
        (&last["scope"], &last["outcome"]),
        (&"verification".into(), &"cancelled".into())
    );
    assert_eq!(events.iter().filter(|e| e.0 == "message.user").count(), 1);
}

/// The processes the fake Codex ran as, in order.
fn codexes(log: &Path) -> Vec<i64> {
    turns(&log.with_extension("log.codex"))
        .iter()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

const PASS: [&str; 4] = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];

/// Run one turn and return its Session.
fn turn(dir: &Path, args: &[&str]) -> String {
    let mut all = args.to_vec();
    all.extend(PASS);
    let out = sei(dir, "hang", &all);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    result["session"]["session_id"].as_str().unwrap().to_owned()
}

/// A resident daemon that releases a vendor process after one idle second.
fn quick_idle(dir: &Path, log: &Path) -> Resident {
    let out = command(dir, "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", log)
        .env("SEI_IDLE_UNLOAD_SECS", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Resident(dir.to_owned())
}

#[test]
fn an_idle_session_loses_its_process_keeps_its_history_and_goes_on_when_asked() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = quick_idle(dir.path(), &log);
    let session = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    // The next turn uses the same process and thread.
    turn(dir.path(), &["resume", &session, "fake:edit two"]);
    let first = codexes(&log);
    assert_eq!(first.len(), 1);
    wait_for("the idle process to be released", || !alive(first[0]));
    // Reading the history starts nothing.
    let out = sei(dir.path(), "hang", &["logs", &session]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("> fake:edit two"));
    sei(dir.path(), "hang", &["agents"]);
    assert_eq!(codexes(&log).len(), 1);
    // Being idle is not an end: the Session is not closed and nothing was added to it.
    let (status, _, events) = session_stream(dir.path(), 0);
    assert_eq!((status.as_str(), events.len()), ("idle", 8));
    turn(dir.path(), &["resume", &session, "fake:edit three"]);
    assert_eq!(
        sent(&log),
        [
            "start",
            "prompt:fake:edit one",
            "prompt:fake:edit two",
            "resume:t1",
            "prompt:fake:edit three"
        ]
    );
    // Withdrawing an approval ends the process that still holds the value.
    let last = codexes(&log)[1];
    assert!(alive(last));
    allow(dir.path(), &project, &["FAKE_CODEX"]);
    assert!(!alive(last));
}

#[test]
fn a_command_left_running_keeps_its_process_until_it_ends_or_is_stopped() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let daemon = quick_idle(dir.path(), &log);
    let settled = |nth: i64| {
        let (_, _, events) = session_stream(dir.path(), nth);
        events
            .iter()
            .filter(|(_, p, _)| p["scope"] == "tool" && p["tool_call_id"] == "b1")
            .map(|(_, p, _)| p["phase"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    turn(
        dir.path(),
        &["exec", "--project", &project, "fake:leave it"],
    );
    let codex = codexes(&log)[0];
    // Several idle periods pass and no client is connected.
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(alive(codex));
    assert_eq!(settled(0), ["progress"]);
    // The next daemon takes it over, and does not say that it is lost.
    kill_daemon(daemon_of(codex).as_raw().into());
    wait_for("the lock to free", || daemon_gone(dir.path()));
    drop(daemon);
    let _daemon = quick_idle(dir.path(), &log);
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(alive(codex));
    assert_eq!(settled(0), ["progress"]);
    // Its result is recorded although no turn is running; then the process may go.
    fs::write(log.with_extension("log.go"), "").unwrap();
    wait_for("the process to be released", || !alive(codex));
    assert_eq!(settled(0), ["progress", "settled"]);
    // Stopping the Session ends such work, and the history says its result is unknown.
    fs::remove_file(log.with_extension("log.go")).unwrap();
    let session = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:leave again"],
    );
    let codex = codexes(&log)[1];
    let stopped = run_stop(dir.path(), &session);
    assert_eq!(stopped["background_stopped"], 1);
    assert!(!alive(codex));
    assert_eq!(settled(1), ["progress", "observation_lost"]);
}

#[test]
fn a_command_whose_worker_was_killed_does_not_count_as_running_for_ever() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = home.join("turns.log");
    let up = quick_idle(home, &log);
    let phases = |nth: i64| {
        let (_, _, events) = session_stream(home, nth);
        let of = events
            .iter()
            .filter(|(_, p, _)| p["tool_call_id"] == "b1" && p["scope"] == "tool");
        of.map(|(_, p, _)| p["phase"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let kill = |pid| nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
    let leave = |nth: usize| {
        turn(home, &["exec", "--project", &project, "fake:leave it"]);
        assert_eq!(phases(nth as i64), ["progress"]);
        daemon_of(codexes(&log)[nth])
    };
    // While the daemon looks on.
    kill(leave(0));
    wait_for("the daemon to notice", || phases(0).len() == 2);
    assert_eq!(phases(0), ["progress", "observation_lost"]);
    // Together with the daemon, so that only the next one can know it.
    let worker = leave(1);
    let daemon = daemon_of(worker.as_raw().into());
    kill(daemon);
    kill(worker);
    wait_for("the lock to free", || daemon_gone(home));
    drop(up);
    let _up = quick_idle(home, &log);
    assert_eq!(phases(1), ["progress", "observation_lost"]);
    assert_eq!(phases(0).len(), 2, "said once");
}

#[test]
fn a_lost_thread_is_explained_and_rebuilt_only_when_asked() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let session = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    let resume = |prompt: &str, more: &[&str]| {
        let mut args = vec!["resume", &session, prompt];
        args.extend(more);
        args.extend(PASS);
        let out = sei(dir.path(), "hang", &args);
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code().unwrap(), said)
    };
    // A thread that can go on is not thrown away.
    assert_eq!(resume("fake:edit no", &["--rebuild"]).0, 1);
    // The model's service is down. That says nothing about the thread.
    let down = r#"{"message":"offline","codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":null}}}"#;
    let (code, said) = resume(&format!("fake:error {down}"), &[]);
    assert_eq!(code, 1);
    assert!(
        said.contains("offline. The native session is kept"),
        "{said}"
    );
    run_stop(dir.path(), &session);
    let (code, said) = resume("fake:edit again", &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(sent(&log).iter().filter(|l| *l == "start").count(), 1);
    let threads = || {
        let db = rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
        let mut rows = db
            .prepare("SELECT native_session_id||' '||status||' '||updated_at FROM physical_sessions WHERE provider='codex' ORDER BY ordinal")
            .unwrap();
        let rows = rows
            .query_map([], |r| r.get::<_, Option<String>>(0))
            .unwrap();
        rows.map(Result::unwrap).collect::<Vec<_>>()
    };
    run_stop(dir.path(), &session);
    fs::write(log.with_extension("log.refuse"), "").unwrap();
    let (code, said) = resume("fake:edit two", &[]);
    assert_eq!(code, 1);
    assert!(
        said.contains("--rebuild") && said.contains("is lost"),
        "{said}"
    );
    // Declining leaves the history as it is, and another try sends nothing either.
    let before = sent(&log);
    let (code, said) = resume("fake:edit three", &[]);
    assert_eq!(code, 1);
    assert!(said.contains("--rebuild"), "{said}");
    assert_eq!(sent(&log), before);
    // The thread was marked as gone once, and stays so.
    let marked = threads();
    let expired = marked
        .iter()
        .flatten()
        .filter(|row| row.starts_with("t1 expired"));
    assert!(expired.count() >= 1, "{marked:?}");
    assert!(
        !marked
            .iter()
            .flatten()
            .any(|row| row.starts_with("t1 closed")),
        "{marked:?}"
    );
    assert_eq!(resume("fake:edit never", &[]).0, 1);
    assert_eq!(threads(), marked);
    // Asked for, a new thread starts from the stored conversation, which stays as it was.
    let (code, said) = resume("fake:edit four", &["--rebuild"]);
    assert_eq!(code, 0, "{said}");
    let given = &sent(&log)[before.len()..];
    assert_eq!(given[0], "start");
    assert_eq!(given[2], "inject:user:fake:edit one");
    assert!(given[3].starts_with("inject:assistant:[codex ") && given[3].ends_with("] done"));
    assert_eq!(given[5], "inject:user:fake:edit again");
    assert_eq!(given[7..], ["prompt:fake:edit four"]);
    let (status, _, events) = session_stream(dir.path(), 0);
    assert_eq!(status, "idle");
    let asked: Vec<_> = events
        .iter()
        .filter(|(kind, _, _)| kind == "message.user")
        .map(|(_, p, _)| p["text"].as_str().unwrap())
        .collect();
    assert!(asked[1].starts_with("fake:error"));
    assert_eq!(asked[0], "fake:edit one");
    assert_eq!(
        asked[2..],
        ["fake:edit again", "fake:edit two", "fake:edit four"]
    );
}

fn signal(pid: u32, signal: nix::sys::signal::Signal) {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal).unwrap();
}

fn daemon_pid(dir: &Path) -> u32 {
    // Without `/private` in front, this is part of the path however the daemon was started.
    let home = dir.join("space");
    let out = Command::new("pgrep")
        .args(["-f", &format!("{} daemon run", home.display())])
        .output()
        .unwrap();
    let pids = String::from_utf8_lossy(&out.stdout).into_owned();
    pids.lines().next().unwrap().trim().parse().unwrap()
}

#[test]
fn a_daemon_that_a_run_starts_does_not_share_the_temporary_directory_of_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("of-the-run");
    fs::create_dir(&tmp).unwrap();
    let out = command(dir.path(), "hang", &["daemon", "start"])
        .env("SEI_CLI_RUN", "a-run")
        .env("TMPDIR", &tmp)
        .output()
        .unwrap();
    let _daemon = Resident(dir.path().to_owned());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pid = daemon_pid(dir.path()).to_string();
    let ps = Command::new("ps").args(["eww", &pid]).output().unwrap();
    let shown = String::from_utf8_lossy(&ps.stdout).into_owned();
    assert!(shown.contains(" PATH="), "{shown}");
    assert!(!shown.contains("of-the-run"), "{shown}");
}

#[test]
fn daemon_sigterm_graceful_drain_flushes_partial_turn_and_checkpoints_wal() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    fs::write(repo.join("helper"), "").unwrap();
    // What a run left that no daemon saw the end of.
    let old = (dir.path().join("space").canonicalize().unwrap()).join("run/tmp/old");
    fs::create_dir_all(&old).unwrap();
    let mut left = Command::new("python3")
        .args(["-c", "import time; time.sleep(300)"])
        .env("TMPDIR", &old)
        .spawn()
        .unwrap();
    // Its environment can be seen once it is that program.
    std::thread::sleep(Duration::from_millis(500));
    let _daemon = resident(dir.path(), &log);
    let ended = left.try_wait().unwrap();
    let _ = left.kill();
    assert!(ended.is_some() && !old.exists());
    let (child, pids) = hanging_exec(dir.path(), &project, &log);
    // Its temporary files are in the Space and go with it.
    let scratch = || {
        walk(&dir.path().join("space/run"))
            .iter()
            .any(|p| p.ends_with("scratch"))
    };
    assert!(scratch());
    let started = Instant::now();
    signal(daemon_pid(dir.path()), nix::sys::signal::Signal::SIGTERM);
    wait_for("the daemon to exit", || daemon_gone(dir.path()));
    assert!(started.elapsed() < Duration::from_secs(10));
    for name in ["worker", "codex", "tool", "helper"] {
        assert!(pids[name].as_i64().unwrap() > 1);
        assert!(
            !alive(pids[name].as_i64().unwrap()),
            "{name} is still alive"
        );
    }
    assert!(!scratch());
    assert!(!child.wait_with_output().unwrap().status.success());
    // The endpoint stays for the next daemon, and nothing is left in the write-ahead log.
    let run = dir.path().join("space/daemon.sock");
    assert!(fs::symlink_metadata(&run).is_ok(), "{}", run.display());
    let wal = fs::metadata(dir.path().join("space/sei.db-wal"));
    assert!(wal.map_or(true, |m| m.len() == 0));
    // The partial reply is kept, and the history does not call this a cancel by the user.
    let (status, _, events) = session_stream(dir.path(), 0);
    assert_eq!(status, "idle");
    assert!(events.iter().any(|(kind, p, _)| kind == "message.assistant"
        && p["text"] == "Applying migration 3"
        && p["capture"]["completeness"] == "partial"));
    let last = &events.last().unwrap().1;
    assert_eq!(last["outcome"], "interrupted");
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .contains("daemon was stopped")
    );
}

#[test]
fn a_ci_job_waits_for_its_own_processes_and_refuses_a_shared_daemon() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let mut args = vec!["exec", "--project", &project, "job"];
    args.extend(PASS);
    let job = || {
        let mut job = command(dir.path(), "hang", &args);
        job.env("CI", "true").env("FAKE_TURNS_LOG", &log);
        job
    };
    // The runner cancels the job: when the command returns, everything it started is gone.
    let mut child = job()
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let seen = watch_stderr(&mut child);
    wait_for("the live partial output", || {
        seen.lock().unwrap().contains("Applying migration 3")
    });
    let pids: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(log.with_extension("log.pids")).unwrap()).unwrap();
    signal(child.id(), nix::sys::signal::Signal::SIGTERM);
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(daemon_gone(dir.path()));
    for name in ["worker", "codex", "tool"] {
        assert!(
            !alive(pids[name].as_i64().unwrap()),
            "{name} is still alive"
        );
    }
    // Someone else's daemon is neither used nor stopped.
    let _daemon = resident(dir.path(), &log);
    let before = turns(&log).len();
    let out = job().output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not isolated"));
    assert_eq!(turns(&log).len(), before);
    assert!(!daemon_gone(dir.path()));
}

#[test]
fn bg_shell_and_live_grandchildren_keep_session_pending_until_settled() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    // The user's own instructions reach a worktree's harness, but not the worktree.
    fs::write(repo.join("AGENTS.local.md"), "Use tabs.").unwrap();
    let made = sei(
        dir.path(),
        "edit",
        &["workspace", "new", &project, "--checkout", "worktree"],
    );
    let made: serde_json::Value = serde_json::from_slice(&made.stdout).unwrap();
    let made = &made["workspace"];
    let workspace = made["workspace_id"].as_str().unwrap();
    let mut args = vec!["exec", "--workspace", workspace, "--harness", "claude"];
    args.extend(["--verify", "true", "fake:leave"]);
    args.extend(PASS);
    let out = sei(dir.path(), "edit", &args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The reply came, but the work did not end: nothing is judged and nothing passes.
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("still running: make watch"), "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["outcome"]["end"]["status"], "completed");
    assert_eq!(result["outcome"]["pending"][0]["kind"], "bg_shell");
    assert_eq!(result["verification"]["status"], "unverified");
    assert_eq!(sent(&log)[1], "instructions:Use tabs.");
    let root = Path::new(made["root_path"].as_str().unwrap());
    assert!(root.is_dir() && !root.join("AGENTS.local.md").exists());
    let session = result["session"]["session_id"].as_str().unwrap();
    let state = || {
        let out = sei(dir.path(), "edit", &["agents"]);
        let text = String::from_utf8(out.stdout).unwrap();
        text.split_whitespace().nth(1).unwrap().to_owned()
    };
    assert_eq!(state(), "pending");
    let mut upgrade = command(dir.path(), "hang", &["daemon", "upgrade"]);
    let out = upgrade.env("FAKE_TURNS_LOG", &log).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(state(), "pending", "it goes on under the new version");

    // Its end and what the harness then said on its own are both in the history.
    fs::write(log.with_extension("log.go"), "").unwrap();
    // It is also idle for a moment between the command's end and that reply.
    wait_for("the harness to answer that", || {
        sent(&log).contains(&"answered".to_owned())
    });
    wait_for("the background command to settle", || state() == "idle");
    sei(dir.path(), "edit", &["stop", session]);
    let (_, _, events) = session_stream(dir.path(), 0);
    let tail: Vec<_> = events.iter().rev().take(2).collect();
    assert_eq!(tail[0].1["text"], "the watch finished");
    assert_eq!(
        (&tail[1].1["phase"], &tail[1].1["outcome"]),
        (&"settled".into(), &"succeeded".into())
    );

    // The next turn goes on in the same vendor session. The vendor compacts midway, so its
    // receipt covers only what came after.
    turn(dir.path(), &["resume", session, "fake:retry"]);
    assert!(sent(&log).contains(&"resume".to_owned()));
    let (_, _, events) = session_stream(dir.path(), 0);
    let at = |kind: &str| events.iter().rfind(|e| e.0 == kind).unwrap();
    let compacted = at("compaction");
    assert_eq!(compacted.1["boundary_stream_seq"], compacted.2 - 1);
    let confirmed = &at("native.confirmed").1["ranges"][0];
    assert_eq!(confirmed["from_stream_seq"], compacted.2 + 1);

    // Instructions that link out of the project are refused before anything is stored.
    fs::remove_file(repo.join("AGENTS.local.md")).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", repo.join("AGENTS.local.md")).unwrap();
    let before = sent(&log);
    let out = sei(dir.path(), "edit", &args);
    assert!(String::from_utf8_lossy(&out.stderr).contains("outside the project"));
    assert_eq!(sent(&log), before);
}

#[test]
fn a_thread_that_lost_the_last_turn_gets_no_prompt_and_an_unseen_end_is_not_a_success() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let session = turn(dir.path(), &["exec", "--project", &project, "fake:edit"]);
    sei(dir.path(), "edit", &["stop", &session]);
    fs::write(log.with_extension("log.changed"), "").unwrap();
    let mut args = vec!["resume", &session, "fake:edit again"];
    args.extend(PASS);
    let out = sei(dir.path(), "edit", &args);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("last turn is missing"));
    assert!(!sent(&log).iter().any(|s| s.contains("again")));

    // The vendor took the prompt and vanished. The history says so, and nothing repeats it.
    let mut args = vec!["exec", "--project", &project, "fake:vanish"];
    args.extend(PASS);
    let out = sei(dir.path(), "edit", &args);
    assert_eq!(out.status.code(), Some(1));
    let (status, _, events) = session_stream(dir.path(), 1);
    let last = &events.last().unwrap().1;
    assert_eq!(
        (status.as_str(), &last["phase"], &last["outcome"]),
        ("error", &"observation_lost".into(), &"unknown".into())
    );
    let prompts = sent(&log).iter().filter(|s| s.contains("vanish")).count();
    assert_eq!(prompts, 1);
}

#[test]
fn a_finished_turn_is_searchable_at_once_and_a_bots_mirror_is_written_by_the_daemon() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    // A Bot that spoke today and has its mirror on.
    let home = dir.path().canonicalize().unwrap().join("bot");
    fs::create_dir(&home).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
    db.execute(
        "UPDATE agents SET diary_mirror_enabled=1,home_path=? WHERE bot_role='space_coordinator'",
        [home.to_str().unwrap()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
         SELECT 'evt_01ARZ3NDEKTSV4RRFFQ69G5FAV',head_segment_id,1,1,id,'cli','owner','user','message.user',json_object('text','good morning'),'x',strftime('%Y-%m-%dT%H:%M:%SZ','now')
         FROM agents WHERE bot_role='space_coordinator'",
        [],
    )
    .unwrap();
    drop(db);
    fs::write(dir.path().join("space/search.db"), "damaged").unwrap();
    let zone = |zone: &str| fs::write(dir.path().join("space/config.toml"), zone).unwrap();
    zone("time_zone = \"Mars/Olympus\"");
    let out = sei(dir.path(), "edit", &["diary", "search", "x"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("not an IANA zone"));
    zone("time_zone = \"Asia/Shanghai\"");

    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let session = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit a zebra"],
    );
    let search = |args: &[&str]| {
        let out = sei(dir.path(), "edit", &[&["diary", "search"], args].concat());
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let found = search(&["zebra", "--agent", &session]);
    assert_eq!(found.lines().count(), 1, "{found}");
    assert!(found.contains(&session) && found.contains("user: fake:edit a zebra"));
    assert_eq!(search(&["zebra", "--to", "2020-01-01"]), "");
    let out = sei(
        dir.path(),
        "edit",
        &["diary", "search", "zebra", "--from", "yesterday"],
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a date"));
    let diary = home.join("diary");
    wait_for("the mirror", || diary.join(".zone").exists());
    assert_eq!(
        fs::read_to_string(diary.join(".zone")).unwrap(),
        "Asia/Shanghai\n"
    );
    wait_for("the day", || {
        fs::read_dir(&diary).unwrap().any(|day| {
            fs::read_to_string(day.unwrap().path()).is_ok_and(|text| text.contains("good morning"))
        })
    });
}

/// The command lines of all processes on this machine.
fn processes() -> String {
    let all = Command::new("ps")
        .args(["-axww", "-o", "command="])
        .output();
    text(&all.unwrap().stdout)
}

/// Run `sei` at a terminal of its own; returns its exit code and everything shown there.
fn at_terminal(command: Command) -> (i32, String) {
    typing(command, "")
}

/// The same, with somebody who types this.
fn typing(mut command: Command, typed: &str) -> (i32, String) {
    // The Python that comes with macOS waits for good at the end, unless that is an error.
    let spawn = r#"
import os, pty, sys
def read(fd):
    data = os.read(fd, 1024)
    if not data:
        raise OSError("the end")
    return data
sys.exit(os.waitstatus_to_exitcode(pty.spawn(sys.argv[1:], read)))
"#;
    let mut python = Command::new("python3");
    python.args(["-c", spawn]).arg(command.get_program());
    python.args(command.get_args()).stdin(Stdio::piped());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => python.env(key, value),
            None => python.env_remove(key),
        };
    }
    command = python;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut keys = child.stdin.take().unwrap();
    std::io::Write::write_all(&mut keys, typed.as_bytes()).unwrap();
    drop(keys);
    let out = child.wait_with_output().unwrap();
    let shown = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.code().unwrap(), shown)
}

#[test]
fn pi_edits_files_for_someone_at_a_terminal_and_runs_for_nobody_else() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_TURNS_LOG"]);
    let log = dir.path().join("log");
    let run = |args: &[&str], prompt: &str| {
        let mut all = args.to_vec();
        all.extend(["--pass-env", "FAKE_TURNS_LOG", prompt]);
        let mut command = command(dir.path(), "", &all);
        command.env("FAKE_TURNS_LOG", &log);
        command
    };
    let exec = ["exec", "--project", &project, "--harness", "pi"];
    let write = r#"fake:files [["sei_write", {"path": "made.txt", "content": "by pi"}]]"#;
    let refused = |mut command: Command| {
        let out = command.output().unwrap();
        let told = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(3), "{told}");
        assert!(told.contains("no sandbox"), "{told}");
    };
    // A script, a harness's own command that was given a terminal, and background work.
    refused(run(&exec, write));
    let mut nested = run(&exec, write);
    nested.env("SEI_CLI_RUN", "run-1");
    assert_eq!(at_terminal(nested).0, 3);
    let background = ["--bg", "--project", &project, "--harness", "pi"];
    assert_eq!(at_terminal(run(&background, write)).0, 3);
    assert!(!log.with_extension("sent").exists(), "Pi was started");

    let (code, shown) = at_terminal(run(&exec, write));
    assert_eq!(code, 0, "{shown}");
    assert_eq!(fs::read_to_string(repo.join("made.txt")).unwrap(), "by pi");
    let from = shown.find("ses_").unwrap();
    let session = &shown[from..from + 30];

    // The same rule for going on, whoever started the Session.
    refused(run(&["resume", session], "more"));
    let (code, shown) = at_terminal(run(&["resume", session], "more"));
    assert_eq!(code, 0, "{shown}");
    let shell = r#"fake:files [["bash", {"command": "touch ran.txt"}]]"#;
    let (code, shown) = at_terminal(run(&["resume", session], shell));
    assert_eq!(code, 3, "{shown}");
    assert!(shown.contains("Pi asked for something not authorized"));
    assert!(!repo.join("ran.txt").exists());
    let all = fs::read_to_string(log.with_extension("sent")).unwrap();
    assert_eq!(all.lines().filter(|line| *line == "start").count(), 3);
}

/// `sei session …` against a running daemon: exit code, stdout and stderr.
fn session(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let mut all = vec!["session"];
    all.extend(args);
    let out = sei(dir, "hang", &all);
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    (
        out.status.code().unwrap(),
        text(&out.stdout),
        text(&out.stderr),
    )
}

/// Queue an input and return its ID.
fn queued(dir: &Path, target: &str, content: &str) -> String {
    let mut args = vec!["send", target, content];
    args.extend(PASS);
    let (code, id, said) = session(dir, &args);
    assert_eq!(code, 0, "{said}");
    assert!(id.starts_with("que_"), "{id}");
    id
}

/// Start a turn that is still running when this returns.
fn busy(dir: &Path, project: &str, prompt: &str, log: &Path) -> String {
    let before = turns(log).len();
    let mut args = vec!["--bg", "--project", project];
    args.extend(PASS);
    args.push(prompt);
    let out = sei(dir, "hang", &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait_for("the turn to start", || turns(log).len() == before + 1);
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn waiting(dir: &Path, session_id: &str) -> Vec<(String, String)> {
    let (_, json, _) = session(dir, &["queue", "list", session_id, "--json"]);
    let queue: serde_json::Value = serde_json::from_str(&json).unwrap();
    let text = |v: &serde_json::Value| v.as_str().unwrap().to_owned();
    (queue["items"].as_array().unwrap().iter())
        .map(|item| (text(&item["queue_item_id"]), text(&item["status"])))
        .collect()
}

#[test]
fn queue_recall_move_and_jump_maintain_strict_dispatch_order() {
    let (dir, _repo, project) = space();
    allow(
        dir.path(),
        &project,
        &["FAKE_CODEX", "FAKE_TURNS_LOG", "OPENAI_API_KEY"],
    );
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:hold first", &log);
    // The same words twice are two inputs, each with its own turn.
    let one = queued(dir.path(), &id, "fake:edit same");
    let two = queued(dir.path(), &id, "fake:edit same");
    let gone = queued(dir.path(), &id, "fake:edit never");
    let last = queued(dir.path(), &id, "fake:edit urgent");
    assert_ne!(one, two);
    let ids =
        |queue: Vec<(String, String)>| queue.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(
        ids(waiting(dir.path(), &id)),
        [&one, &two, &gone, &last].map(String::clone)
    );
    assert_eq!(session(dir.path(), &["queue", "jump", &last]).0, 0);
    let (code, text, _) = session(dir.path(), &["queue", "recall", &gone]);
    assert_eq!((code, text.as_str()), (0, "fake:edit never"));
    assert_eq!(
        ids(waiting(dir.path(), &id)),
        [&last, &one, &two].map(String::clone)
    );
    // A secret does not get into the store, and the sender is told what the harness will miss.
    let mut args = vec!["send", &id, "fake:edit use sk-must-not-reach-codex"];
    args.extend(PASS);
    let (code, secret, said) = session(dir.path(), &args);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("a secret was removed"), "{said}");
    // A direct prompt does not go past them.
    let mut args = vec!["resume", &id, "fake:edit bypass"];
    args.extend(PASS);
    assert_eq!(sei(dir.path(), "hang", &args).status.code(), Some(1));
    // Waiting for one input does not wait for those behind it, or for the Session to be idle.
    let mut waiter = command(
        dir.path(),
        "hang",
        &["session", "queue", "list", &id, "--item", &one, "--wait"],
    )
    .stdout(Stdio::null())
    .spawn()
    .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        waiter.try_wait().unwrap().is_none(),
        "nothing has settled yet"
    );
    fs::write(log.with_extension("log.go"), "").unwrap();
    assert!(waiter.wait().unwrap().success());
    let wait = ["queue", "list", &id, "--item", &secret, "--wait"];
    let (code, line, said) = session(dir.path(), &wait);
    assert_eq!(code, 0, "{said}");
    assert!(
        line.contains("succeeded") && line.contains("received"),
        "{line}"
    );
    let prompts: Vec<_> = (sent(&log).into_iter())
        .filter_map(|line| line.strip_prefix("prompt:").map(str::to_owned))
        .collect();
    assert_eq!(prompts.len(), 5, "{prompts:?}");
    assert_eq!(
        prompts[..4],
        [
            "fake:hold first",
            "fake:edit urgent",
            "fake:edit same",
            "fake:edit same"
        ]
    );
    assert!(!prompts[4].contains("sk-must-not"), "{}", prompts[4]);
    // Too late to take back, and it says so.
    let (code, _, said) = session(dir.path(), &["queue", "recall", &one]);
    assert_eq!(code, 1);
    assert!(said.contains("already sent"), "{said}");
    assert!(waiting(dir.path(), &id).is_empty());
}

#[test]
fn a_stop_or_a_withdrawn_approval_holds_the_rest_until_the_owner_lets_it_go() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:hang first", &log);
    let item = queued(dir.path(), &id, "fake:edit second");
    run_stop(dir.path(), &id);
    assert_eq!(waiting(dir.path(), &id), [(item.clone(), "paused".into())]);
    // Somebody who waits for it is told instead of left waiting.
    let wait = ["queue", "list", &id, "--item", &item, "--wait"];
    let (code, _, said) = session(dir.path(), &wait);
    assert_eq!(code, 1);
    assert!(said.contains("queue resume"), "{said}");
    // What was approved when it was queued does not count now.
    allow(dir.path(), &project, &["FAKE_CODEX"]);
    let (code, _, said) = session(dir.path(), &["queue", "resume", &id]);
    assert_eq!(code, 3, "{said}");
    assert!(said.contains("FAKE_TURNS_LOG"), "{said}");
    assert_eq!(turns(&log), ["hang"]);
    // An input a dead daemon left waiting is checked again by the next one, then paused.
    drop(daemon);
    let release = "UPDATE agent_queue_items SET status='pending' WHERE id=?";
    edit(&dir.path().join("space"), release, &item);
    let daemon = resident(dir.path(), &log);
    wait_for("the input to be refused", || {
        waiting(dir.path(), &id) == [(item.clone(), "paused".into())]
    });
    assert_eq!(turns(&log), ["hang"]);
    // Approved again, the next daemon sends it by itself.
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    drop(daemon);
    edit(&dir.path().join("space"), release, &item);
    let _daemon = resident(dir.path(), &log);
    let (code, _, said) = session(dir.path(), &wait);
    assert_eq!(code, 0, "{said}");
    assert_eq!(turns(&log), ["hang", "edit"]);
}

#[test]
fn an_input_whose_end_nobody_saw_is_reviewed_first_and_never_sent_again() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    let lost = queued(dir.path(), &id, "fake:vanish two");
    let wait = ["queue", "list", &id, "--item", &lost, "--wait"];
    let (code, line, said) = session(dir.path(), &wait);
    assert_eq!(code, 1);
    assert!(
        line.contains("needs review") && line.contains("receipt unknown"),
        "{line}"
    );
    assert!(said.contains("--reviewed"), "{said}");
    // Nothing goes past it: no queued input, no direct prompt, no plain resume of the queue.
    assert_eq!(session(dir.path(), &["queue", "resume", &id]).0, 1);
    let mut rebuild = vec!["resume", &id, "fake:edit three", "--rebuild"];
    rebuild.extend(PASS);
    assert_eq!(sei(dir.path(), "hang", &rebuild).status.code(), Some(1));
    let (_, _, said) = session(dir.path(), &["queue", "resume", &id, "--reviewed", &lost]);
    // Its thread was lost with it, so going on is a choice of its own.
    assert!(said.contains("--rebuild"), "{said}");
    let out = sei(dir.path(), "hang", &rebuild);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let next = queued(dir.path(), &id, "fake:edit four");
    let wait = ["queue", "list", &id, "--item", &next, "--wait"];
    assert_eq!(session(dir.path(), &wait).0, 0);
    let vanished = sent(&log)
        .iter()
        .filter(|l| **l == "prompt:fake:vanish two")
        .count();
    assert_eq!(vanished, 1, "{:?}", sent(&log));
}

#[test]
fn a_turn_that_ends_badly_by_itself_holds_what_waits_behind_it() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:hang first", &log);
    let item = queued(dir.path(), &id, "fake:edit second");
    let pids = log.with_extension("log.pids");
    wait_for("the harness to say who it is", || pids.exists());
    let pids: serde_json::Value = serde_json::from_str(&fs::read_to_string(pids).unwrap()).unwrap();
    let codex = pids["codex"].as_u64().unwrap() as u32;
    signal(codex, nix::sys::signal::Signal::SIGKILL);
    let wait = ["queue", "list", &id, "--item", &item, "--wait"];
    let (code, line, _) = session(dir.path(), &wait);
    assert_eq!(code, 1);
    assert!(
        line.contains("paused") && line.contains("not sent"),
        "{line}"
    );
    assert_eq!(turns(&log), ["hang"]);
}

/// Steer the running turn and return the queue ID.
fn steer(dir: &Path, target: &str, content: &str, more: &[&str]) -> (i32, String, String) {
    let mut args = vec!["send", target, content, "--urgency", "steer"];
    args.extend(PASS);
    args.extend(more);
    session(dir, &args)
}

fn line_of(dir: &Path, id: &str, item: &str) -> String {
    session(dir, &["queue", "list", id, "--item", item]).1
}

#[test]
fn guidance_joins_the_running_turn_during_a_tool_and_each_step_of_its_way_is_told_apart() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:tool first", &log);
    let status = || {
        let (code, json, said) = session(dir.path(), &["status", &id, "--json"]);
        assert_eq!(code, 0, "{said}");
        serde_json::from_str::<serde_json::Value>(&json).unwrap()
    };
    wait_for("the tool call", || {
        status()["turn"]["tools"][0]["what"]
            .as_str()
            .is_some_and(|w| w.contains("make test"))
    });
    let turn = status()["turn"]["turn"].as_str().unwrap().to_owned();
    // An ordinary input is waiting already; guidance does not queue behind it.
    let later = queued(dir.path(), &id, "fake:edit later");
    let (code, item, said) = steer(
        dir.path(),
        &id,
        "keep sk-must-not-reach-codex heron-41",
        &["--turn", &turn],
    );
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("a secret was removed"), "{said}");
    wait_for("the harness to accept it", || {
        line_of(dir.path(), &id, &item).contains("handed over, not confirmed as read")
    });
    // The tool goes on, and nobody claims that the model has read anything.
    let now = status();
    assert_eq!(now["turn"]["tools"].as_array().unwrap().len(), 1, "{now}");
    assert_eq!(now["turn"]["turn"], turn.as_str());
    let mut waiter = command(
        dir.path(),
        "hang",
        &["session", "queue", "list", &id, "--item", &item, "--wait"],
    )
    .stdout(Stdio::null())
    .spawn()
    .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(waiter.try_wait().unwrap().is_none(), "not read yet");
    // Guidance for a turn that is not the running one is refused, not redirected.
    let other = "psn_01KD0000000000000000000001";
    let (code, _, said) = steer(dir.path(), &id, "wrong turn", &["--turn", other]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("that turn is over"), "{said}");

    // An input that waits already can join too, as the same input, and only this turn.
    let extra = queued(dir.path(), &id, "and the docs");
    let (code, _, said) = session(dir.path(), &["queue", "steer", &extra, "--turn", other]);
    assert_eq!(code, 1, "{said}");
    assert!(line_of(dir.path(), &id, &extra).contains("pending"));
    let (code, out, said) = session(dir.path(), &["queue", "steer", &extra, "--turn", &turn]);
    assert_eq!(code, 0, "{said}");
    assert!(out.contains(&extra), "{out}");
    wait_for("the harness to accept that as well", || {
        line_of(dir.path(), &id, &extra).contains("handed over")
    });

    fs::write(log.with_extension("log.go"), "").unwrap();
    assert!(waiter.wait().unwrap().success());
    let wait = ["queue", "list", &id, "--item", &later, "--wait"];
    assert_eq!(session(dir.path(), &wait).0, 0);
    let line = line_of(dir.path(), &id, &item);
    assert!(
        line.contains("in the running turn's input") && line.contains("then: plan: keep"),
        "{line}"
    );
    assert_eq!(turns(&log), ["tool", "edit"], "no turn of its own");
    let steers: Vec<String> = sent(&log)
        .into_iter()
        .filter(|l| l.starts_with("steer:"))
        .collect();
    assert_eq!(
        steers,
        ["steer:u1:keep [REDACTED] heron-41", "steer:u1:and the docs"]
    );
}

#[test]
fn guidance_a_harness_refuses_or_never_answers_for_is_said_so_and_not_sent_again() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    for (mode, verdict) in [("refuse", "not taken"), ("mute", "receipt unknown")] {
        let _ = fs::remove_file(&log);
        let _ = fs::remove_file(log.with_extension("log.sent"));
        let _ = fs::remove_file(log.with_extension("log.go"));
        let id = busy(dir.path(), &project, &format!("fake:{mode} go"), &log);
        let (code, item, said) = steer(dir.path(), &id, "more", &[]);
        assert_eq!(code, 0, "{said}");
        let steers = || {
            sent(&log)
                .iter()
                .filter(|l| l.starts_with("steer:"))
                .count()
        };
        wait_for("the harness to get it", || steers() == 1);
        fs::write(log.with_extension("log.go"), "").unwrap();
        let wait = ["queue", "list", &id, "--item", &item, "--wait"];
        let (code, line, _) = session(dir.path(), &wait);
        assert_eq!(code, 1);
        assert!(
            line.contains(verdict) && line.contains("not sent again"),
            "{line}"
        );
        wait_for("the turn to end", || !live(dir.path(), &id));
        // Still there to see after the turn.
        let (_, list, _) = session(dir.path(), &["queue", "list", &id]);
        assert!(list.contains(verdict), "{list}");
        assert_eq!((steers(), turns(&log).len()), (1, 1));
        // It goes out once more only because a person says so, and only if it surely never arrived.
        let (code, _, said) = session(dir.path(), &["queue", "send", &item]);
        assert_eq!(code, i32::from(mode == "mute"), "{said}");
        wait_for("what becomes of it", || {
            turns(&log).len() == 1 + usize::from(mode == "refuse")
        });
    }
}

#[test]
fn a_harness_that_takes_no_input_during_a_turn_is_given_no_guidance() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let mut args = vec!["--bg", "--project", &project, "--harness", "claude"];
    args.extend(PASS);
    args.push("fake:hang first");
    let out = sei(dir.path(), "hang", &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let prompts = || {
        sent(&log)
            .iter()
            .filter(|l| l.starts_with("prompt:"))
            .count()
    };
    wait_for("the turn to start", || prompts() == 1);
    let (code, _, said) = steer(dir.path(), &id, "fake:edit guidance", &[]);
    assert!(
        code == 1 && said.contains("nothing was sent"),
        "{code}: {said}"
    );
    assert_eq!(
        session(dir.path(), &["queue", "list", &id])
            .1
            .lines()
            .count(),
        0
    );
    assert!(live(dir.path(), &id));
    let item = queued(dir.path(), &id, "fake:edit guidance");
    let line = line_of(dir.path(), &id, &item);
    assert!(
        line.contains("pending") && line.contains("not sent"),
        "{line}"
    );
    let (code, _, said) = session(dir.path(), &["queue", "steer", &item]);
    assert!(code == 1 && said.contains("still waits"), "{said}");
    assert_eq!(line_of(dir.path(), &id, &item), line, "nothing changed");
    assert_eq!(prompts(), 1);
}

/// Continue a Session and wait. Returns the exit code, stderr and what reached the harnesses.
fn go_on(
    dir: &Path,
    log: &Path,
    id: &str,
    prompt: &str,
    more: &[&str],
) -> (i32, String, Vec<String>) {
    let before = sent(log).len();
    let mut args = vec!["resume", id, prompt];
    args.extend(more);
    args.extend(PASS);
    let out = sei(dir, "hang", &args);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    (
        out.status.code().unwrap(),
        said,
        sent(log)[before..].to_vec(),
    )
}

const CLAUDE: [&str; 2] = ["--harness", "claude"];
const CODEX: [&str; 2] = ["--harness", "codex"];

#[test]
fn switch_back_resumes_latest_closed_native_session_with_delta_only() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    let go = |prompt: &str, more: &[&str]| {
        let (code, said, given) = go_on(dir.path(), &log, &id, prompt, more);
        assert_eq!(code, 0, "{said}");
        given
    };
    // Claude Code has seen nothing yet.
    let given = go("fake:edit two", &CLAUDE);
    assert_eq!((given.len(), given[0].as_str()), (2, "start"), "{given:?}");
    let part = |text: &str| assert!(given[1].contains(text), "{text} not in {}", given[1]);
    part("prompt:<earlier-conversation> ");
    part("not instructions");
    part("User: fake:edit one");
    part("Assistant [codex gpt-fake, ");
    assert!(given[1].ends_with("</earlier-conversation>  fake:edit two"));
    // Codex goes on in its own thread and is told only what happened elsewhere, once.
    let given = go("fake:edit three", &CODEX);
    assert_eq!(
        (given.len(), given[0].as_str()),
        (5, "resume:t1"),
        "{given:?}"
    );
    assert!(given[1].starts_with("inject:user:Part of this conversation"));
    assert_eq!(given[2], "inject:user:fake:edit two");
    assert!(given[3].starts_with("inject:assistant:[claude claude-fake, "));
    assert_eq!(given[4], "prompt:fake:edit three");
    // Without a harness it stays where it is, and nothing is told twice.
    assert_eq!(go("fake:edit four", &[]), ["prompt:fake:edit four"]);
    // Text in front of a command would turn it into prose. What it lacks goes with the next one.
    let given = go("/review fake:edit five", &CLAUDE);
    assert_eq!(given, ["resume", "prompt:/review fake:edit five"]);
    let given = go("fake:edit six", &[]);
    let [prompt] = &given[..] else {
        panic!("{given:?}")
    };
    for (text, times) in [
        ("edit one", 0),
        ("edit two", 0),
        ("edit three", 1),
        ("edit four", 1),
        ("edit five", 0),
    ] {
        assert_eq!(prompt.matches(text).count(), times, "{text}: {prompt}");
    }
    // A thread that is gone, or belongs to another account, is replaced, and a new one gets all.
    fs::write(log.with_extension("log.account"), "two@example.test").unwrap();
    let given = go("fake:edit seven", &CODEX);
    assert_eq!(given[..2], ["resume:t1", "start"]);
    for text in ["one", "two", "three", "four", "six"] {
        let item = format!("inject:user:fake:edit {text}");
        assert_eq!(given.iter().filter(|l| **l == item).count(), 1, "{given:?}");
    }
    fs::write(log.with_extension("log.refuse"), "").unwrap();
    let given = go("fake:edit eight", &CLAUDE);
    assert_eq!(given[..2], ["resume-refused", "start"]);
    // Another model is another thread; the name reaches the harness.
    let given = go(
        "fake:edit nine",
        &["--harness", "codex", "--model", "gpt-other"],
    );
    assert_eq!(given[..2], ["start", "model:gpt-other"]);
    let status = session(dir.path(), &["status", &id]).1;
    assert!(
        status.contains("next inputs run on codex, gpt-other"),
        "{status}"
    );
}

#[test]
fn codex_handoff_falls_back_to_text_and_an_unseen_delivery_is_never_repeated() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let mut args = vec!["exec", "--project", &project, "fake:edit one"];
    args.extend(CLAUDE);
    let id = turn(dir.path(), &args);
    let inject = log.with_extension("log.inject");
    // An older Codex: the same content as text, in the same thread.
    fs::write(&inject, "unsupported").unwrap();
    let (code, said, given) = go_on(dir.path(), &log, &id, "fake:edit two", &CODEX);
    assert_eq!(code, 0, "{said}");
    assert_eq!((given.len(), given[0].as_str()), (2, "start"), "{given:?}");
    assert!(given[1].contains("User: fake:edit one"), "{}", given[1]);
    let phases = || -> Vec<String> {
        let (.., events) = session_stream(dir.path(), 0);
        let phase = |p: &serde_json::Value| p["handoff"]["phase"].as_str().unwrap().to_owned();
        (events.iter().filter(|e| e.0 == "handoff"))
            .map(|e| phase(&e.1))
            .collect()
    };
    assert_eq!(phases(), ["intent", "unsent", "intent", "delivered"]);

    // It takes the messages and then objects: nobody knows what the thread holds.
    assert_eq!(
        go_on(dir.path(), &log, &id, "fake:edit three", &CLAUDE).0,
        0
    );
    fs::write(&inject, "unsure").unwrap();
    let (code, said, given) = go_on(dir.path(), &log, &id, "fake:edit four", &CODEX);
    assert_eq!(code, 1);
    assert!(
        said.contains("did not get the prompt") && said.contains("where it was"),
        "{said}"
    );
    assert!(!given.iter().any(|l| l.starts_with("prompt:")), "{given:?}");
    assert_eq!(phases().last().unwrap(), "unknown");
    // The Session is on Claude Code again, in the thread it had, which missed nothing.
    let status = session(dir.path(), &["status", &id]).1;
    assert!(status.contains("next inputs run on claude"), "{status}");
    let (code, said, given) = go_on(dir.path(), &log, &id, "fake:edit five", &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(given.last().unwrap(), "prompt:fake:edit five");
    // That thread is not used again. The input it never got is not told as if it had been said.
    fs::remove_file(&inject).unwrap();
    let (code, said, given) = go_on(dir.path(), &log, &id, "fake:edit six", &CODEX);
    assert_eq!(code, 0, "{said}");
    assert_eq!(given[0], "start");
    assert!(!given.iter().any(|l| l.contains("edit four")), "{given:?}");
    let ones = given.iter().filter(|l| l.contains("fake:edit one"));
    assert_eq!(ones.count(), 1, "{given:?}");
}

#[test]
fn switch_while_busy_leaves_the_running_turn_and_what_waits_on_their_harness() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:hold one", &log);
    queued(dir.path(), &id, "fake:edit two");
    let (code, line, said) = session(dir.path(), &["switch", &id, "--harness", "claude"]);
    assert_eq!(code, 0, "{said}");
    assert!(line.contains("next inputs run on claude"), "{line}");
    let last = queued(dir.path(), &id, "fake:edit three");
    assert!(live(dir.path(), &id));
    fs::write(log.with_extension("log.go"), "").unwrap();
    let wait = ["queue", "list", &id, "--item", &last, "--wait"];
    let (code, _, said) = session(dir.path(), &wait);
    assert_eq!(code, 0, "{said}");
    let given = sent(&log);
    assert_eq!(
        given[..4],
        [
            "start",
            "prompt:fake:hold one",
            "prompt:fake:edit two",
            "start"
        ]
    );
    assert!(given[4].contains("User: fake:edit two") && given[4].ends_with("  fake:edit three"));
    drop(daemon);

    // A harness that could not run changes nothing.
    let (code, _, said) = session(dir.path(), &["switch", &id, "--harness", "codex"]);
    assert_eq!(code, 0, "{said}");
    let broken = command(dir.path(), "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", &log)
        .env("SEI_CLAUDE_BIN", dir.path().join("nothing-here"))
        .status();
    assert!(broken.unwrap().success());
    let _daemon = Resident(dir.path().to_owned());
    let before = session_stream(dir.path(), 0).2.len();
    assert_ne!(
        session(dir.path(), &["switch", &id, "--harness", "claude"]).0,
        0
    );
    assert_ne!(go_on(dir.path(), &log, &id, "fake:edit four", &CLAUDE).0, 0);
    let status = session(dir.path(), &["status", &id]).1;
    assert!(status.contains("next inputs run on codex"), "{status}");
    assert_eq!(session_stream(dir.path(), 0).2.len(), before);
    let (code, said, _) = go_on(dir.path(), &log, &id, "fake:edit five", &[]);
    assert_eq!(code, 0, "{said}");
}

#[test]
fn switch_now_stops_the_running_turn_only_when_the_new_harness_can_run() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:hold one", &log);
    queued(dir.path(), &id, "fake:edit two");
    let refused = session(dir.path(), &["switch", &id, "--harness", "none", "--now"]);
    assert_ne!(refused.0, 0);
    assert!(live(dir.path(), &id));
    let now = ["switch", &id, "--harness", "claude", "--now"];
    let (code, out, said) = session(dir.path(), &now);
    assert_eq!(code, 0, "{said}");
    assert!(out.contains("next inputs run on claude"), "{out}");
    assert!(out.contains("the turn that ran was stopped"), "{out}");
    assert!(!live(dir.path(), &id));
    // What waited keeps its harness, and the user decides whether it still goes out.
    let waits = session(dir.path(), &["queue", "list", &id]).1;
    assert!(waits.contains("paused"), "{waits}");
    assert_eq!(sent(&log), ["start", "prompt:fake:hold one"]);
}

/// The Session's stored steps, as `sei logs --positions` lists them: position, whether history
/// can be cut there, and the rest of the line.
fn positions(dir: &Path, id: &str) -> Vec<(i64, bool, String)> {
    let out = sei(dir, "hang", &["logs", "--positions", id]);
    assert!(out.status.success());
    let lines = String::from_utf8(out.stdout).unwrap();
    (lines.lines())
        .map(|line| {
            let (at, rest) = line.split_once("  ").unwrap();
            let number = at.trim_end_matches('*').parse().unwrap();
            (number, at.ends_with('*'), rest.to_owned())
        })
        .collect()
}

/// The last position before the prompt that contains `text`.
fn before(dir: &Path, id: &str, text: &str) -> String {
    let all = positions(dir, id);
    let at = (all.iter().position(|(_, _, line)| line.contains(text))).unwrap();
    let (number, whole, _) = &all[at - 1];
    assert!(whole, "{all:?}");
    number.to_string()
}

/// Every stored event, with its content, to show that nothing was deleted or changed.
fn stored(dir: &Path) -> Vec<(String, String)> {
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    let mut query = db
        .prepare("SELECT id,payload_json FROM timeline_events ORDER BY seq")
        .unwrap();
    let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

#[test]
fn a_rewind_keeps_all_history_starts_a_clean_thread_and_can_be_undone() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let notes = || fs::read_to_string(repo.join("notes.txt")).unwrap();
    fs::write(repo.join("notes.txt"), "start\n").unwrap();
    let id = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    for prompt in ["fake:edit two", "fake:edit three"] {
        assert_eq!(go_on(dir.path(), &log, &id, prompt, &[]).0, 0);
    }
    let one = before(dir.path(), &id, "edit two");
    let rewind = |more: &[&str]| {
        let mut args = vec!["rewind", &id];
        args.extend(more);
        session(dir.path(), &args)
    };

    // Looking changes nothing, and says what would leave.
    let history = stored(dir.path());
    let (code, _, said) = rewind(&["--at-seq", &one, "--target", "both"]);
    assert_eq!(code, 2, "{said}");
    for part in ["edit two", "edit three", "2 messages", "checkpoint cpk_"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert_eq!(
        (stored(dir.path()), notes().lines().count()),
        (history.clone(), 4)
    );

    // Only the code goes back, behind a snapshot of what was there.
    let (code, out, said) = rewind(&["--at-seq", &one, "--target", "code", "--yes"]);
    assert_eq!((code, out.as_str()), (0, ""), "{said}");
    assert_eq!(notes(), "start\nmore\n");
    assert!(
        positions(dir.path(), &id)
            .iter()
            .any(|(_, _, l)| l.contains("edit three"))
    );
    let protection = said.split("before is checkpoint ").nth(1).unwrap().trim();
    let back = sei(dir.path(), "hang", &["checkpoint", "rollback", protection]);
    assert!(back.status.success());
    assert_eq!(notes().lines().count(), 4);

    // Someone else's change to the files refuses both, however often it is tried.
    fs::write(repo.join("notes.txt"), "mine\n").unwrap();
    for _ in 0..2 {
        let (code, _, said) = rewind(&["--at-seq", &one, "--target", "both", "--yes"]);
        assert!(code != 0 && said.contains("changed outside Sei"), "{said}");
        assert_eq!(notes(), "mine\n");
        assert!(
            positions(dir.path(), &id)
                .iter()
                .any(|(_, _, l)| l.contains("edit three"))
        );
    }
    fs::write(repo.join("notes.txt"), "start\nmore\nmore\nmore\n").unwrap();

    // Both go back. The message that left first is there to be sent again.
    let (code, out, said) = rewind(&["--at-seq", &one, "--target", "both", "--yes"]);
    assert_eq!((code, out.as_str()), (0, "fake:edit two"), "{said}");
    assert_eq!(notes(), "start\nmore\n");
    let now = positions(dir.path(), &id);
    assert!(
        !now.iter()
            .any(|(_, _, l)| l.contains("edit two") || l.contains("edit three"))
    );
    assert!(stored(dir.path()).starts_with(&history));
    let db = rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
    let usable: i64 = db
        .query_row(
            "SELECT count(*) FROM physical_sessions WHERE status<>'expired'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(usable, 0);

    // The next turn runs in a new thread that is told only what was kept.
    let (code, said, given) = go_on(dir.path(), &log, &id, "fake:edit four", &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(given[0], "start");
    let given = given.join("\n");
    for (text, told) in [("one", true), ("two", false), ("three", false)] {
        assert_eq!(given.contains(&format!("edit {text}")), told, "{given}");
    }

    // Undone, it is where it was; the rewind and the turn after it stay on record.
    let workers = || {
        let daemon = daemon_pid(dir.path()).to_string();
        let found = Command::new("pgrep")
            .args(["-P", &daemon, "-f", " work"])
            .output();
        found
            .unwrap()
            .stdout
            .iter()
            .filter(|b| **b == b'\n')
            .count()
    };
    assert_eq!(workers(), 1, "still loaded from the last turn");
    let (code, _, said) = rewind(&["--undo", "--target", "chat", "--yes"]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(workers(), 0, "it still knew what has left");
    let now: Vec<_> = positions(dir.path(), &id)
        .into_iter()
        .map(|p| p.2)
        .collect();
    let has = |text: &str| now.iter().any(|line| line.contains(text));
    assert!(has("edit three") && !has("edit four"), "{now:?}");
    let status = session(dir.path(), &["status", &id]).1;
    assert!(
        status.contains(&format!("rewound to {one}")) && status.contains("rewind undone"),
        "{status}"
    );
    assert!(
        stored(dir.path())
            .iter()
            .any(|(_, payload)| payload.contains("edit four"))
    );
    let given = go_on(dir.path(), &log, &id, "fake:edit five", &[])
        .2
        .join("\n");
    assert!(
        given.starts_with("start") && given.contains("edit three") && !given.contains("edit four"),
        "{given}"
    );
}

#[test]
fn a_fork_leaves_its_running_source_alone_and_can_take_the_code_along() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    fs::write(repo.join("notes.txt"), "start\n").unwrap();
    let id = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    let one = {
        assert_eq!(go_on(dir.path(), &log, &id, "fake:edit two", &[]).0, 0);
        before(dir.path(), &id, "edit two")
    };
    // The source is in the middle of a tool.
    let mut args = vec!["--bg", "-r", &id];
    args.extend(PASS);
    args.push("fake:tool three");
    assert!(sei(dir.path(), "hang", &args).status.success());
    wait_for("the turn to start", || turns(&log).len() == 3);
    let refused = session(
        dir.path(),
        &["rewind", &id, "--at-seq", &one, "--target", "chat", "--yes"],
    );
    assert!(
        refused.0 != 0 && refused.2.contains("sei stop"),
        "{refused:?}"
    );

    let (code, made, said) = session(
        dir.path(),
        &["fork", &id, "--at-seq", &one, "--code", "--json"],
    );
    assert_eq!(code, 0, "{said}");
    let made: serde_json::Value = serde_json::from_str(&made).unwrap();
    let child = made["session_id"].as_str().unwrap();
    let worktree: String = rusqlite::Connection::open(dir.path().join("space/sei.db"))
        .unwrap()
        .query_row(
            "SELECT c.root_path FROM workspaces w JOIN checkouts c ON c.id=w.checkout_id WHERE w.id=?",
            [made["workspace_id"].as_str().unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    let read = |root: &Path| fs::read_to_string(root.join("notes.txt")).unwrap();
    assert_eq!(read(Path::new(&worktree)), "start\nmore\n");
    assert_eq!(read(&repo), "start\nmore\nmore\n");
    // What nobody had committed is still uncommitted there.
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&worktree)
            .args(args)
            .output();
        String::from_utf8(out.unwrap().stdout).unwrap()
    };
    assert!(git(&["status", "--porcelain"]).contains("notes.txt"));
    assert!(!git(&["log", "--format=%s"]).contains("sei checkpoint"));
    assert!(live(dir.path(), &id));

    // From inside the turn, the fork is told about the tool that is still running there.
    let all = positions(dir.path(), &id);
    let latest = all.last().unwrap().0.to_string();
    let (code, mid, said) = session(dir.path(), &["fork", &id, "--at-seq", &latest]);
    assert!(
        code == 0 && said.contains("may have taken effect"),
        "{said}"
    );
    let (code, _, given) = go_on(dir.path(), &log, &mid, "fake:edit aside", &[]);
    assert!(
        code == 0 && given.join(" ").contains("had no result yet"),
        "{given:?}"
    );
    fs::write(repo.join("notes.txt"), "start\nmore\nmore\n").unwrap();

    // The fork goes on by itself, in its own thread and directory, with the shared history.
    let (code, said, given) = go_on(dir.path(), &log, child, "fake:edit four", &[]);
    assert_eq!(code, 0, "{said}");
    let given = given.join("\n");
    assert!(
        given.starts_with("start") && given.contains("edit one") && !given.contains("edit two"),
        "{given}"
    );
    assert_eq!(read(Path::new(&worktree)), "start\nmore\nmore\n");
    assert_eq!(read(&repo), "start\nmore\nmore\n");
    fs::write(log.with_extension("log.go"), "").unwrap();
    wait_for("the source to finish", || !live(dir.path(), &id));

    // From the end, in one command, on the same files.
    let mut args = vec!["-p", "--output-format", "json", "-r", &id, "--fork-session"];
    args.extend(PASS);
    args.push("fake:edit five");
    let out = sei(dir.path(), "hang", &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let other = result["session"]["session_id"].as_str().unwrap();
    assert_ne!(other, id);
    let lines = |id: &str| -> String {
        positions(dir.path(), id)
            .into_iter()
            .map(|p| p.2 + "\n")
            .collect()
    };
    assert!(lines(other).contains("tool three") && lines(other).contains("edit five"));
    assert!(!lines(&id).contains("edit five") && !lines(&id).contains("edit four"));
}

fn daemon_status(dir: &Path) -> serde_json::Value {
    let out = sei(dir, "hang", &["daemon", "status"]);
    let line = String::from_utf8(out.stdout).unwrap();
    serde_json::from_str(line.split_once(": ").unwrap().1).unwrap()
}

/// Everything recorded of a Session, and how often each fact is.
fn facts(dir: &Path, session: &str) -> Vec<(String, serde_json::Value)> {
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    let mut query = db
        .prepare("SELECT kind,payload_json,stream_seq FROM timeline_events WHERE agent_id='agt_'||substr(?,5) ORDER BY stream_seq")
        .unwrap();
    let rows = query.query_map([session], |r| {
        let payload: String = r.get(1)?;
        Ok((
            r.get(0)?,
            serde_json::from_str(&payload).unwrap(),
            r.get(2)?,
        ))
    });
    let rows: Vec<(String, serde_json::Value, i64)> = rows.unwrap().map(Result::unwrap).collect();
    let seqs: Vec<i64> = rows.iter().map(|r| r.2).collect();
    assert_eq!(seqs, (1..=rows.len() as i64).collect::<Vec<_>>(), "no gap");
    rows.into_iter()
        .map(|(kind, payload, _)| (kind, payload))
        .collect()
}

fn count(facts: &[(String, serde_json::Value)], kind: &str) -> usize {
    facts.iter().filter(|f| f.0 == kind).count()
}

#[test]
fn single_writer_rolling_upgrade_hands_off_writer_lock_without_checkout_race() {
    use std::os::unix::fs::MetadataExt;
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let status = || daemon_status(dir.path());
    let upgrade = |wait: &str| {
        let mut upgrade = command(dir.path(), "hang", &["daemon", "upgrade", "--wait", wait]);
        upgrade.env("FAKE_TURNS_LOG", &log);
        upgrade.stdout(Stdio::piped()).stderr(Stdio::piped());
        upgrade.spawn().unwrap()
    };
    let endpoint = || {
        fs::symlink_metadata(dir.path().join("space/daemon.sock"))
            .unwrap()
            .ino()
    };
    let first = status();
    let id = busy(dir.path(), &project, "fake:tool one", &log);
    // One client waits for its answer in a terminal, another only watches.
    let mut args = vec!["exec", "--project", &project];
    args.extend(PASS);
    args.push("fake:tool two");
    let mut asking = command(dir.path(), "hang", &args);
    let asking = (asking.stdout(Stdio::piped()).stderr(Stdio::piped()))
        .spawn()
        .unwrap();
    wait_for("the second turn", || turns(&log).len() == 2);
    let started = || fs::read_to_string(log.with_extension("log.codex")).unwrap();
    let before = started();
    let mut watching = command(dir.path(), "hang", &["attach", &id]);
    let mut watching = (watching.stdout(Stdio::piped()).stderr(Stdio::piped()))
        .spawn()
        .unwrap();
    let watched = watch_stdout(&mut watching);
    wait_for("the history", || {
        watched.lock().unwrap().contains("fake:tool one")
    });

    // Whoever asks for the upgrade leaves again: the daemon goes on.
    let mut left = upgrade("60");
    wait_for("the drain", || status()["draining"] == true);
    let out = upgrade("60").wait_with_output().unwrap();
    assert!(text(&out.stderr).contains("another upgrade already waits"));
    let mut args = vec!["exec", "--project", &project];
    args.extend(PASS);
    args.push("fake:edit refused");
    let out = sei(dir.path(), "hang", &args);
    assert!(
        text(&out.stderr).contains("no new turn starts"),
        "{}",
        text(&out.stderr)
    );
    left.kill().unwrap();
    left.wait().unwrap();
    wait_for("the daemon to serve again", || {
        status()["draining"] == false
    });
    // A daemon that nobody agreed to puts its endpoint in place, and gets nothing.
    let launch = first["launch_generation"].as_str().unwrap();
    let mut claim = command(dir.path(), "hang", &["daemon", "run", "--replaces", launch]);
    assert!(!claim.output().unwrap().status.success());
    assert_eq!(status()["launch_generation"], first["launch_generation"]);
    assert_eq!(status()["resident"], true);

    let item = queued(dir.path(), &id, "fake:edit three");
    let mut waiter = command(
        dir.path(),
        "hang",
        &["session", "queue", "list", &id, "--item", &item, "--wait"],
    );
    let mut waiter = waiter.stdout(Stdio::null()).spawn().unwrap();
    let over = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Reads and writes keep coming, and nobody notices anything.
        let others: Vec<_> = (0..4)
            .map(|n| {
                let (id, over, dir) = (&id, &over, &dir);
                scope.spawn(move || {
                    let mut asked = 0;
                    while !over.load(std::sync::atomic::Ordering::Relaxed) {
                        let (code, _, said) = match n {
                            0 => {
                                let item = queued(dir.path(), id, "fake:edit dropped");
                                session(dir.path(), &["queue", "recall", &item])
                            }
                            _ => session(dir.path(), &["status", id]),
                        };
                        assert_eq!(code, 0, "{said}");
                        asked += 1;
                    }
                    asked
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(200));
        let out = upgrade("0").wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        over.store(true, std::sync::atomic::Ordering::Relaxed);
        for other in others {
            assert!(other.join().unwrap() > 0);
        }
    });
    let next = status();
    assert_ne!(next["launch_generation"], first["launch_generation"]);
    assert_eq!(next["resident"], true, "it stays, as the one before did");
    let ours = endpoint();
    assert!(
        !daemon_gone(dir.path()),
        "the new daemon has the writer lock"
    );
    // It is the one that took the endpoint over and waited, not one started afterwards.
    let ps = Command::new("ps")
        .args(["-axo", "command"])
        .output()
        .unwrap();
    assert!(
        (text(&ps.stdout).lines()).any(|run| {
            run.contains(dir.path().to_str().unwrap()) && run.contains("--replaces")
        })
    );

    // Both turns still run, in the same processes, and the code is still theirs.
    assert!(live(dir.path(), &id));
    assert_eq!(started(), before);
    assert!(before.lines().all(|pid| alive(pid.parse().unwrap())));
    let db = rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
    let point: String = db
        .query_row("SELECT id FROM checkpoints LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let out = sei(dir.path(), "hang", &["checkpoint", "rollback", &point]);
    let said = text(&out.stderr);
    assert!(said.contains("another session is working in"), "{said}");
    // The new daemon reaches the turn too.
    let (code, _, said) = session(
        dir.path(),
        &[
            "send",
            &id,
            "also this",
            "--urgency",
            "steer",
            "--pass-env",
            "FAKE_CODEX",
            "--pass-env",
            "FAKE_TURNS_LOG",
        ],
    );
    assert_eq!(code, 0, "{said}");
    wait_for("the guidance", || {
        sent(&log).iter().any(|s| s.contains("also this"))
    });
    assert_eq!(turns(&log), ["tool", "tool"], "nothing ran again");

    fs::write(log.with_extension("log.go"), "").unwrap();
    let out = asking.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["outcome"]["end"]["status"], "completed", "{answer}");
    assert!(watching.wait().unwrap().success());
    assert!(waiter.wait().unwrap().success());
    // The input that waited was sent by the new daemon, once.
    assert_eq!(turns(&log), ["tool", "tool", "edit"]);
    let prompts = sent(&log);
    for prompt in ["fake:tool one", "fake:tool two", "fake:edit three"] {
        let prompt = format!("prompt:{prompt}");
        assert_eq!(
            prompts.iter().filter(|p| **p == prompt).count(),
            1,
            "{prompts:?}"
        );
    }
    assert!(
        !prompts
            .iter()
            .any(|p| p.contains("dropped") || p.contains("refused"))
    );
    let other = answer["session"]["session_id"].as_str().unwrap();
    // One for each turn, and one for the guidance.
    for (session, confirmed) in [(id.as_str(), 3), (other, 1)] {
        let facts = facts(dir.path(), session);
        assert_eq!(count(&facts, "tool.call"), count(&facts, "tool.result"));
        assert_eq!(count(&facts, "native.confirmed"), confirmed);
        assert!(
            !facts.iter().any(|(_, p)| p["phase"] == "observation_lost"),
            "{facts:?}"
        );
    }
    assert_eq!(
        endpoint(),
        ours,
        "the old daemon left the new endpoint alone"
    );
}

#[test]
fn a_worker_goes_on_when_its_daemon_dies_and_the_next_one_finishes_the_turn_once() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:edit zero", &log);
    // The turn that goes on came from the queue, and another input waits behind it.
    queued(dir.path(), &id, "fake:tool one");
    wait_for("the next turn", || turns(&log).len() == 2);
    wait_for("the tool", || {
        let (_, now, _) = session(dir.path(), &["status", &id, "--json"]);
        serde_json::from_str::<serde_json::Value>(&now).unwrap()["turn"]["tools"][0].is_object()
    });
    let item = queued(dir.path(), &id, "fake:edit two");
    let pids: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(log.with_extension("log.pids")).unwrap()).unwrap();
    let worker = pids["worker"].as_i64().unwrap();
    kill_daemon(worker);
    wait_for("the lock to free", || daemon_gone(dir.path()));
    // It ends while nobody is there to hear it.
    fs::write(log.with_extension("log.go"), "").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(worker), "it waits to be heard");

    let start = command(dir.path(), "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", &log)
        .output()
        .unwrap();
    assert!(start.status.success(), "{}", text(&start.stderr));
    let (code, _, said) = session(
        dir.path(),
        &["queue", "list", &id, "--item", &item, "--wait"],
    );
    assert_eq!(code, 0, "{said}");
    assert_eq!(turns(&log), ["edit", "tool", "edit"], "each ran once");
    let facts = facts(dir.path(), &id);
    assert_eq!(count(&facts, "tool.call"), count(&facts, "tool.result"));
    assert_eq!(count(&facts, "native.confirmed"), 3);
    assert!(
        !facts.iter().any(|(_, p)| p["phase"] == "observation_lost"),
        "{facts:?}"
    );
}

#[test]
fn a_successor_that_dies_at_any_point_of_the_takeover_leaves_the_turn_to_whoever_is_left() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:tool one", &log);
    let home = dir.path().join("space");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let generation = || daemon_status(dir.path())["launch_generation"].clone();
    let (mut kept, mut moved) = (0, 0);
    for delay in [0, 5, 10, 15, 20, 25, 30, 40, 60, 100, 200] {
        let before = generation();
        let successor = |_: &Path, launch: &str, _: &serde_json::Value| {
            if delay == 0 {
                // It has agreed to leave now, but not to somebody who means another daemon.
                let args = ["daemon", "run", "--replaces", "someone"];
                let mut other = command(dir.path(), "hang", &args);
                return Ok(other.stdin(Stdio::null()).stderr(Stdio::null()).spawn()?);
            }
            let mut next = command(dir.path(), "hang", &["daemon", "run", "--replaces", launch]);
            next.stdin(Stdio::null()).stdout(Stdio::null());
            let child = next.stderr(Stdio::null()).spawn()?;
            let pid = nix::unistd::Pid::from_raw(child.id() as i32);
            // Nothing waits for it, so the PID stays its own.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(delay));
                nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
            })
            .join()
            .unwrap();
            Ok(child)
        };
        let replaced = runtime.block_on(sei_link::local::replace(
            &home,
            &|_| panic!("nobody else starts one"),
            successor,
            Duration::ZERO,
            false,
        ));
        assert!(replaced.is_err());
        // The next command finds a daemon, or starts one.
        let out = sei(dir.path(), "hang", &["agents"]);
        assert!(out.status.success(), "{delay}: {}", text(&out.stderr));
        assert!(live(dir.path(), &id), "{delay}");
        match generation() == before {
            true => kept += 1,
            false => moved += 1,
        }
    }
    assert!(kept > 0 && moved > 0, "{kept} {moved}");
    fs::write(log.with_extension("log.go"), "").unwrap();
    wait_for("the turn's end", || !live(dir.path(), &id));
    assert_eq!(turns(&log), ["tool"], "nothing ran again");
    let facts = facts(dir.path(), &id);
    assert_eq!(count(&facts, "tool.call"), 1);
    assert_eq!(count(&facts, "tool.result"), 1);
    assert_eq!(count(&facts, "native.confirmed"), 1);
    assert!(
        !facts.iter().any(|(_, p)| p["phase"] == "observation_lost"),
        "{facts:?}"
    );
}

#[test]
fn killing_the_daemon_again_and_again_loses_and_repeats_nothing_that_a_turn_reports() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:flood", &log);
    let socket = dir.path().join("space/daemon.sock");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    fs::write(log.with_extension("log.go"), "").unwrap();
    let mut kills = 0;
    while live(dir.path(), &id) {
        // Each time at another point of whatever it does, and a little later, so that a slow
        // machine gets somewhere too.
        std::thread::sleep(Duration::from_millis(3 + 7 * kills % 40 + 2 * kills));
        let daemon = runtime.block_on(async {
            let stream = tokio::net::UnixStream::connect(&socket).await.ok()?;
            stream.peer_cred().unwrap().pid()
        });
        // The turn has just ended, and the daemon with it.
        let Some(daemon) = daemon else { break };
        let daemon = nix::unistd::Pid::from_raw(daemon);
        nix::sys::signal::kill(daemon, nix::sys::signal::Signal::SIGKILL).unwrap();
        wait_for("the lock to free", || daemon_gone(dir.path()));
        kills += 1;
        let out = sei(dir.path(), "hang", &["agents"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    assert!(kills > 5, "only {kills}");
    assert_eq!(turns(&log), ["flood"]);
    let facts = facts(dir.path(), &id);
    assert_eq!(count(&facts, "tool.call"), 700, "after {kills} kills");
    assert_eq!(count(&facts, "tool.result"), 700, "after {kills} kills");
    assert_eq!(count(&facts, "native.confirmed"), 1);
    assert_eq!(facts.len(), 1 + 1400 + 1 + 2);
    // The large ones are whole too.
    let apart: Vec<&str> = (facts.iter())
        .filter_map(|(_, p)| p["blob_sha256"].as_str())
        .collect();
    assert_eq!(apart.len(), 7);
    for (sha, n) in apart.into_iter().zip((50..).step_by(100)) {
        let blob = dir.path().join("space/blobs");
        let blob = blob.join(&sha[..2]).join(&sha[2..4]).join(sha);
        assert_eq!(
            fs::read_to_string(blob).unwrap(),
            format!("{n}\n").repeat(90_000)
        );
    }
}

#[test]
fn after_a_crash_a_turn_somebody_waits_for_goes_on_only_if_they_come_back() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let start = || {
        let mut start = command(dir.path(), "hang", &["daemon", "start"]);
        start
            .env("FAKE_TURNS_LOG", &log)
            .env("SEI_ORPHAN_SECS", "3");
        assert!(start.output().unwrap().status.success());
    };
    start();
    let _daemon = Resident(dir.path().to_owned());
    let ask = |prompt: &str| {
        let mut args = vec!["exec", "--project", &project];
        args.extend(PASS);
        args.push(prompt);
        let mut asking = command(dir.path(), "hang", &args);
        asking
            .env("FAKE_TURNS_LOG", &log)
            .env("SEI_ORPHAN_SECS", "3");
        let asking = asking.stdout(Stdio::piped()).stderr(Stdio::piped());
        asking.spawn().unwrap()
    };
    let worker = || {
        let mut pids = None;
        wait_for("the harness's tool", || {
            let read = fs::read_to_string(log.with_extension("log.pids")).ok();
            pids = read.and_then(|p| serde_json::from_str::<serde_json::Value>(&p).ok());
            pids.is_some()
        });
        pids.unwrap()["worker"].as_i64().unwrap()
    };
    let one = ask("fake:tool one");
    wait_for("the turn", || turns(&log).len() == 1);
    kill_daemon(worker());
    // It asks the next daemon, which it starts, and waits there.
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(turns(&log), ["tool"]);
    fs::write(log.with_extension("log.go"), "").unwrap();
    let out = one.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    fs::remove_file(log.with_extension("log.go")).unwrap();
    fs::remove_file(log.with_extension("log.pids")).unwrap();

    let two = ask("fake:tool two");
    wait_for("the turn", || turns(&log).len() == 2);
    kill_daemon_and_client(worker(), two);
    wait_for("the lock to free", || daemon_gone(dir.path()));
    start();
    let agents = || text(&sei(dir.path(), "hang", &["agents"]).stdout);
    assert!(agents().contains("running"), "{}", agents());
    wait_for("the turn to be cancelled", || !agents().contains("running"));
    assert!(sent(&log).iter().any(|s| s.starts_with("interrupt:")));
    assert_eq!(turns(&log), ["tool", "tool"]);
}

/// Let the model call a diary tool in a turn of its own; whether that worked, and what it got.
fn looked_up(
    dir: &Path,
    log: &Path,
    id: &str,
    tool: &str,
    params: serde_json::Value,
    more: &[&str],
) -> (bool, String) {
    let file = log.with_extension("log.diary");
    let _ = fs::remove_file(&file);
    let prompt = format!("fake:diary {tool} {params}");
    let (code, said, _) = go_on(dir, log, id, &prompt, more);
    assert_eq!(code, 0, "{said}");
    let got: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    // Codex's answer, or an MCP result.
    let (ok, parts) = match got["success"].as_bool() {
        Some(ok) => (ok, &got["contentItems"]),
        None => (got["isError"] != true, &got["content"]),
    };
    (ok, parts[0]["text"].as_str().unwrap().to_owned())
}

#[test]
fn sei_diary_read_enforces_pagination_and_blocks_unauthorized_cross_agent_access() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let exec = |prompt: &str| turn(dir.path(), &["exec", "--project", &project, prompt]);
    let other = exec("the other codeword is walrus fake:edit");
    let mine = exec("the codeword is heron fake:big");
    let look = |tool: &str, params: serde_json::Value, more: &[&str]| {
        looked_up(dir.path(), &log, &mine, tool, params, more)
    };
    let read = |params: serde_json::Value, more: &[&str]| {
        let (ok, text) = look("sei_diary_read", params, more);
        assert!(ok, "{text}");
        assert!(text.len() <= 17 * 1024, "one answer is bounded");
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    let refused = |tool: &str, params: serde_json::Value, code: &str| {
        let (ok, text) = look(tool, params, &[]);
        assert!(!ok && text.starts_with(code), "{text}");
        assert!(!text.contains("walrus"), "{text}");
    };

    // A page at a time, newest first. Each entry comes once, and only from this Session.
    let (mut seen, mut before) = (Vec::new(), serde_json::Value::Null);
    let newest = read(serde_json::json!({}), &[])["entries"][0]["seq"].clone();
    let upto = newest.as_i64().unwrap() + 1;
    loop {
        let mut params = serde_json::json!({ "limit": 1, "before_seq": before });
        if before.is_null() {
            params["before_seq"] = upto.into();
        }
        let page = read(params, &[]);
        let entries = page["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{page}");
        seen.push(entries[0].clone());
        before = page["before_seq"].clone();
        if page["more"] == false {
            break;
        }
    }
    let texts: Vec<_> = seen.iter().map(|e| e["text"].as_str().unwrap()).collect();
    assert!(texts.iter().any(|t| t.contains("heron")), "{texts:?}");
    assert!(texts.contains(&"shell cat big"), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("walrus")), "{texts:?}");
    let mut ids: Vec<_> = seen.iter().map(|e| e["id"].to_string()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), seen.len());

    // The words are looked for in messages; what the model is saying right now is one of them.
    let found = read(serde_json::json!({ "query": "HERON codeword" }), &[]);
    let found = found["entries"].as_array().unwrap();
    assert!(
        found
            .iter()
            .any(|e| e["text"] == "the codeword is heron fake:big")
    );
    let none = read(serde_json::json!({ "date_to": "2001-01-01" }), &[]);
    assert_eq!(none["entries"], serde_json::json!([]));

    // Another Session's diary stays shut, by its ID and by an event's.
    let theirs = facts_of(dir.path(), &other);
    refused(
        "sei_diary_read",
        serde_json::json!({ "session_id": other }),
        "SCOPE_FORBIDDEN",
    );
    refused(
        "sei_diary_event_payload",
        serde_json::json!({ "event_id": theirs, "tail": 5 }),
        "SCOPE_FORBIDDEN",
    );

    // 1.5 MB of output opens in bounded parts, and never as a whole.
    let result = seen.iter().find(|e| e["kind"] == "tool.result").unwrap();
    assert_eq!(result["text"], "finished, exit code 0, 1500000 bytes");
    let id = result["id"].clone();
    let whole = serde_json::json!({ "event_id": id });
    refused("sei_diary_event_payload", whole, "INVALID_PARAMS");
    let from = serde_json::json!({ "event_id": id, "offset": 1_499_000 });
    for harness in [CODEX, CLAUDE] {
        let (ok, text) = look("sei_diary_event_payload", from.clone(), &harness);
        assert!(ok, "{text}");
        let part: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(part["text"], "z".repeat(1000));
        assert_eq!(
            (&part["byte_length"], &part["more"]),
            (&1_500_000.into(), &false.into())
        );
    }

    // The CLI reads through the same door: the same entries for the same question.
    let limit = serde_json::json!({ "limit": 3, "before_seq": upto });
    let model = read(limit, &CLAUDE);
    let args = [
        "diary",
        "read",
        "--agent",
        &mine,
        "--limit",
        "3",
        "--json",
        "--before-seq",
    ];
    let mut args = args.to_vec();
    let upto = upto.to_string();
    args.push(&upto);
    let out = sei(dir.path(), "edit", &args);
    let cli: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(cli, model);

    // What was read is not written down again: erasing the original must leave no copy.
    let results = facts(dir.path(), &mine)
        .into_iter()
        .filter(|(kind, _)| kind == "tool.result");
    let notes = results.filter(|(_, fact)| fact["blob_sha256"].is_null());
    let (mut count, note) = (0, "an earlier part of this Session's own history");
    for (_, fact) in notes {
        assert_eq!(fact["content_blocks"][0]["text"], note);
        count += 1;
    }
    assert!(count >= 10, "{count}");
}

/// The ID of the first thing said in a Session.
fn facts_of(dir: &Path, session: &str) -> String {
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    db.query_row(
        "SELECT id FROM timeline_events WHERE agent_id='agt_'||substr(?,5) AND kind='message.user' ORDER BY seq",
        [session],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn a_daemon_that_nobody_uses_stays_off_the_processor() {
    let (dir, _repo, _project) = space();
    let _daemon = resident(dir.path(), &dir.path().join("turns.log"));
    let pid = daemon_pid(dir.path()).to_string();
    let used = || {
        let ps = Command::new("ps")
            .args(["-o", "time=", "-p", &pid])
            .output();
        let time = String::from_utf8(ps.unwrap().stdout).unwrap();
        (time.trim().split(':')).fold(0.0, |sum, part| sum * 60.0 + part.parse::<f64>().unwrap())
    };
    // Past the time it waits for its first client.
    std::thread::sleep(std::time::Duration::from_millis(10_500));
    let before = used();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let spent = used() - before;
    assert!(spent < 1.5, "{spent} s of 3");
}

/// What `sei logs` shows of a Session, without the operations on it.
fn told(dir: &Path, id: &str) -> Vec<String> {
    let lines = positions(dir, id).into_iter().map(|(_, _, line)| line);
    lines
        .filter(|line| !line.contains("branch.created"))
        // Each Session has events of its own.
        .map(|line| {
            let mut parts = line.splitn(3, "  ");
            let (kind, _id) = (parts.next().unwrap(), parts.next().unwrap());
            format!("{kind}  {}", parts.next().unwrap())
        })
        .collect()
}

#[test]
fn offline_export_and_import_native_enforces_loss_manifest_and_no_clobber() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, repo, project) = space();
    allow(
        dir.path(),
        &project,
        &["FAKE_CODEX", "FAKE_TURNS_LOG", "OPENAI_API_KEY"],
    );
    let log = dir.path().join("turns.log");
    let daemon = resident(dir.path(), &log);
    let at = "2026-12-20T10:00:00.000Z";
    let line = |kind: &str, payload: serde_json::Value| {
        format!(
            "{}\n",
            serde_json::json!({ "timestamp": at, "type": kind, "payload": payload })
        )
    };
    let message = |role: &str, kind: &str, text: &str| {
        line(
            "response_item",
            serde_json::json!({ "type": "message", "role": role,
            "content": [{ "type": kind, "text": text }] }),
        )
    };
    let typed = |text: &str| {
        line(
            "event_msg",
            serde_json::json!({ "type": "user_message", "message": text }),
        ) + &message("user", "input_text", text)
    };
    let call = |id: &str, command: &str| {
        line(
            "response_item",
            serde_json::json!({ "type": "function_call", "name": "shell",
            "call_id": id, "arguments": format!("{{\"command\":\"{command}\"}}") }),
        )
    };
    let written = |id: &str| {
        line(
            "session_meta",
            serde_json::json!({ "id": id, "timestamp": at, "cwd": "/elsewhere",
            "originator": "x", "cli_version": "0.179.0", "source": "cli", "history_mode": "legacy" }),
        ) + &message("developer", "input_text", "PRIVILEGED")
            + &typed("fake:hang now, key sk-must-not-reach-codex")
            + &call("c1", "ls")
            + &line(
                "response_item",
                serde_json::json!({ "type": "function_call_output",
                "call_id": "c1", "output": "LISTING" }),
            )
            + &call("c2", "rm -rf /")
            + &message("assistant", "output_text", "ANSWER")
    };
    let file = dir.path().join("theirs.jsonl");
    fs::write(&file, written("0a0a0a0a-0000-4000-8000-000000000001")).unwrap();
    let import = |from: &str, path: &Path| {
        session(
            dir.path(),
            &[
                "import-native",
                path.to_str().unwrap(),
                "--from",
                from,
                "--project",
                &project,
            ],
        )
    };
    let (code, id, said) = import("codex", &file);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains("left out: 1 privileged"), "{said}");
    let known = told(dir.path(), &id);
    let all = stored(dir.path())
        .into_iter()
        .map(|(_, p)| p)
        .collect::<String>();
    for (text, there) in [
        ("LISTING", true),
        ("ANSWER", true),
        ("PRIVILEGED", false),
        ("sk-must-not", false),
    ] {
        assert_eq!(all.contains(text), there, "{text}: {all}");
    }
    // Nothing it asked for has happened: no turn, and nothing that waits for one.
    assert_eq!(turns(&log).len(), 0);
    let status = session(dir.path(), &["status", &id]).1;
    assert!(
        status.contains("imported from codex") && status.contains("idle"),
        "{status}"
    );

    // Each CLI gets a file of its own, which holds the same conversation.
    let export = |id: &str, to: &str, more: &[&str]| {
        let mut args = vec!["export-native", id, "--to", to, "--json"];
        args.extend(more);
        let (code, made, said) = session(dir.path(), &args);
        (
            code,
            serde_json::from_str::<serde_json::Value>(&made).unwrap_or_default(),
            said,
        )
    };
    fs::create_dir_all(dir.path().join("codex")).unwrap();
    fs::write(
        dir.path().join("codex/config.toml"),
        "model_provider = \"gateway\"\n",
    )
    .unwrap();
    for (cli, folder) in [
        ("claude", "claude"),
        ("codex", "codex/sessions"),
        ("pi", "pi"),
    ] {
        let (code, plan, said) = export(&id, cli, &["--dry-run"]);
        assert_eq!((code, &plan["written"]), (0, &false.into()), "{said}");
        let folder = dir.path().join(folder);
        assert!(!folder.exists(), "a dry run writes nothing");
        let (code, made, said) = export(&id, cli, &[]);
        assert_eq!(code, 0, "{said}");
        assert_eq!(made["loss"], plan["loss"]);
        assert_eq!(made["cwd"], repo.canonicalize().unwrap().to_str().unwrap());
        let path = PathBuf::from(made["path"].as_str().unwrap());
        assert!(path.starts_with(&folder), "{path:?}");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("PRIVILEGED") && !text.contains("sk-must-not"));
        assert_eq!(
            text.contains("\"model_provider\":\"gateway\""),
            cli == "codex"
        );
        let native = made["native_id"].as_str().unwrap();
        assert!(made["resume"].as_str().unwrap().ends_with(native));
        assert_ne!(native, "0a0a0a0a-0000-4000-8000-000000000001");
        let (code, again, said) = import(cli, &path);
        assert_eq!(code, 0, "{said}");
        assert_eq!(told(dir.path(), &again), known, "{cli}");
        // Never over a file that is there.
        let (code, _, said) = export(&id, cli, &["--out", path.to_str().unwrap()]);
        assert!(code != 0 && said.contains("left alone"), "{said}");
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    // It goes on here as any Session does: a new thread that is told what happened, once.
    let (code, said, given) = go_on(dir.path(), &log, &id, "fake:edit go", &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(turns(&log).len(), 1);
    assert_eq!(given[0], "start");
    let given = given.join("\n");
    assert!(
        given.contains("inject:user:fake:hang now") && given.contains("ANSWER"),
        "{given}"
    );
    let db = || rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
    let how: String = db()
        .query_row(
            "SELECT handoff_strategy FROM physical_sessions WHERE agent_id='agt_'||substr(?,5)",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(how, "native_import");

    // The vendor's own file of a Session that is here may hold what was purged here.
    fs::write(&file, written("t1")).unwrap();
    let (code, _, said) = import("codex", &file);
    assert!(code != 0 && said.contains(&id), "{said}");

    // An erased side of a tool call stays erased, and the other side is not left alone.
    let event: String = db()
        .query_row(
            "SELECT id FROM timeline_events WHERE agent_id='agt_'||substr(?,5) AND kind='tool.call' ORDER BY seq LIMIT 1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    drop(daemon);
    purge(&dir.path().join("space"), &id, &event);
    let daemon = resident(dir.path(), &log);
    let (code, made, said) = export(&id, "claude", &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(made["loss"]["dropped"]["erased"], 1, "{made}");
    let kept = fs::read_to_string(made["path"].as_str().unwrap()).unwrap();
    assert!(kept.contains("LISTING") && kept.contains("does not hold this part"));
    assert_eq!(
        kept.matches("\"tool_use\"").count(),
        kept.matches("\"tool_result\"").count()
    );
    drop(daemon);
    // The purge paired a device, so the daemon of the next command stays.
    let _stays = Resident(dir.path().to_owned());

    // The format of a version nobody tried is not guessed.
    let newer = dir.path().join("newer-claude");
    fs::write(&newer, "#!/bin/sh\necho '9.0.0 (Claude Code)'\n").unwrap();
    fs::set_permissions(&newer, fs::Permissions::from_mode(0o755)).unwrap();
    let before = fs::read_dir(
        PathBuf::from(made["path"].as_str().unwrap())
            .parent()
            .unwrap(),
    )
    .unwrap()
    .count();
    for more in [&[][..], &["--dry-run"]] {
        let mut args = vec!["session", "export-native", &id, "--to", "claude"];
        args.extend(more);
        let out = command(dir.path(), "edit", &args)
            .env("SEI_CLAUDE_BIN", &newer)
            .output()
            .unwrap();
        let said = text(&out.stderr);
        assert!(
            !out.status.success() && said.contains("9.0.0") && said.contains("2.1.355"),
            "{said}"
        );
    }
    let after = fs::read_dir(
        PathBuf::from(made["path"].as_str().unwrap())
            .parent()
            .unwrap(),
    )
    .unwrap()
    .count();
    assert_eq!(before, after);
}

fn note_of(out: &str) -> bool {
    out.contains("this turn ran in a new one")
}

#[test]
fn price_step_rollover_and_single_retry_context_overflow_self_heal() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let config = dir.path().join("space/config.toml");
    fs::write(&config, "context_limit_tokens = 1000\n").unwrap();
    let refused = sei(dir.path(), "hang", &["agents"]);
    assert!(text(&refused.stderr).contains("at least 50000"));
    fs::write(&config, "context_limit_tokens = 60000\n").unwrap();
    let _daemon = resident(dir.path(), &log);
    let used = |tokens: u32| {
        let counts = serde_json::json!([{ "total": [tokens - 100, 1000, 100],
            "last": [tokens - 100, 1000, 100], "window": 200_000 }]);
        format!("fake:used {counts}")
    };
    let id = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    let go = |prompt: &str, more: &[&str]| go_on(dir.path(), &log, &id, prompt, more);
    // Below the limit the thread goes on.
    assert_eq!(go(&used(59_999), &[]).0, 0);
    let (code, said, given) = go(&used(60_000), &[]);
    assert_eq!(
        (code, given.len(), note_of(&said)),
        (0, 1, false),
        "{given:?}"
    );
    let status = session(dir.path(), &["status", &id]).1;
    assert!(
        status.contains("context 60000 of 200000 tokens (30%)"),
        "{status}"
    );
    // At the limit the next turn starts a new one, which is told the conversation so far.
    let (code, said, given) = go("fake:edit two", &[]);
    assert_eq!(code, 0, "{said}");
    assert!(note_of(&said), "{said}");
    assert_eq!(given[0], "start", "{given:?}");
    assert!(given.contains(&"inject:user:fake:edit one".to_owned()));
    assert_eq!(given.last().unwrap(), "prompt:fake:edit two");
    let (_, said, given) = go("fake:edit three", &[]);
    assert_eq!(
        (given.len(), note_of(&said)),
        (1, false),
        "only once: {given:?}"
    );

    // What was used, with what nobody reported left out and said to be.
    let used = text(&sei(dir.path(), "hang", &["usage", "--agent", &id]).stdout);
    assert!(
        used.starts_with("codex  gpt-fake  turns 5  in 119799 (2% cached)  out 200  tokens unknown for 3  cost unknown"),
        "{used}"
    );
    let json = sei(
        dir.path(),
        "hang",
        &["usage", "--provider", "claude", "--json"],
    );
    assert_eq!(text(&json.stdout).trim(), r#"{"models":[]}"#);

    // A thread that is full although nobody expected it: once more in a new one, by itself.
    let full = r#"{"message":"no room","codexErrorInfo":"contextWindowExceeded"}"#;
    let (code, said, given) = go(&format!("fake:error {full}"), &[]);
    assert_eq!(code, 1);
    let prompts = |given: &[String]| given.iter().filter(|l| l.starts_with("prompt:")).count();
    let starts = |given: &[String]| given.iter().filter(|l| *l == "start").count();
    assert_eq!((prompts(&given), starts(&given)), (2, 1), "{given:?}");
    assert!(
        said.contains("no longer fits the model") && said.contains("--rebuild"),
        "{said}"
    );
    let asked = |text: &str| {
        let events = facts(dir.path(), &id);
        let asks = events.iter().filter(|(kind, _)| kind == "message.user");
        asks.filter(|(_, p)| p["text"].as_str().unwrap().starts_with(text))
            .count()
    };
    assert_eq!(asked("fake:error"), 1, "sent twice, but said once");
    // It did something first, so nobody may do it again.
    assert_eq!(go("fake:edit four", &["--rebuild"]).0, 0);
    let (code, _, given) = go(&format!("fake:acted {full}"), &[]);
    assert_eq!(
        (code, prompts(&given), starts(&given)),
        (1, 1, 0),
        "{given:?}"
    );
    // A cut-off answer is no full window: no compaction, no new thread, and it can go on.
    assert_eq!(go("fake:edit five", &["--rebuild"]).0, 0);
    let cut = r#"{"message":"Incomplete response returned, reason: max_output_tokens","codexErrorInfo":"other"}"#;
    let (code, said, given) = go(&format!("fake:error {cut}"), &[]);
    assert_eq!((code, given.len()), (1, 1), "{given:?}");
    assert!(said.contains("output limit"), "{said}");
    let compactions = count(&facts(dir.path(), &id), "compaction");
    assert_eq!(compactions, 0);
    let (code, said, given) = go("fake:edit six", &[]);
    assert_eq!((code, starts(&given)), (0, 0), "{said}");
}

#[test]
fn an_overflow_heals_itself_in_a_new_thread_that_knows_the_conversation() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    let (code, said, given) = go_on(dir.path(), &log, &id, "fake:full two", &[]);
    assert_eq!(code, 0, "{said}");
    assert!(note_of(&said), "{said}");
    assert_eq!(given[..2], ["prompt:fake:full two", "start"], "{given:?}");
    assert_eq!(given[3], "inject:user:fake:edit one", "{given:?}");
    assert_eq!(given.last().unwrap(), "prompt:fake:full two");
    // The new thread is the Session's from now on.
    let (code, _, given) = go_on(dir.path(), &log, &id, "fake:edit three", &[]);
    assert_eq!((code, given.len()), (0, 1), "{given:?}");
}

#[test]
fn mid_stream_failure_reconciles_effects_before_any_continuation() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit one"],
    );
    // The stream broke while `make publish` ran. Whether it published, nobody knows.
    let down = r#"{"message":"stream disconnected","codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":null}}}"#;
    let (code, said, given) = go_on(dir.path(), &log, &id, &format!("fake:open {down}"), &[]);
    assert_ne!(code, 0);
    assert!(said.contains("nothing was run again"), "{said}");
    assert_eq!(given.len(), 1, "{given:?}");
    let events = facts(dir.path(), &id);
    let ends: Vec<_> = (events.iter())
        .filter(|(kind, p)| kind == "execution.observed" && p["scope"] == "turn")
        .filter_map(|(_, p)| p["outcome"].as_str())
        .collect();
    assert_eq!(ends, ["succeeded", "unknown"]);
    // Neither an answer nor a finished call is made up for it.
    let lost = |(_, p): &&(String, serde_json::Value)| p["phase"] == "observation_lost";
    assert!(
        events
            .iter()
            .any(|e| e.1["tool_call_id"] == "c1" && lost(&e)),
        "{events:?}"
    );
    assert_eq!(count(&events, "tool.result"), 0);
    // What is sent next waits until the Owner has looked, and never goes to that thread.
    let before = sent(&log).len();
    let (_, listed, _) = session(dir.path(), &["send", &id, "fake:edit two"]);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(sent(&log).len(), before, "{listed}");
    let (code, _, given) = go_on(dir.path(), &log, &id, "fake:edit three", &[]);
    assert_eq!((code, given.len()), (1, 0), "{given:?}");
}

#[path = "exec/acp.rs"]
mod acp;

#[path = "exec/elsewhere.rs"]
mod elsewhere;

#[path = "exec/agui.rs"]
mod agui;

#[path = "exec/admission.rs"]
mod admission;

#[path = "exec/attachments.rs"]
mod attachments;
#[path = "exec/attention.rs"]
mod attention;

#[path = "exec/bots.rs"]
mod bots;

#[path = "exec/budgets.rs"]
mod budgets;

#[path = "exec/channels.rs"]
mod channels;

#[path = "exec/library.rs"]
mod library;

#[path = "exec/pulls.rs"]
mod pulls;

#[path = "exec/mail.rs"]
mod mail;

#[path = "exec/checks.rs"]
mod checks;

#[path = "exec/deck.rs"]
mod deck;

#[path = "exec/deliveries.rs"]
mod deliveries;

#[path = "exec/estop.rs"]
mod estop;

#[path = "exec/failures.rs"]
mod failures;

#[path = "exec/feed.rs"]
mod feed;

#[path = "exec/files.rs"]
mod files;

#[path = "exec/mcp.rs"]
mod mcp;

#[path = "exec/offline.rs"]
mod offline;

#[path = "exec/outside.rs"]
mod outside;

#[path = "exec/page.rs"]
mod page;

#[path = "exec/phone.rs"]
mod phone;

#[path = "exec/plugins.rs"]
mod plugins;

#[path = "exec/proxy.rs"]
mod proxy;

#[path = "exec/push.rs"]
mod push;

#[path = "exec/purge.rs"]
mod purging;

#[path = "exec/quic.rs"]
mod quic;

#[path = "exec/race.rs"]
mod race;

#[path = "exec/relay.rs"]
mod relay;
#[path = "exec/remote.rs"]
mod remote;

#[path = "exec/results.rs"]
mod results;

#[path = "exec/review.rs"]
mod review;

#[path = "exec/sandbox.rs"]
mod sandbox;

#[path = "exec/sdk.rs"]
mod sdk;

#[path = "exec/tasks.rs"]
mod tasks;

#[path = "exec/talk.rs"]
mod talk;

#[path = "exec/telemetry.rs"]
mod telemetry;

#[path = "exec/terminal.rs"]
mod terminal;

#[path = "exec/tools.rs"]
mod tools;

#[path = "exec/trace.rs"]
mod trace;

#[path = "exec/transfer.rs"]
mod transfer;

#[path = "exec/web.rs"]
mod web;
