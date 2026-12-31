//! The Codex driver against a fake `codex app-server`: transport, policy and process cleanup,
//! without a vendor account.
#![cfg(unix)]
mod host;
use sei_codex_app_server_client::ClientError;
use sei_types::store::{Cause, Handover, Limit, Refused};
use sei_worker::{
    harness::{Engine, NotSent, Out, TurnEnd, TurnLimits, TurnOutcome, TurnSpec, run_turn},
    policy::Policy,
    process::clean_env,
    stream::Redactor,
};
use serde_json::json;
use std::{
    ffi::OsString,
    future::pending,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type Kept = tokio::sync::mpsc::UnboundedReceiver<Out>;

fn fake() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-codex.py")
}

const SECRET: &str = "SYNTH-MARKER-7f3a9c";

fn spec(dir: &Path, mode: &str) -> TurnSpec {
    spec_with(dir, mode).0
}

/// The spec and everything the turn reports.
fn spec_with(dir: &Path, mode: &str) -> (TurnSpec, Kept) {
    let (out, outs) = tokio::sync::mpsc::channel(1024);
    let host = [
        ("HOME", std::env::var("HOME").unwrap()),
        ("PATH", std::env::var("PATH").unwrap()),
        ("CLAUDE_CODE_ENTRYPOINT", "cli".into()),
        ("OPENAI_API_KEY", "sk-not-for-codex".into()),
        ("FAKE_CODEX", mode.into()),
        ("SYNTH_SECRET", SECRET.into()),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    let spec = TurnSpec {
        attached: Vec::new(),
        also: Vec::new(),
        delegates: false,
        reads: false,
        aside: false,
        engine: Engine::Codex,
        launch: None,
        instructions: None,
        last_turn_id: None,
        returning_to: None,
        rollover: None,
        model: None,
        effort: None,
        program: fake(),
        cwd: dir.to_path_buf(),
        prompt: "create hello.txt".into(),
        resume_native_session_id: None,
        env: clean_env(host, &["FAKE_CODEX".into(), "SYNTH_SECRET".into()], "run-1"),
        policy: Policy::default(),
        limits: TurnLimits::default(),
        allow: Vec::new(),
        capture: Default::default(),
        proxy: None,
        redactor: Redactor::new([SECRET.to_owned()]),
        out,
        steer: Default::default(),
    };
    (
        spec,
        host::host(outs, Some(Default::default()), Some(Default::default())),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn streamed_output_never_shows_a_secret_split_across_frames_and_the_final_text_wins() {
    let dir = tempfile::tempdir().unwrap();
    let (spec, outs) = spec_with(dir.path(), "stream");
    let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    let outs = host::all(outs);
    let mut live = String::new();
    let mut facts = Vec::new();
    let mut blobs = Vec::new();
    for out in &outs {
        match out {
            Out::Delta(d) => {
                assert_eq!(d.offset, live.len(), "live text is contiguous");
                live.push_str(&d.text);
            }
            Out::Facts(batch) => facts.extend(batch.iter().cloned()),
            Out::Blob { sha256, text } => blobs.push((sha256.clone(), text.clone())),
            Out::Process(_)
            | Out::Running(_)
            | Out::Claim(_)
            | Out::Diary { .. }
            | Out::Steered { .. }
            | Out::Opened(..)
            | Out::HandedOver { .. } => {}
        }
    }
    // The 300 KB output was redacted before it moved to a blob; the result keeps a preview.
    assert_eq!(blobs.len(), 1);
    assert!(blobs[0].1.starts_with("[REDACTED]\nyyy"));
    let everything = format!(
        "{live}{}{}",
        serde_json::to_string(&facts).unwrap(),
        blobs[0].1
    );
    assert!(!everything.contains("MARKER"), "{everything}");
    assert!(
        live.starts_with("Token: [REDACTED] and a long draft"),
        "{live}"
    );
    let kinds: Vec<&str> = facts
        .iter()
        .map(|f| f["content"]["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["tool.call", "tool.result", "message.assistant"]);
    let result = &facts[1]["content"]["payload_json"];
    assert_eq!(result["blob_sha256"], blobs[0].0);
    assert_eq!(result["byte_length"], blobs[0].1.len());
    // The final frame replaces the streamed draft, though shorter, and carries vendor stats.
    let message = &facts[2]["content"]["payload_json"];
    assert_eq!(message["text"], "Final: [REDACTED].");
    assert_eq!(message["stats"]["delta_count"], 4);
    assert_eq!(message["capture"]["losses"][0]["reason"], "redacted");
    assert!(
        message.get("trace").is_none(),
        "the trace is off by default"
    );
    assert_eq!(outcome.message, "Final: [REDACTED].");
    for fact in &facts {
        let _: sei_types::event::EventContent =
            serde_json::from_value(fact["content"].clone()).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_turn_freezes_its_partial_output_and_never_reports_an_unfinished_tool_as_called()
 {
    let dir = tempfile::tempdir().unwrap();
    let (spec, outs) = spec_with(dir.path(), "hang");
    let outcome = run_turn(
        &mut None,
        spec,
        tokio::time::sleep(Duration::from_millis(400)),
    )
    .await
    .unwrap();
    assert_eq!(outcome.end, TurnEnd::Cancelled);
    let batches: Vec<Vec<serde_json::Value>> = host::all(outs)
        .into_iter()
        .filter_map(|o| match o {
            Out::Facts(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(batches.len(), 1, "the frozen end is one atomic batch");
    let kinds: Vec<&str> = batches[0]
        .iter()
        .map(|f| f["content"]["kind"].as_str().unwrap())
        .collect();
    assert!(
        !kinds.contains(&"tool.call") && !kinds.contains(&"tool.result"),
        "{kinds:?}"
    );
    let partial = batches[0]
        .iter()
        .find(|f| f["content"]["kind"] == "message.assistant")
        .unwrap();
    let payload = &partial["content"]["payload_json"];
    assert_eq!(payload["text"], "Applying migration 3");
    assert_eq!(payload["capture"]["completeness"], "partial");
    assert_eq!(
        payload["capture"]["losses"][0]["reason"],
        "stream_interrupted"
    );
    let lost = batches[0]
        .iter()
        .find(|f| f["content"]["kind"] == "execution.observed")
        .unwrap();
    assert_eq!(lost["content"]["payload_json"]["outcome"], "unknown");
    for fact in &batches[0] {
        let _: sei_types::event::EventContent =
            serde_json::from_value(fact["content"].clone()).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_edits_the_workspace_with_only_the_allowed_environment() {
    let dir = tempfile::tempdir().unwrap();
    let outcome = run_turn(&mut None, spec(dir.path(), "env"), pending())
        .await
        .unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert_eq!(
        (
            outcome.native_session_id.as_deref(),
            outcome.turn_id.as_deref()
        ),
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
async fn a_question_is_for_the_user_unless_its_answer_is_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    for (mode, answerable) in [("question", 1), ("secret", 0)] {
        let outcome = run_turn(&mut None, spec(dir.path(), mode), pending())
            .await
            .unwrap();
        assert!(
            matches!(outcome.end, TurnEnd::Blocked { .. }),
            "{outcome:?}"
        );
        assert_eq!(outcome.approvable.len(), answerable, "{outcome:?}");
        for asked in &outcome.approvable {
            assert_eq!(asked.what, "answer: Which database? (Postgres)");
            assert_eq!(asked.tool, "question");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unauthorized_command_fails_closed_at_once_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let outcome = run_turn(&mut None, spec(dir.path(), "ask"), pending())
        .await
        .unwrap();
    let TurnEnd::Blocked { requests } = outcome.end else {
        panic!("expected a blocked turn, got {:?}", outcome.end);
    };
    assert!(requests[0].contains("touch ran.txt"), "{requests:?}");
    // The turn may be stopped before the vendor has read the refusal.
    let decision = std::fs::read_to_string(dir.path().join("decision"));
    assert!(decision.map_or(true, |d| d == "decline"));
    assert!(!dir.path().join("ran.txt").exists());
    // Refusal does not wait for the vendor; the stop grace dominates.
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_somebody_approved_is_done_once_and_nothing_else_is() {
    async fn ask(dir: &Path, mode: &str, allow: &[String]) -> TurnOutcome {
        let mut spec = spec(dir, "edit");
        spec.prompt = format!("fake:{mode}");
        spec.allow = allow.to_vec();
        run_turn(&mut None, spec, pending()).await.unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let ran = || std::fs::read_to_string(dir.join("ran.txt")).unwrap_or_default();
    let blocked = ask(dir, "ask", &[]).await;
    assert_eq!(blocked.cause, Some(sei_types::store::Cause::NeedsApproval));
    let [asked] = &blocked.approvable[..] else {
        panic!("{blocked:?}");
    };
    assert_eq!(asked.tool, "command");
    let expected = serde_json::json!({ "command": "touch ran.txt", "cwd": "/" });
    assert_eq!(asked.params, expected);

    // An approval of something else is none.
    let other = ask(dir, "ask touch other.txt", &[]).await;
    let other = other.approvable[0].sha256.clone();
    let still = ask(dir, "ask", std::slice::from_ref(&other)).await;
    assert!(matches!(still.end, TurnEnd::Blocked { .. }));
    assert_eq!(ran(), "");
    let allowed = [asked.sha256.clone()];
    assert_eq!(ask(dir, "ask", &allowed).await.end, TurnEnd::Completed);
    assert_eq!(ran(), "touch ran.txt\n");
    // The same command a second time in the same turn needs another one.
    let again = ask(dir, "again", &allowed).await;
    assert!(matches!(again.end, TurnEnd::Blocked { .. }));
    assert_eq!(again.approvable.len(), 1);
    assert_eq!(ran(), "touch ran.txt\ntouch ran.txt\n");

    // Nobody can approve what they are not shown in full.
    let hidden = ask(dir, &format!("ask print {SECRET}"), &[]).await;
    assert!(matches!(hidden.end, TurnEnd::Blocked { .. }));
    assert!(hidden.approvable.is_empty(), "{hidden:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn process_group_kills_grandchild_tree_and_drains_128kb_stderr_without_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = tokio::time::sleep(Duration::from_millis(500));
    let outcome = tokio::time::timeout(
        Duration::from_secs(15),
        run_turn(&mut None, spec(dir.path(), "noisy"), cancel),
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
    let error = run_turn(&mut None, spec(dir.path(), "crash"), pending())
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

fn log(dir: &Path) -> String {
    dir.join("log").to_str().unwrap().to_owned()
}

/// A spec whose fake records what it was sent.
fn logged(dir: &Path, mode: &str) -> (TurnSpec, Kept) {
    let (mut spec, outs) = spec_with(dir, mode);
    spec.env.push(("FAKE_TURNS_LOG".into(), log(dir).into()));
    (spec, outs)
}

fn sent(dir: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(log(dir) + ".sent").unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn external_retry_is_observed_and_cancel_targets_only_current_turn() {
    let dir = tempfile::tempdir().unwrap();
    for (mode, stays) in [("backoff", true), ("deaf", false)] {
        let _ = std::fs::remove_file(log(dir.path()) + ".sent");
        let mut runtime = None;
        let (spec, outs) = logged(dir.path(), mode);
        // Another turn's end arrives first; this one goes on until it is cancelled.
        let cancel = tokio::time::sleep(Duration::from_millis(500));
        let outcome = run_turn(&mut runtime, spec, cancel).await.unwrap();
        assert_eq!(outcome.end, TurnEnd::Cancelled);
        let progress: Vec<_> = host::all(outs)
            .into_iter()
            .filter_map(|out| match out {
                Out::Facts(facts) => Some(facts),
                _ => None,
            })
            .flatten()
            .map(|f| f["content"]["payload_json"].clone())
            .collect();
        assert_eq!(progress.len(), 1, "{progress:?}");
        assert_eq!(progress[0]["phase"], "progress");
        assert!(progress[0]["reason"].as_str().unwrap().contains("retrying"));
        // One prompt whatever the vendor retried, and a stop that names this turn.
        let mut expected = vec!["start", "prompt:create hello.txt", "interrupt:t1/u1"];
        // Codex leaves what it had put in the background to run on, unless it is told.
        if stays {
            expected.push("clean:t1");
        }
        assert_eq!(sent(dir.path()), expected);
        // Without the vendor's word that it stopped, its process does not survive.
        assert_eq!(runtime.is_some(), stays, "{mode}");
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_gets_the_moment_it_needs_to_end_a_command_in_a_group_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (spec, _outs) = logged(dir.path(), "apart");
    let cancel = tokio::time::sleep(Duration::from_millis(500));
    let outcome = run_turn(&mut None, spec, cancel).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Cancelled);
    let pids = std::fs::read(log(dir.path()) + ".pids").unwrap();
    let pids: serde_json::Value = serde_json::from_slice(&pids).unwrap();
    let command = pids["tool"].as_u64().unwrap() as u32;
    assert!(
        sei_worker::process::gone_within(command, Duration::from_secs(2)).await,
        "the command outlived the turn"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_prompt_is_unknown_and_a_changed_thread_is_sent_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (spec, _outs) = logged(dir.path(), "vanish");
    let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
    assert!(
        matches!(outcome.end, TurnEnd::Unknown { .. }),
        "{:?}",
        outcome.end
    );
    assert_eq!(sent(dir.path()), ["start", "prompt:create hello.txt"]);

    // The ID still resolves, but the thread no longer holds the last turn known to be in it.
    std::fs::remove_file(log(dir.path()) + ".sent").unwrap();
    std::fs::write(log(dir.path()) + ".changed", "").unwrap();
    let (mut spec, _outs) = logged(dir.path(), "edit");
    spec.resume_native_session_id = Some("t1".into());
    spec.last_turn_id = Some("u1".into());
    let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
    assert_eq!(outcome.not_sent, Some(NotSent::HistoryChanged));
    assert_eq!(sent(dir.path()), ["resume:t1"]);
}

/// Sei asks for the user, or that nobody is asked, but an organization's rules for Codex go first,
/// and Codex says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_thread_that_somebody_else_approves_for_is_sent_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let bot = dir.path().join("bots/b");
    std::fs::create_dir_all(&bot).unwrap();
    let cases = [
        (false, "reviewer", "auto_review"),
        (false, "reviewer", "unsaid"),
        (true, "policy", "on-request"),
        (true, "policy", "unsaid"),
        // Nobody is asked, so it does not matter who it would be.
        (true, "reviewer", "auto_review"),
    ];
    for (delegates, what, says) in cases {
        let place = if delegates { bot.as_path() } else { dir.path() };
        let told = format!("{}.{what}", log(place));
        std::fs::write(&told, says).unwrap();
        for (thread, opened) in [(None, "start"), (Some("t1"), "resume:t1")] {
            let _ = std::fs::remove_file(log(place) + ".sent");
            let (mut spec, _outs) = logged(place, "edit");
            spec.delegates = delegates;
            spec.resume_native_session_id = thread.map(Into::into);
            let why = match run_turn(&mut None, spec, pending()).await {
                Ok(outcome) => format!("{:?} {:?}", outcome.not_sent, outcome.end),
                Err(e) => e.to_string(),
            };
            let sent = sent(place);
            assert_eq!(sent[0], opened, "{what} {says}: {why}");
            if delegates && what == "reviewer" {
                assert!(sent[1].starts_with("prompt:"), "{sent:?} {why}");
                continue;
            }
            assert_eq!(sent.len(), 1, "{what} {says}: {sent:?}");
            assert!(why.contains("so nothing was sent"), "{why}");
        }
        std::fs::remove_file(told).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn project_instructions_come_after_the_users_own() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spec, _outs) = logged(dir.path(), "edit");
    spec.env.push(("FAKE_OWN".into(), "Be brief.".into()));
    spec.instructions = Some("Use tabs.".into());
    run_turn(&mut None, spec, pending()).await.unwrap();
    assert_eq!(sent(dir.path())[1], "instructions:Be brief.  Use tabs.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_says_why_and_a_command_nobody_saw_end_makes_it_unknown() {
    use sei_types::store::Cause::{self, *};
    let dir = tempfile::tempdir().unwrap();
    let status = |kind: &str, status: Option<u16>| json!({ "message": "x", "codexErrorInfo": { kind: { "httpStatusCode": status } } });
    let named = |name: &str| json!({ "message": "x", "codexErrorInfo": name });
    let cut = "Incomplete response returned, reason: max_output_tokens";
    let cases: Vec<(serde_json::Value, Option<Cause>)> = vec![
        (named("contextWindowExceeded"), Some(ContextFull)),
        // The answer was cut off. The conversation still fits.
        (
            json!({ "message": cut, "codexErrorInfo": "other" }),
            Some(OutputCut),
        ),
        (named("other"), None),
        (named("usageLimitExceeded"), Some(QuotaUsedUp)),
        (named("unauthorized"), Some(NotSignedIn)),
        (named("serverOverloaded"), Some(ServiceDown)),
        (
            status("responseTooManyFailedAttempts", Some(429)),
            Some(RateLimited),
        ),
        (status("httpConnectionFailed", Some(401)), Some(NotSignedIn)),
        (status("httpConnectionFailed", Some(400)), None),
        (
            status("responseStreamDisconnected", None),
            Some(ServiceDown),
        ),
        (json!({ "message": "x" }), None),
    ];
    for (error, cause) in cases {
        let (mut spec, _outs) = logged(dir.path(), "edit");
        spec.prompt = format!("fake:error {error}");
        let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
        assert!(matches!(outcome.end, TurnEnd::Failed { .. }), "{error}");
        assert_eq!(outcome.cause, cause, "{error}");
    }
    // Of two limits only the one that was reached says when it can go on.
    for (kind, known) in [("usageLimitExceeded", true), ("serverOverloaded", false)] {
        let (mut spec, _outs) = logged(dir.path(), "edit");
        let mut error = named(kind);
        error["resetsIn"] = json!(900);
        spec.prompt = format!("fake:error {error}");
        let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
        let rest = (outcome.retry_at).map(|at| at - jiff::Timestamp::now().as_second());
        assert_eq!(
            rest.is_some_and(|s| (880..=900).contains(&s)),
            known,
            "{rest:?}"
        );
    }
    // The connection broke while a command ran: it may have published.
    let (mut spec, _outs) = logged(dir.path(), "edit");
    spec.rollover = Some(false);
    spec.prompt = format!("fake:open {}", status("responseStreamDisconnected", None));
    let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
    let TurnEnd::Unknown { reason } = &outcome.end else {
        panic!("{:?}", outcome.end);
    };
    assert!(reason.contains("nothing was run again"), "{reason}");
    assert_eq!(outcome.cause, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_thread_is_left_for_a_new_one_once_and_never_after_the_turn_did_something() {
    use sei_types::store::Cause;
    let full = json!({ "message": "no room", "codexErrorInfo": "contextWindowExceeded" });
    let error = format!("fake:error {full}");
    let acted = format!("fake:acted {full}");
    let cut = r#"fake:error {"message":"reason: max_output_tokens","codexErrorInfo":"other"}"#;
    let (once, no) = (Some(false), None);
    // The prompt, whether it may go on by itself, whether it resumes, and the threads it reached.
    for (prompt, rollover, resumes, reached) in [
        ("fake:full", once, true, vec!["resume:t1", "start"]),
        // The new thread is full too: no third try.
        (&error, once, true, vec!["resume:t1", "start"]),
        (&acted, once, true, vec!["resume:t1"]),
        (cut, once, true, vec!["resume:t1"]),
        // Only the user may decide it, or there is no older thread to leave.
        (&error, no, true, vec!["resume:t1"]),
        (&error, once, false, vec!["start"]),
        // Asked to leave a thread that got too long.
        ("fake:edit", Some(true), true, vec!["start"]),
        (&error, Some(true), true, vec!["start"]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        // An earlier process started the first thread.
        std::fs::write(log(dir.path()) + ".sent", "start\n").unwrap();
        let (mut spec, outs) = logged(dir.path(), "edit");
        spec.prompt = prompt.into();
        spec.rollover = rollover;
        spec.resume_native_session_id = resumes.then(|| "t1".into());
        let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
        let sent = sent(dir.path());
        let threads: Vec<_> = (sent[1..].iter())
            .filter(|l| !l.starts_with("prompt:"))
            .collect();
        assert_eq!(threads, reached.iter().collect::<Vec<_>>(), "{prompt}");
        let prompts = sent.iter().filter(|l| l.starts_with("prompt:")).count();
        assert_eq!(prompts, reached.len().min(2), "{prompt}");
        let left = resumes && *reached.last().unwrap() == "start";
        assert_eq!(outcome.left_native_session.as_deref(), left.then_some("t1"));
        let thread = if reached == ["resume:t1"] { "t1" } else { "t2" };
        assert_eq!(
            outcome.native_session_id.as_deref(),
            Some(thread),
            "{prompt}"
        );
        if matches!(prompt, "fake:full" | "fake:edit") {
            assert_eq!((outcome.end, outcome.cause), (TurnEnd::Completed, None));
        } else if prompt != cut {
            assert_eq!(outcome.cause, Some(Cause::ContextFull), "{prompt}");
        }
        // The daemon is told which of the threads replaces another.
        let opened: Vec<_> = host::all(outs)
            .into_iter()
            .filter_map(|out| match out {
                Out::Opened(opened, _) => Some((opened.resumed, opened.rollover)),
                _ => None,
            })
            .collect();
        let expected: Vec<_> = (reached.iter())
            .map(|r| (*r == "resume:t1", *r == "start" && left))
            .collect();
        assert_eq!(opened, expected, "{prompt}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_counts_only_its_own_tokens_of_a_thread_that_adds_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let mut turn = async |counts: serde_json::Value| {
        let (mut spec, _outs) = logged(dir.path(), "edit");
        spec.prompt = format!("fake:used {counts}");
        let outcome = run_turn(&mut runtime, spec, pending()).await.unwrap();
        outcome.usage.unwrap()
    };
    let usage = turn(json!([
        { "total": [420, 300, 50], "last": [420, 300, 50], "window": 1000 },
        { "total": [900, 700, 80], "last": [480, 400, 30], "window": 1000 },
    ]))
    .await;
    assert_eq!(
        (usage.input_tokens, usage.cached_tokens, usage.output_tokens),
        (Some(900), Some(700), Some(80))
    );
    // Codex names no price, and the last request says how full the thread is.
    assert_eq!(usage.cost_microusd, None);
    assert_eq!(
        (usage.context_tokens, usage.context_window),
        (Some(510), Some(1000))
    );
    let usage = turn(json!([{ "total": [1400, 1100, 90], "last": [500, 400, 10] }])).await;
    assert_eq!(
        (usage.input_tokens, usage.output_tokens),
        (Some(500), Some(10))
    );
    assert_eq!(usage.context_window, None);
    let usage = turn(json!([])).await;
    assert_eq!((usage.input_tokens, usage.context_tokens), (None, None));
    runtime.unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_ends_when_the_model_takes_too_long_and_a_tool_is_none_of_its_time() {
    let ends = async |mode: &str, answer: u64, turn: u64, rounds: u32| {
        let dir = tempfile::tempdir().unwrap();
        let (mut spec, _) = logged(dir.path(), mode);
        spec.limits = TurnLimits {
            answer_seconds: answer.try_into().unwrap(),
            turn_seconds: turn.try_into().unwrap(),
            rounds: rounds.try_into().unwrap(),
        };
        let mut runtime = None;
        let outcome = run_turn(&mut runtime, spec, pending()).await.unwrap();
        assert!(runtime.is_none(), "{mode} left its process");
        // Asked to stop once, and nothing was sent again.
        let mut sent = sent(dir.path());
        sent.retain(|sent| !sent.starts_with("clean:"));
        assert_eq!(sent.len(), 3, "{sent:?}");
        (outcome.cause, format!("{:?}", outcome.end))
    };
    // Whether the harness confirms it or not.
    for mode in ["backoff", "deaf"] {
        let (cause, end) = ends(mode, 1, 60, 9).await;
        assert_eq!(cause, Some(Cause::TimedOut), "{end}");
        assert!(end.starts_with("Failed"), "{end}");
        assert!(end.contains("more than 1 seconds to answer"), "{end}");
    }
    // The command that runs is not waited for longer than a turn may take, and nobody saw what
    // it did.
    let (cause, end) = ends("hang", 1, 3, 9).await;
    assert_eq!(cause, None, "{end}");
    assert!(end.starts_with("Unknown"), "{end}");
    assert!(end.contains("the turn took more than 3 seconds"), "{end}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_41st_request_to_the_model_ends_a_turn_however_many_tools_an_answer_calls() {
    // Codex reports a request only when its answer and tools are done, and asks again at once.
    // So the one too many is on its way when it is stopped, but none of its tools start.
    for mode in ["calls", "uncounted"] {
        for (calls, tools) in [(40, 39 * 3), (41, 40 * 3)] {
            let dir = tempfile::tempdir().unwrap();
            let (spec, _) = logged(dir.path(), mode);
            std::fs::write(format!("{}.calls", log(dir.path())), calls.to_string()).unwrap();
            let mut runtime = None;
            let outcome = run_turn(&mut runtime, spec, pending()).await.unwrap();
            if let Some(runtime) = runtime {
                runtime.stop().await;
            }
            let sent = sent(dir.path());
            let count = |what: &str| sent.iter().filter(|s| s.starts_with(what)).count();
            assert_eq!(outcome.observed_tools.len(), tools, "{mode} {calls}");
            assert_eq!((count("asked"), count("prompt:")), (calls, 1), "{mode}");
            if calls == 40 {
                assert_eq!((outcome.end, outcome.cause), (TurnEnd::Completed, None));
                continue;
            }
            let end = format!("{:?}", outcome.end);
            assert!(end.starts_with("Failed"), "{mode}: {end}");
            assert!(end.contains("more than 40 times"), "{mode}: {end}");
            assert_eq!(outcome.cause, Some(Cause::TooLong));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_the_host_refuses_is_not_sent_and_the_host_learns_who_pays() {
    for (provider, plan) in [("openai", true), ("gateway", false)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut spec, _) = logged(dir.path(), "edit");
        std::fs::write(format!("{}.provider", log(dir.path())), provider).unwrap();
        let refused = Handover {
            refused: Some(Refused {
                why: Limit::OverBudget,
                reason: "used up".into(),
            }),
            ..Handover::default()
        };
        let (out, outs) = tokio::sync::mpsc::channel(1024);
        spec.out = out;
        let outs = host::host(outs, Some(refused), None);
        let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
        assert_eq!(outcome.not_sent, Some(NotSent::OverBudget));
        let reason = "used up".into();
        assert_eq!(outcome.end, TurnEnd::Failed { reason });
        assert!(!sent(dir.path()).iter().any(|s| s.starts_with("prompt")));
        let paid = host::all(outs).into_iter().find_map(|out| match out {
            Out::Opened(opened, _) => Some(opened.subscription),
            _ => None,
        });
        assert_eq!(paid, Some(plan), "{provider}");
    }
}

/// Codex itself takes any word and says it back.
#[tokio::test(flavor = "multi_thread")]
async fn an_effort_that_the_model_does_not_take_is_sent_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ask = |model: Option<&str>, effort: &str, thread: Option<&str>| {
        let _ = std::fs::remove_file(log(dir.path()) + ".sent");
        let (mut spec, outs) = logged(dir.path(), "edit");
        spec.model = model.map(Into::into);
        spec.effort = Some(effort.into());
        spec.resume_native_session_id = thread.map(Into::into);
        async move { (run_turn(&mut None, spec, pending()).await, outs) }
    };
    for thread in [None, Some("t1")] {
        let outcome = ask(None, "high", thread).await.0.unwrap();
        assert_eq!(outcome.end, TurnEnd::Completed);
        assert!(sent(dir.path()).contains(&"effort:high".into()));
        for (model, effort, why) in [
            (None, "xhigh", "`gpt-fake` takes only low, high"),
            (Some("gpt-old"), "high", "`gpt-old` takes only low"),
            (Some("gpt-odd"), "low", "does not say what `gpt-odd` takes"),
        ] {
            let said = format!("{:?}", ask(model, effort, thread).await.0);
            assert!(said.contains(why), "{said}");
            let sent = sent(dir.path());
            assert!(!sent.iter().any(|s| s.starts_with("prompt:")), "{sent:?}");
        }
    }
}
