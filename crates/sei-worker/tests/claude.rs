//! The Claude Code driver against a fake `claude` that sends the frames the real one does:
//! what ends a turn, what goes on after it, and what is never sent twice.
#![cfg(unix)]
mod host;
use sei_worker::{
    harness::{
        Engine, NotSent, Out, PendingKind, Runtime, TurnEnd, TurnLimits, TurnSpec, run_turn,
    },
    policy::Policy,
    process::clean_env,
    stream::Redactor,
};
use serde_json::{Value, json};
use std::{ffi::OsString, fs, future::pending, path::Path, time::Duration};

fn spec(dir: &Path, prompt: &str) -> (TurnSpec, tokio::sync::mpsc::UnboundedReceiver<Out>) {
    let (out, outs) = tokio::sync::mpsc::channel(1024);
    let host = [
        ("HOME", std::env::var("HOME").unwrap()),
        ("PATH", std::env::var("PATH").unwrap()),
        ("FAKE_TURNS_LOG", log(dir)),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    fs::create_dir_all(dir.join("work")).unwrap();
    let spec = TurnSpec {
        attached: Vec::new(),
        also: Vec::new(),
        delegates: false,
        reads: false,
        aside: false,
        engine: Engine::Claude,
        launch: None,
        instructions: Some("Answer in English.".into()),
        last_turn_id: None,
        returning_to: None,
        rollover: None,
        model: None,
        effort: None,
        program: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-claude.py"),
        cwd: dir.join("work"),
        prompt: prompt.into(),
        resume_native_session_id: None,
        env: clean_env(host, &["FAKE_TURNS_LOG".into()], "run-1"),
        policy: Policy::default(),
        limits: TurnLimits::default(),
        allow: Vec::new(),
        capture: Default::default(),
        proxy: None,
        redactor: Redactor::new([]),
        out,
        steer: Default::default(),
    };
    (
        spec,
        host::host(outs, Some(Default::default()), Some(Default::default())),
    )
}

fn log(dir: &Path) -> String {
    dir.join("log").to_str().unwrap().to_owned()
}

fn sent(dir: &Path) -> Vec<String> {
    let text = fs::read_to_string(log(dir) + ".sent").unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

fn facts(outs: tokio::sync::mpsc::UnboundedReceiver<Out>) -> Vec<Value> {
    let mut all = Vec::new();
    for out in host::all(outs) {
        if let Out::Facts(batch) = out {
            all.extend(batch);
        }
    }
    all
}

fn kinds(facts: &[Value]) -> Vec<&str> {
    let kind = |f: &'_ Value| f["content"]["kind"].as_str().unwrap().to_owned();
    facts.iter().map(|f| kind(f).leak() as &str).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn turns_share_one_process_and_only_the_prompts_own_result_ends_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (first, outs) = spec(dir.path(), "fake:edit");
    let outcome = run_turn(&mut runtime, first, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert_eq!(outcome.message, "done");
    assert_eq!(outcome.observed_tools, ["Write"]);
    assert!(outcome.changed_files[0].ends_with("work/hello.txt"));
    let edit = facts(outs);
    assert_eq!(
        kinds(&edit),
        ["tool.call", "tool.result", "message.assistant"]
    );
    assert!(
        edit.iter()
            .all(|f| f["turn_id"] == outcome.turn_id.as_deref().unwrap())
    );

    // Claude Code's own retry and compaction are recorded; the end of something else, sent
    // in between, is not this turn's end.
    let (second, outs) = spec(dir.path(), "fake:retry");
    let outcome = run_turn(&mut runtime, second, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert_eq!(outcome.message, "after the summary");
    let seen = facts(outs);
    assert_eq!(
        kinds(&seen),
        [
            "execution.observed",
            "message.assistant",
            "compaction",
            "message.assistant"
        ]
    );
    assert_eq!(seen[0]["content"]["payload_json"]["phase"], "progress");
    assert_eq!(
        sent(dir.path()),
        [
            "start",
            "instructions:Answer in English.",
            "prompt:fake:edit",
            "prompt:fake:retry"
        ]
    );
    runtime.take().unwrap().stop().await;
}

/// Wait for the runtime to say something about its background work.
async fn idle(runtime: &mut Option<Runtime>) -> Vec<Value> {
    let next = runtime.as_mut().unwrap().idle();
    let next = tokio::time::timeout(Duration::from_secs(5), next).await;
    next.expect("no word on the background work")
        .expect("Claude Code left")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_outlives_the_reply_and_its_end_is_reported_when_it_comes() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (turn, _outs) = spec(dir.path(), "fake:leave");
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    let left: Vec<_> = outcome.pending.iter().map(|p| (p.kind, &*p.what)).collect();
    assert_eq!(left, [(PendingKind::BgShell, "make watch")]);

    fs::write(log(dir.path()) + ".go", "").unwrap();
    let mut seen = Vec::new();
    while !runtime.as_ref().unwrap().pending().is_empty() || seen.len() < 2 {
        seen.extend(idle(&mut runtime).await);
    }
    // The command's end, then what Claude Code said about it on its own.
    assert_eq!(kinds(&seen), ["execution.observed", "message.assistant"]);
    let end = &seen[0]["content"]["payload_json"];
    assert_eq!(
        (&end["tool_call_id"], &end["phase"], &end["outcome"]),
        (&"t2".into(), &"settled".into(), &"succeeded".into())
    );
    assert!(seen.iter().all(|f| f["turn_id"].is_null()));
    runtime.take().unwrap().stop().await;

    // Stopped with the command running: nobody saw how it ended, and nothing says it did.
    let dir = tempfile::tempdir().unwrap();
    let (turn, _outs) = spec(dir.path(), "fake:leave");
    run_turn(&mut runtime, turn, pending()).await.unwrap();
    let lost = runtime.take().unwrap().stop().await;
    let lost = &lost[0]["content"]["payload_json"];
    assert_eq!(
        (&lost["phase"], &lost["outcome"]),
        (&"observation_lost".into(), &"unknown".into())
    );
}

/// Claude Code asks about every command that it cannot read beforehand, and nobody answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_cannot_be_read_runs_only_where_the_sandbox_holds_every_command() {
    let cases = [
        (json!({}), true),
        (
            json!({ "permissions": { "allow": ["Bash"], "deny": ["Read(./.env)"] } }),
            true,
        ),
        (
            json!({ "sandbox": { "excludedCommands": ["make"] } }),
            false,
        ),
        (
            json!({ "sandbox": { "enabledPlatforms": ["windows"] } }),
            false,
        ),
        (
            json!({ "permissions": { "ask": ["Bash(git push:*)"] } }),
            false,
        ),
        (json!({ "permissions": { "deny": ["Bash(rm:*)"] } }), false),
        (
            json!({ "permissions": { "ask": ["mcp__notes__add"] } }),
            true,
        ),
        (
            json!({ "permissions": { "ask": ["Read(~/notes/**)"] } }),
            false,
        ),
        (json!({ "permissions": { "ask": ["Edit"] } }), false),
        (
            json!({ "sandbox": { "filesystem": { "disabled": true } } }),
            false,
        ),
        (json!({ "sandbox": { "limits": "network" } }), false),
        (
            json!({ "managed": { "sandbox": { "autoAllowBashIfSandboxed": false } } }),
            false,
        ),
        // Then it does say what is the matter.
        (json!({ "asks": { "blocked_path": "/elsewhere" } }), false),
        (
            json!({ "asks": { "matched_ask_rule": { "source": "session", "tool_name": "Bash" } } }),
            false,
        ),
        (
            json!({ "asks": { "input": { "command": "make", "dangerouslyDisableSandbox": true } } }),
            false,
        ),
    ];
    for (settings, runs) in cases {
        let dir = tempfile::tempdir().unwrap();
        fs::write(log(dir.path()) + ".settings", settings.to_string()).unwrap();
        let mut runtime = None;
        let (turn, _outs) = spec(dir.path(), "fake:unsure");
        let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
        match runs {
            true => assert_eq!(outcome.end, TurnEnd::Completed, "{settings}"),
            false => assert!(
                matches!(outcome.end, TurnEnd::Blocked { .. }),
                "{settings}: {:?}",
                outcome.end
            ),
        }
        assert_eq!(dir.path().join("work/ran.txt").exists(), runs, "{settings}");
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
    }
}

/// A shell's startup file can connect somewhere, and then every command does.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_wants_the_network_does_not_get_it_and_the_turn_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (turn, _outs) = spec(dir.path(), "fake:connect");
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert!(sent(dir.path()).contains(&"answer:deny".to_owned()));
    runtime.unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turn_leaves_the_session_usable_and_a_refused_request_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (turn, _outs) = spec(dir.path(), "fake:hang");
    let cancel = tokio::time::sleep(Duration::from_millis(500));
    let outcome = run_turn(&mut runtime, turn, cancel).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Cancelled);
    assert!(runtime.is_some(), "Claude Code confirmed the interrupt");
    let (turn, _outs) = spec(dir.path(), "fake:ask");
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    let TurnEnd::Blocked { requests } = outcome.end else {
        panic!("{:?}", outcome.end);
    };
    assert!(requests[0].contains("touch ran.txt"), "{requests:?}");
    assert!(runtime.is_none());
    let said = sent(dir.path());
    assert_eq!(said.iter().filter(|s| *s == "start").count(), 1);
    // Whether the "no" or the interrupt got there first.
    assert!(!dir.path().join("work/ran.txt").exists(), "{said:?}");

    // Once somebody approved exactly that, it is done.
    let [asked] = &outcome.approvable[..] else {
        panic!("{:?}", outcome.approvable);
    };
    assert_eq!(asked.tool, "Bash");
    let (mut turn, _outs) = spec(dir.path(), "fake:ask");
    turn.allow = vec![asked.sha256.clone()];
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert!(sent(dir.path()).contains(&"answer:allow".into()));
    assert!(dir.path().join("work/ran.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_with_an_unknown_fate_is_not_sent_again_and_a_lost_session_gets_none() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (turn, _outs) = spec(dir.path(), "fake:vanish");
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert!(
        matches!(outcome.end, TurnEnd::Unknown { .. }),
        "{:?}",
        outcome.end
    );
    assert!(runtime.is_none() && outcome.not_sent.is_none());

    fs::write(log(dir.path()) + ".refuse", "").unwrap();
    let (mut turn, _outs) = spec(dir.path(), "fake:edit");
    turn.resume_native_session_id = outcome.native_session_id;
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert_eq!(
        outcome.not_sent,
        Some(NotSent::NativeSessionGone),
        "{outcome:?}"
    );
    let prompts: Vec<_> = sent(dir.path())
        .into_iter()
        .filter(|s| s.starts_with("prompt:"))
        .collect();
    assert_eq!(prompts, ["prompt:fake:vanish"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_user_has_to_install_for_claude_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let why = "Sandbox required but unavailable: socat not installed";
    fs::write(log(dir.path()) + ".refuse", why).unwrap();
    let (turn, _outs) = spec(dir.path(), "fake:edit");
    let refused = run_turn(&mut None, turn, pending()).await.unwrap_err();
    assert_eq!(refused.to_string(), why);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_pays_only_when_no_key_does() {
    for (payer, plan) in [
        (
            json!({ "subscriptionType": "max", "apiKeySource": "none" }),
            true,
        ),
        (
            json!({ "subscriptionType": "max", "apiKeySource": "ANTHROPIC_API_KEY" }),
            false,
        ),
        (json!({ "apiKeySource": "ANTHROPIC_API_KEY" }), false),
        (json!({}), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (turn, outs) = spec(dir.path(), "fake:edit");
        fs::write(log(dir.path()) + ".payer", payer.to_string()).unwrap();
        run_turn(&mut None, turn, pending()).await.unwrap();
        let paid = host::all(outs).into_iter().find_map(|out| match out {
            Out::Opened(opened, _) => Some(opened.subscription),
            _ => None,
        });
        assert_eq!(paid, Some(plan), "{payer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_says_why_and_what_every_model_used_is_added_up() {
    use sei_types::store::Cause::*;
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    for (how, cause) in [
        (
            r#"{"error":"rate_limit","api_error_status":429}"#,
            Some(RateLimited),
        ),
        (
            r#"{"error":"billing_error","api_error_status":400}"#,
            Some(QuotaUsedUp),
        ),
        (
            r#"{"error":"authentication_failed","api_error_status":401}"#,
            Some(NotSignedIn),
        ),
        (
            r#"{"error":"max_output_tokens","terminal_reason":"completed"}"#,
            Some(OutputCut),
        ),
        (
            r#"{"error":"invalid_request","terminal_reason":"prompt_too_long"}"#,
            Some(ContextFull),
        ),
        (
            r#"{"error":"unknown","api_error_status":503}"#,
            Some(ServiceDown),
        ),
        (
            r#"{"error":"invalid_request","api_error_status":400}"#,
            None,
        ),
    ] {
        let (turn, _outs) = spec(dir.path(), &format!("fake:error {how}"));
        let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
        assert!(matches!(outcome.end, TurnEnd::Failed { .. }), "{how}");
        assert_eq!(outcome.cause, cause, "{how}");
    }
    // It can go on when a limit it has reached is over, not when it was only warned of one.
    for (limit, known) in [("rejected", true), ("allowed_warning", false)] {
        let how = json!({ "error": "rate_limit", "api_error_status": 429, "limit": limit, "resetsIn": 900 });
        let (turn, _outs) = spec(dir.path(), &format!("fake:error {how}"));
        let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
        let rest = outcome
            .retry_at
            .map(|at| at - jiff::Timestamp::now().as_second());
        assert_eq!(
            rest.is_some_and(|s| (880..=900).contains(&s)),
            known,
            "{rest:?}"
        );
        assert!(known || rest.is_none());
    }
    let (turn, _outs) = spec(dir.path(), "fake:used");
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    let usage = outcome.usage.unwrap();
    assert_eq!(usage.input_tokens, Some(1000));
    assert_eq!(
        (usage.cached_tokens, usage.output_tokens),
        (Some(720), Some(105))
    );
    assert_eq!(usage.cost_microusd, Some(2200));
    // The last request and its answer are what the thread now takes up.
    assert_eq!(
        (usage.context_tokens, usage.context_window),
        (Some(620), Some(200_000))
    );
    runtime.unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_stops_before_the_41st_request_and_repeated_requests_count() {
    for (mode, calls, tools) in [
        ("calls", 40, 39 * 3),
        ("calls", 41, 40 * 3),
        ("repeats", 40, 0),
        ("repeats", 41, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(log(dir.path()) + ".calls", calls.to_string()).unwrap();
        let mut runtime = None;
        let (spec, _outs) = spec(dir.path(), &format!("fake:{mode}"));
        let outcome = run_turn(&mut runtime, spec, pending()).await.unwrap();
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
        let sent = sent(dir.path());
        let count = |what: &str| sent.iter().filter(|s| s.starts_with(what)).count();
        assert_eq!(outcome.observed_tools.len(), tools, "{mode} {calls}");
        assert_eq!(count("prompt:"), 1);
        if calls == 40 {
            assert_eq!(outcome.end, TurnEnd::Completed, "{mode}");
            assert_eq!(count("interrupt"), 0, "{mode}: stopped within its limit");
            continue;
        }
        // Nothing was running, so nothing is unknown.
        let end = format!("{:?}", outcome.end);
        assert!(end.contains("the turn asked the model"), "{mode}: {end}");
        assert!(end.starts_with("Failed"), "{mode}: {end}");
        assert_eq!(
            outcome.cause,
            Some(sei_types::store::Cause::TooLong),
            "{mode}: {end}"
        );
        // Claude Code knows the limit. What it repeats on its own is seen only once it is asked.
        let (asked, stopped) = [(40, 0), (41, 1)][usize::from(mode == "repeats")];
        assert_eq!((count("asked"), count("interrupt")), (asked, stopped));
    }
}

/// It would take another effort without a word.
#[tokio::test(flavor = "multi_thread")]
async fn an_effort_that_would_not_be_used_is_sent_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for (effort, prompts) in [("low", 1), ("max", 1)] {
        let (mut turn, _outs) = spec(dir.path(), "fake:edit");
        turn.effort = Some(effort.into());
        let mut runtime = None;
        let outcome = run_turn(&mut runtime, turn, pending()).await;
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
        assert_eq!(
            sent(dir.path())
                .iter()
                .filter(|s| s.starts_with("prompt:"))
                .count(),
            prompts
        );
        match (effort, outcome) {
            ("low", outcome) => assert_eq!(outcome.unwrap().end, TurnEnd::Completed),
            (_, outcome) => {
                let why = outcome.unwrap_err().to_string();
                assert!(why.contains(r#"would use `medium`"#), "{why}");
            }
        }
    }
}
