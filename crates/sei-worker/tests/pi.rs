//! The Pi driver against a fake `pi` that sends the frames Pi 1.5.0 does: no prompt without the
//! file gate, no file beyond the workspace, and nothing of one turn in another.
#![cfg(unix)]
mod host;
use sei_worker::{
    harness::{Engine, NotSent, Out, TurnEnd, TurnLimits, TurnOutcome, TurnSpec, run_turn},
    policy::Policy,
    process::clean_env,
    stream::Redactor,
};
use serde_json::{Value, json};
use std::{ffi::OsString, fs, future::pending, os::unix::fs::symlink, path::Path, time::Duration};
use tokio::sync::mpsc::UnboundedReceiver as Receiver;

fn spec(dir: &Path, prompt: &str) -> (TurnSpec, Receiver<Out>) {
    let (out, outs) = tokio::sync::mpsc::channel(1024);
    fs::create_dir_all(dir.join("work")).unwrap();
    fs::create_dir_all(dir.join("tmp")).unwrap();
    let host = [
        ("HOME", dir.to_str().unwrap().to_owned()),
        ("PATH", std::env::var("PATH").unwrap()),
        ("TMPDIR", dir.join("tmp").to_str().unwrap().to_owned()),
        ("FAKE_TURNS_LOG", log(dir)),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    let spec = TurnSpec {
        attached: Vec::new(),
        also: Vec::new(),
        delegates: false,
        reads: false,
        aside: false,
        engine: Engine::Pi,
        launch: None,
        instructions: Some("Answer in English.".into()),
        last_turn_id: None,
        returning_to: None,
        rollover: None,
        model: None,
        effort: None,
        program: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-pi.py"),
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

fn sent(dir: &Path, prefix: &str) -> Vec<String> {
    let text = fs::read_to_string(log(dir) + ".sent").unwrap_or_default();
    let lines = text.lines().filter_map(|line| line.strip_prefix(prefix));
    lines.map(str::to_owned).collect()
}

fn facts(outs: Receiver<Out>) -> Vec<Value> {
    let mut all = Vec::new();
    for out in host::all(outs) {
        if let Out::Facts(batch) = out {
            all.extend(batch);
        }
    }
    all
}

fn of<'a>(facts: &'a [Value], kind: &str) -> Vec<&'a Value> {
    let picked = facts.iter().filter(|f| f["content"]["kind"] == kind);
    picked.map(|f| &f["content"]["payload_json"]).collect()
}

/// One turn on a process of its own.
async fn once(dir: &Path, prompt: &str) -> (TurnOutcome, Vec<Value>) {
    let mut runtime = None;
    let (turn, outs) = spec(dir, prompt);
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    if let Some(runtime) = runtime {
        runtime.stop().await;
    }
    // The gate's folder goes with the process.
    assert_eq!(fs::read_dir(dir.join("tmp")).unwrap().count(), 0);
    (outcome, facts(outs))
}

fn files(calls: Value) -> String {
    format!("fake:files {calls}")
}

#[tokio::test(flavor = "multi_thread")]
async fn no_prompt_is_sent_unless_the_gate_and_only_the_gate_offers_tools() {
    for wrong in ["no-gate", "extra-tool", "extra-command", "mute"] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(log(dir.path()) + ".break", wrong).unwrap();
        let (outcome, facts) = once(dir.path(), "hello").await;
        let TurnEnd::Failed { reason } = &outcome.end else {
            panic!("{wrong}: {:?}", outcome.end);
        };
        assert!(reason.contains("gate"), "{wrong}: {reason}");
        assert_eq!(outcome.not_sent, Some(NotSent::Unavailable), "{wrong}");
        assert!(sent(dir.path(), "prompt:").is_empty() && facts.is_empty());
    }
    // Checked again before every prompt, also on a process that passed before.
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (turn, _outs) = spec(dir.path(), "first");
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    fs::write(log(dir.path()) + ".break", "extra-tool").unwrap();
    let (turn, _outs) = spec(dir.path(), "second");
    let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert!(outcome.not_sent.is_some() && runtime.is_none());
    assert_eq!(sent(dir.path(), "prompt:"), ["first"]);
    assert_eq!(sent(dir.path(), "start").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_answers_what_the_model_looks_up_and_no_copy_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let calls = json!([
        ["sei_diary_read", { "limit": 1 }],
        ["sei_diary_read", { "session_id": "other" }],
        ["sei_diary_event_payload", { "event_id": "e", "tail": 5 }],
    ]);
    let (outcome, facts) = once(dir.path(), &files(calls)).await;
    assert_eq!(outcome.end, TurnEnd::Completed, "a refusal is an answer");
    assert_eq!(
        sent(dir.path(), "sei_diary_"),
        [
            r#"read:ok:RECALLED {"limit":1}"#,
            "read:refused:SCOPE_FORBIDDEN: only its own",
            r#"event_payload:ok:RECALLED {"event_id":"e","tail":5}"#,
        ]
    );
    assert_eq!(of(&facts, "tool.result").len(), 3);
    assert!(!json!(facts).to_string().contains("RECALLED"));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_are_read_and_changed_only_inside_the_workspace_and_never_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    fs::create_dir_all(work.join(".git")).unwrap();
    fs::create_dir(work.join("src")).unwrap();
    fs::write(work.join(".git/config"), "url = secret").unwrap();
    fs::write(work.join("sei.json"), "{}").unwrap();
    fs::write(work.join("src/a.txt"), "one\ntwo\n").unwrap();
    fs::write(dir.path().join("outside.txt"), "outside").unwrap();
    fs::hard_link(dir.path().join("outside.txt"), work.join("hard.txt")).unwrap();
    symlink(dir.path(), work.join("up")).unwrap();
    symlink(dir.path().join("outside.txt"), work.join("link.txt")).unwrap();
    symlink(dir.path().join("made.txt"), work.join("dangling.txt")).unwrap();
    let fifo = work.join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());

    let inside = work.join("src/a.txt");
    let write = |path: &str| json!(["sei_write", { "path": path, "content": "x" }]);
    let read = |path: &str| json!(["sei_read", { "path": path }]);
    let edit = |old: &str| json!(["sei_edit", { "path": "src/a.txt", "old": old, "new": "2" }]);
    let calls = json!([
        ["sei_list", {}],
        read(inside.to_str().unwrap()),
        edit("two"),
        edit("missing"),
        write("new/deep/b.txt"),
        write("hard.txt"),
        // Refused without ending the turn.
        read("link.txt"),
        read("up/outside.txt"),
        write("link.txt"),
        write("up/made.txt"),
        write("dangling.txt"),
        read("pipe"),
        write("pipe"),
        read(".git/config"),
        read(".GIT/config"),
        write("src/../.git/hooks/x"),
        write("\u{17f}ei.json"),
        write(".g\u{200c}it/config"),
        write("sub/.claude/settings.json"),
        read("sei.json"),
    ]);
    let (outcome, facts) = once(dir.path(), &files(calls)).await;
    assert_eq!(outcome.end, TurnEnd::Completed, "{outcome:?}");
    let got = sent(dir.path(), "sei_");
    let ok: Vec<bool> = got.iter().map(|line| line.contains(":ok:")).collect();
    let expected = [
        true, true, true, false, true, true, false, false, false, false, false, false, false,
        false, false, false, false, false, false, true,
    ];
    assert_eq!(ok, expected, "{got:#?}");
    assert_eq!(
        got[0],
        "list:ok:.git/ dangling.txt@ hard.txt link.txt@ pipe sei.json src/ up@"
    );
    assert_eq!(fs::read_to_string(&inside).unwrap(), "one\n2\n");
    assert_eq!(
        fs::read_to_string(work.join("new/deep/b.txt")).unwrap(),
        "x"
    );
    // The other name of a replaced file still has its text.
    let outside = fs::read_to_string(dir.path().join("outside.txt")).unwrap();
    assert_eq!(outside, "outside");
    assert!(!dir.path().join("made.txt").exists());
    assert_eq!(fs::read_to_string(work.join("sei.json")).unwrap(), "{}");
    assert_eq!(
        outcome.changed_files,
        ["src/a.txt", "new/deep/b.txt", "hard.txt"]
    );
    let left = fs::read_dir(&work).unwrap().flatten();
    assert!(
        !left
            .into_iter()
            .any(|e| e.file_name().to_string_lossy().starts_with(".sei-"))
    );
    assert_eq!(of(&facts, "tool.call").len(), 20);
    let failed = of(&facts, "tool.result");
    assert_eq!(failed.iter().filter(|r| r["is_error"] == true).count(), 14);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_an_unknown_tool_or_a_path_outside_ends_the_turn_as_blocked() {
    for (call, named) in [
        (json!(["bash", { "command": "touch ran" }]), "touch ran"),
        (json!(["mcp__x__run", {}]), "mcp__x__run"),
        (json!(["codemode", { "code": "1" }]), "codemode"),
        (json!(["sei_read", { "path": "/etc/hosts" }]), "/etc/hosts"),
        (
            json!(["sei_write", { "path": "a/../../x", "content": "" }]),
            "a/../../x",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, _) = once(dir.path(), &files(json!([call]))).await;
        let TurnEnd::Blocked { requests } = &outcome.end else {
            panic!("{call}: {:?}", outcome.end);
        };
        assert!(requests[0].contains(named), "{requests:?}");
        assert!(!dir.path().join("x").exists());
    }
    let dir = tempfile::tempdir().unwrap();
    let (outcome, _) = once(dir.path(), "fake:crashed-gate").await;
    assert!(matches!(outcome.end, TurnEnd::Blocked { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_announced_call_of_the_running_turn_reaches_a_file_and_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let (outcome, _) = once(dir.path(), "fake:forged").await;
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert_eq!(
        sent(dir.path(), "forged:"),
        ["(False, 'not authorized')"; 3]
    );
    let work = dir.path().join("work");
    assert!(work.join("once.txt").exists() && !work.join("forged.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turn_changes_nothing_more_and_the_next_one_is_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (turn, outs) = spec(dir.path(), "fake:hang");
    let cancel = tokio::time::sleep(Duration::from_millis(700));
    let outcome = run_turn(&mut runtime, turn, cancel).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Cancelled);
    assert!(runtime.is_some(), "Pi confirmed the abort");
    assert!(!dir.path().join("work/late.txt").exists());
    assert_eq!(of(&facts(outs), "message.assistant").len(), 1);

    // The late response of an older command, Pi's own retry and a compaction are not its end.
    let (turn, outs) = spec(dir.path(), "fake:noise");
    let next = run_turn(&mut runtime, turn, pending()).await.unwrap();
    assert_eq!(next.end, TurnEnd::Completed);
    assert_eq!(next.message, "after the summary");
    assert_ne!(next.turn_id, outcome.turn_id);
    let seen = facts(outs);
    assert_eq!(of(&seen, "compaction").len(), 1);
    assert!(
        seen.iter()
            .all(|f| f["turn_id"] == next.turn_id.as_deref().unwrap())
    );
    assert_eq!(sent(dir.path(), "start").len(), 1);
    runtime.take().unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_name_the_provider_pi_reported_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let (outcome, facts) = once(dir.path(), "fake:two").await;
    assert_eq!(outcome.end, TurnEnd::Completed);
    let who = |f: &&Value| {
        let of = |key: &str| f["producer"][key].as_str().map(str::to_owned);
        (of("provider"), of("api"), of("model"))
    };
    let some = |a: &str, b: &str, c: &str| (Some(a.into()), Some(b.into()), Some(c.into()));
    let answers: Vec<_> = of(&facts, "message.assistant").iter().map(who).collect();
    let two = some("two", "anthropic-messages", "m2");
    assert_eq!(
        answers,
        [
            some("one", "openai-completions", "m1"),
            two.clone(),
            (None, None, None)
        ]
    );
    assert_eq!(who(&of(&facts, "tool.call")[0]), two);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_or_malformed_record_ends_the_turn_as_unknown_and_a_refusal_as_not_sent() {
    for mode in ["fake:torn", "fake:garbage"] {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, facts) = once(dir.path(), mode).await;
        assert!(
            matches!(outcome.end, TurnEnd::Unknown { .. }),
            "{mode}: {:?}",
            outcome.end
        );
        // What was whole before it is kept.
        assert_eq!(of(&facts, "message.assistant")[0]["text"], "before");
        assert_eq!(sent(dir.path(), "prompt:").len(), 1);
    }
    let dir = tempfile::tempdir().unwrap();
    let (outcome, _) = once(dir.path(), "fake:refuse").await;
    assert_eq!(outcome.not_sent, Some(NotSent::Unavailable));
    let (outcome, _) = once(dir.path(), "fake:fail").await;
    let reason = "400 bad request".into();
    assert_eq!(outcome.end, TurnEnd::Failed { reason });
    assert_eq!(outcome.not_sent, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_resumed_only_with_its_last_turn_on_the_current_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = once(dir.path(), "first").await;
    let resume = async |last: Option<String>| {
        let (mut turn, _outs) = spec(dir.path(), "again");
        turn.resume_native_session_id = first.native_session_id.clone();
        turn.last_turn_id = last;
        let mut runtime = None;
        let outcome = run_turn(&mut runtime, turn, pending()).await.unwrap();
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
        outcome
    };
    let outcome = resume(first.turn_id.clone()).await;
    assert_eq!(outcome.end, TurnEnd::Completed);
    let outcome = resume(Some("left".into())).await;
    assert_eq!(outcome.not_sent, Some(NotSent::HistoryChanged));
    fs::remove_file(log(dir.path()) + ".session").unwrap();
    let outcome = resume(first.turn_id.clone()).await;
    assert_eq!(outcome.not_sent, Some(NotSent::NativeSessionGone));
    assert_eq!(sent(dir.path(), "prompt:"), ["first", "again"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn instructions_are_read_by_the_worker_and_a_linked_one_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let (_, _) = spec(dir.path(), "");
    fs::create_dir_all(dir.path().join(".pi/agent")).unwrap();
    fs::write(dir.path().join(".pi/agent/AGENTS.md"), "The user's own.").unwrap();
    fs::write(dir.path().join("private"), "PRIVATE").unwrap();
    symlink("../private", dir.path().join("work/AGENTS.md")).unwrap();
    fs::write(dir.path().join("work/CLAUDE.md"), "The project's own.").unwrap();
    once(dir.path(), "hello").await;
    let told = &sent(dir.path(), "instructions:")[0];
    for part in [
        "The user's own.",
        "The project's own.",
        "Answer in English.",
    ] {
        assert!(told.contains(part), "{told}");
    }
    assert!(!told.contains("PRIVATE"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_says_why_and_zeros_pi_reports_are_not_counted() {
    use sei_types::store::Cause;
    let dir = tempfile::tempdir().unwrap();
    for (prompt, cause) in [
        ("fake:full", Some(Cause::ContextFull)),
        ("fake:cut", Some(Cause::OutputCut)),
        ("fake:fail", None),
    ] {
        let (outcome, _) = once(dir.path(), prompt).await;
        assert!(matches!(outcome.end, TurnEnd::Failed { .. }), "{prompt}");
        assert_eq!(outcome.cause, cause, "{prompt}");
        assert_eq!(outcome.usage.unwrap().input_tokens, None, "{prompt}");
    }
    let usage = once(dir.path(), "fake:used").await.0.usage.unwrap();
    assert_eq!(usage.input_tokens, Some(900));
    assert_eq!(
        (usage.cached_tokens, usage.output_tokens),
        (Some(770), Some(70))
    );
    assert_eq!(usage.cost_microusd, Some(1500));
    assert_eq!(
        (usage.context_tokens, usage.context_window),
        (Some(500), Some(128_000))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_41st_request_to_the_model_ends_a_pi_turn_before_its_tools() {
    for (calls, tools) in [(40, 39 * 3), (41, 40 * 3)] {
        let dir = tempfile::tempdir().unwrap();
        let (outcome, facts) = once(dir.path(), &format!("fake:calls {calls}")).await;
        assert_eq!(of(&facts, "tool.call").len(), tools);
        assert_eq!(sent(dir.path(), "asked").len(), calls);
        assert_eq!(sent(dir.path(), "prompt:").len(), 1);
        if calls == 40 {
            assert_eq!(outcome.end, TurnEnd::Completed);
            continue;
        }
        let end = format!("{:?}", outcome.end);
        assert!(end.starts_with("Failed"), "{end}");
        assert!(end.contains("more than 40 times"), "{end}");
        assert_eq!(outcome.cause, Some(sei_types::store::Cause::TooLong));
    }
}

/// It would take another effort without a word.
#[tokio::test(flavor = "multi_thread")]
async fn an_effort_that_would_not_be_used_is_sent_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for (effort, prompts) in [("low", 1), ("xhigh", 1)] {
        let (mut turn, _outs) = spec(dir.path(), "fake:edit");
        turn.effort = Some(effort.into());
        let mut runtime = None;
        let outcome = run_turn(&mut runtime, turn, pending()).await;
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
        assert_eq!(sent(dir.path(), "prompt:").len(), prompts);
        match (effort, outcome) {
            ("low", outcome) => assert_eq!(outcome.unwrap().end, TurnEnd::Completed),
            (_, outcome) => {
                let why = outcome.unwrap_err().to_string();
                assert!(why.contains(r#"would use "high""#), "{why}");
            }
        }
    }
}
