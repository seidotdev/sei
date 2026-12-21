//! The Codex driver against a fake `codex app-server`: transport, policy and process cleanup,
//! without a vendor account.
use sei_codex_app_server_client::ClientError;
use sei_worker::{
    harness::{
        TurnEnd,
        codex::{TurnSpec, run_turn},
    },
    policy::Policy,
    process::clean_env,
};
use std::{
    ffi::OsString,
    future::pending,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-codex.py")
}

fn spec(dir: &Path, mode: &str) -> TurnSpec {
    let host = [
        ("HOME", std::env::var("HOME").unwrap()),
        ("PATH", std::env::var("PATH").unwrap()),
        ("CLAUDE_CODE_ENTRYPOINT", "cli".into()),
        ("OPENAI_API_KEY", "sk-not-for-codex".into()),
        ("FAKE_CODEX", mode.into()),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    TurnSpec {
        program: fake(),
        cwd: dir.to_path_buf(),
        prompt: "create hello.txt".into(),
        env: clean_env(host, &["FAKE_CODEX".into()], "run-1"),
        policy: Policy::default(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_edits_the_workspace_with_only_the_allowed_environment() {
    let dir = tempfile::tempdir().unwrap();
    let outcome = run_turn(spec(dir.path(), "env"), pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert_eq!(
        (outcome.thread_id.as_deref(), outcome.turn_id.as_deref()),
        (Some("t1"), Some("u1"))
    );
    assert_eq!(
        (outcome.message.as_str(), outcome.changed_files.clone()),
        ("done", vec!["hello.txt".to_owned()])
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
        "hello\n"
    );
    let env: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("env.json")).unwrap()).unwrap();
    assert_eq!(env["SEI_CLI_RUN"], "run-1");
    assert!(env.get("CLAUDE_CODE_ENTRYPOINT").is_none() && env.get("OPENAI_API_KEY").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthorized_command_fails_closed_at_once_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let outcome = run_turn(spec(dir.path(), "ask"), pending()).await.unwrap();
    let TurnEnd::Blocked { requests } = outcome.end else {
        panic!("expected a blocked turn, got {:?}", outcome.end);
    };
    assert!(requests[0].contains("touch ran.txt"), "{requests:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("decision")).unwrap(),
        "decline"
    );
    assert!(!dir.path().join("ran.txt").exists());
    // Refusal does not wait for the vendor; the stop grace dominates.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn process_group_kills_grandchild_tree_and_drains_128kb_stderr_without_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = tokio::time::sleep(Duration::from_millis(500));
    let outcome = tokio::time::timeout(
        Duration::from_secs(15),
        run_turn(spec(dir.path(), "noisy"), cancel),
    )
    .await
    .expect("200 KB of stderr must not stall the turn")
    .unwrap();
    assert_eq!(outcome.end, TurnEnd::Cancelled);
    let grandchild: i32 = std::fs::read_to_string(dir.path().join("grandchild"))
        .unwrap()
        .parse()
        .unwrap();
    // A killed grandchild is a zombie until launchd or init reaps it; allow that moment.
    let gone = Instant::now() + Duration::from_secs(2);
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(grandchild), None).is_ok() {
        assert!(Instant::now() < gone, "the grandchild outlived the turn");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A process that dies early keeps a 64 KiB head and tail of stderr (plus the omission
    // marker between them), never in `Display`.
    let error = run_turn(spec(dir.path(), "crash"), pending())
        .await
        .unwrap_err();
    let client = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<ClientError>())
        .expect("a client error");
    let failure = match client {
        ClientError::StartupFailed { cause, .. }
        | ClientError::Unanswered { cause, .. }
        | ClientError::TransportExit(cause) => cause,
        other => panic!("unexpected {other:?}"),
    };
    let excerpt = failure.stderr_excerpt.as_deref().unwrap_or_default();
    assert!(
        excerpt.contains("TAIL-MARKER") && excerpt.len() <= 64 * 1024 + 64,
        "{} bytes",
        excerpt.len()
    );
    assert!(!error.to_string().contains("xxxx"));
}
