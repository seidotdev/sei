//! The driver against a local stand-in over real stdio. These are unit tests because only a test
//! build can start it: every other build refuses all engines of this kind.
use super::super::{Engine, Out, Runtime, TurnLimits, run_turn};
use super::*;
use crate::{
    policy::{Grant, Policy},
    process::clean_env,
    stream::Redactor,
};
use std::{ffi::OsString, fs, future::pending};
use tokio::sync::mpsc::UnboundedReceiver as Receiver;

pub fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-acp.py")
}

fn spec(dir: &Path, like: &str, prompt: &str) -> (TurnSpec, Receiver<Out>) {
    let (out, outs) = tokio::sync::mpsc::channel(1024);
    let work = dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let host = [
        ("PATH", std::env::var("PATH").unwrap()),
        ("FAKE_TURNS_LOG", dir.join("log").display().to_string()),
        ("FAKE_ACP", like.to_owned()),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    let given = ["FAKE_TURNS_LOG".into(), "FAKE_ACP".into()];
    let mut policy = Policy::default();
    policy.granted = vec![Grant {
        root: work.clone(),
        access: Access::Write,
    }];
    let spec = TurnSpec {
        attached: Vec::new(),
        also: Vec::new(),
        delegates: false,
        reads: false,
        aside: false,
        engine: Engine::OpenCode,
        launch: None,
        program: fixture(),
        cwd: work,
        prompt: prompt.into(),
        instructions: Some("Answer in English.".into()),
        resume_native_session_id: None,
        last_turn_id: None,
        returning_to: None,
        rollover: None,
        model: None,
        effort: None,
        env: clean_env(host, &given, "run-1"),
        policy,
        limits: TurnLimits::default(),
        allow: Vec::new(),
        capture: Default::default(),
        proxy: None,
        redactor: Redactor::new([]),
        out,
        steer: Default::default(),
    };
    (spec, attend(outs))
}

/// What the stand-in received or noted.
fn log(dir: &Path) -> String {
    fs::read_to_string(dir.join("log")).unwrap_or_default()
}

/// Stands in for the daemon, which has nothing to hand over.
fn attend(mut outs: tokio::sync::mpsc::Receiver<Out>) -> Receiver<Out> {
    let (keep, kept) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(out) = outs.recv().await {
            match out {
                Out::Opened(_, answer) => drop(answer.send(Default::default())),
                out => drop(keep.send(out)),
            }
        }
    });
    kept
}

fn facts(mut outs: Receiver<Out>) -> Vec<Value> {
    let mut all = Vec::new();
    for out in tokio::task::block_in_place(|| {
        std::iter::from_fn(|| outs.blocking_recv()).collect::<Vec<_>>()
    }) {
        if let Out::Facts(batch) = out {
            all.extend(batch);
        }
    }
    all
}

/// The texts of the assistant messages, or the reasons of the observations.
fn texts(facts: &[Value], kind: &str, key: &str) -> Vec<String> {
    let of = facts.iter().filter(|f| f["content"]["kind"] == kind);
    of.filter_map(|f| f["content"]["payload_json"][key].as_str())
        .map(str::to_owned)
        .collect()
}

async fn turn(
    runtime: &mut Option<Runtime>,
    dir: &Path,
    like: &str,
    prompt: &str,
) -> (TurnOutcome, Vec<Value>) {
    let (spec, outs) = spec(dir, like, prompt);
    let outcome = run_turn(runtime, spec, pending()).await.unwrap();
    (outcome, facts(outs))
}

async fn once(dir: &Path, like: &str, prompt: &str) -> (TurnOutcome, Vec<Value>) {
    let mut runtime = None;
    let done = turn(&mut runtime, dir, like, prompt).await;
    if let Some(runtime) = runtime {
        runtime.stop().await;
    }
    done
}

#[tokio::test(flavor = "multi_thread")]
async fn a_granted_edit_is_allowed_once_and_the_process_serves_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    let (first, facts) = turn(&mut runtime, dir.path(), "resume,system", "fake:edit").await;
    assert_eq!(first.end, TurnEnd::Completed);
    assert_eq!(first.message, "Edited.");
    let edited = dir.path().canonicalize().unwrap().join("work/hello.txt");
    assert_eq!(fs::read_to_string(&edited).unwrap(), "edited\n");
    assert_eq!(first.changed_files, [edited.display().to_string()]);
    let said = texts(&facts, "message.assistant", "text");
    assert_eq!(said, ["I will edit.", "Edited."]);
    assert_eq!(texts(&facts, "tool.call", "tool_name"), ["edit"]);

    let (second, facts) = turn(&mut runtime, dir.path(), "", "hi").await;
    assert_eq!(second.end, TurnEnd::Completed);
    assert_eq!(second.message, "Hello.");
    assert_ne!(first.turn_id, second.turn_id);
    // Its abilities are said once, not in every turn. Its last known cost is.
    let notes = texts(&facts, "execution.observed", "reason");
    assert!(
        notes.len() == 1 && notes[0].contains("0.25 USD"),
        "{notes:?}"
    );
    runtime.unwrap().stop().await;

    let log = log(dir.path());
    assert_eq!(log.matches("\"initialize\"").count(), 1);
    assert!(log.contains(r#""clientInfo":{"name":"sei""#), "{log}");
    assert!(!log.contains(r#"TextFile":true"#) && !log.contains(r#""terminal":true"#));
    assert!(log.contains("Answer in English."));
    assert!(!log.contains("opt-allow_always"));
}

#[tokio::test(flavor = "multi_thread")]
async fn acp_capability_probe_degrades_gracefully_without_guessing_quota_or_cost() {
    let dir = tempfile::tempdir().unwrap();
    let (outcome, facts) = once(dir.path(), "", "fake:limited").await;
    // The engine's own words, and nothing made of them.
    assert_eq!(
        outcome.end,
        TurnEnd::Failed {
            reason: "the engine refused (code -32603): 429 Too Many Requests: rate limit".into()
        }
    );
    assert_eq!(log(dir.path()).matches("session/prompt").count(), 1);
    let notes = texts(&facts, "execution.observed", "reason");
    assert_eq!(notes.len(), 1, "{notes:?}");
    for said in [
        "fake 1.2.3",
        "not continue this session",
        "cannot be steered",
        "Sei's own checkpoints",
        "quota is unknown",
        "so is its cost",
        "AGENTS.local.md was not given",
    ] {
        assert!(notes[0].contains(said), "{said}: {}", notes[0]);
    }
    let said = facts.iter().map(|f| &f["content"]["payload_json"]);
    let partial = said.filter(|p| p["text"] == "Half an ans").count();
    assert_eq!(partial, 1);

    // What it cannot do is not tried: the prompt stays here.
    let dir = tempfile::tempdir().unwrap();
    let (mut spec, _outs) = spec(dir.path(), "", "more");
    spec.resume_native_session_id = Some("ses-1".into());
    let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
    assert_eq!(outcome.not_sent, Some(NotSent::NativeSessionGone));
    let log = log(dir.path());
    assert!(!log.contains("session/"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_costs_what_the_session_cost_more_and_only_if_both_are_known() {
    let dir = tempfile::tempdir().unwrap();
    let spent = |outcome: TurnOutcome| outcome.usage.and_then(|usage| usage.cost_microusd);
    let mut runtime = None;
    for (so_far, cost) in [
        ("0.25", Some(250_000)),
        ("0.4", Some(150_000)),
        ("0.4", None),
    ] {
        let prompt = format!("fake:cost {so_far}");
        let (outcome, _) = turn(&mut runtime, dir.path(), "resume", &prompt).await;
        assert_eq!(spent(outcome), cost, "{so_far}");
    }
    runtime.take().unwrap().stop().await;
    // What the session had cost when another process went on with it, nobody said.
    let (mut spec, _outs) = spec(dir.path(), "resume", "fake:cost 0.5");
    spec.resume_native_session_id = Some("ses-1".into());
    let outcome = run_turn(&mut runtime, spec, pending()).await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert_eq!(spent(outcome), None);
    runtime.unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_continued_only_the_way_the_engine_offers() {
    for (like, method) in [
        ("resume", "session/resume"),
        ("load", "session/load"),
        ("load,resume", "session/resume"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut spec, outs) = spec(dir.path(), like, "hi");
        spec.resume_native_session_id = Some("ses-old".into());
        let mut runtime = None;
        let outcome = run_turn(&mut runtime, spec, pending()).await.unwrap();
        assert_eq!(outcome.end, TurnEnd::Completed, "{like}");
        assert_eq!(outcome.native_session_id.as_deref(), Some("ses-old"));
        // What was played back is no part of this turn.
        let said = texts(&facts(outs), "message.assistant", "text");
        assert_eq!(said, ["Hello."]);
        runtime.unwrap().stop().await;
        let log = log(dir.path());
        assert!(log.contains(method) && !log.contains("session/new"));
        assert_eq!(log.matches("ses-old").count(), 2, "{log}");
    }
    for (like, why) in [
        ("resume,lost", NotSent::NativeSessionGone),
        ("resume,v2", NotSent::Unavailable),
        ("resume,silent", NotSent::Unavailable),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut spec, _outs) = spec(dir.path(), like, "hi");
        spec.resume_native_session_id = Some("ses-old".into());
        let outcome = run_turn(&mut None, spec, pending()).await.unwrap();
        assert_eq!(outcome.not_sent, Some(why), "{like}");
        assert!(!log(dir.path()).contains("session/prompt"));
    }
    let dir = tempfile::tempdir().unwrap();
    let (spec, _outs) = spec(dir.path(), "auth", "hi");
    let refused = run_turn(&mut None, spec, pending()).await.unwrap_err();
    assert!(refused.to_string().contains("not signed in"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_no_grant_covers_is_rejected_and_ends_the_turn_as_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().canonicalize().unwrap();
    let outside = real.join("secret.txt");
    let around = real.join("work/../secret.txt");
    let cases = [
        ("fake:command".to_owned(), "run `touch ran`"),
        (format!("fake:outside {}", outside.display()), "Edit a file"),
        (format!("fake:outside {}", around.display()), "Edit a file"),
        ("fake:outside hello.txt".to_owned(), "Edit a file"),
        // Sei never allows anything for later, so it cannot take this.
        ("fake:always-only".to_owned(), "Edit a file"),
    ];
    for (prompt, what) in cases {
        let (outcome, _) = once(dir.path(), "resume", &prompt).await;
        let TurnEnd::Blocked { requests } = outcome.end else {
            panic!("{prompt}: {:?}", outcome.end);
        };
        assert!(requests[0].contains(what), "{prompt}: {requests:?}");
    }
    assert!(!outside.exists());
    assert_eq!(fs::read_dir(dir.path().join("work")).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_leaves_no_request_open_and_nothing_late_touches_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let mut runtime = None;
    for (mode, stays) in [("fake:cancel", true), ("fake:cancel-error", true)] {
        let (spec, _outs) = spec(dir.path(), "resume", mode);
        let work = dir.path().to_owned();
        let sent = async move {
            while !log(&work).contains(mode) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let outcome = run_turn(&mut runtime, spec, sent).await.unwrap();
        assert_eq!(outcome.end, TurnEnd::Cancelled);
        assert_eq!(runtime.is_some(), stays, "{mode}");
    }
    assert!(log(dir.path()).contains("after cancel: cancelled"));

    let (next, facts) = turn(&mut runtime, dir.path(), "", "fake:late").await;
    assert_eq!(next.end, TurnEnd::Completed);
    assert_eq!(next.message, "Fine.");
    assert!(texts(&facts, "tool.call", "tool_name").is_empty());
    let log = log(dir.path());
    assert!(log.contains("late request: cancelled"), "{log}");
    assert_eq!(log.matches("\"initialize\"").count(), 1);
    runtime.unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_or_garbled_connection_leaves_the_turn_unknown() {
    for mode in ["fake:gone", "fake:garbage"] {
        let dir = tempfile::tempdir().unwrap();
        let mut runtime = None;
        let (outcome, facts) = turn(&mut runtime, dir.path(), "resume", mode).await;
        assert!(matches!(outcome.end, TurnEnd::Unknown { .. }), "{mode}");
        assert!(runtime.is_none());
        let partial = facts.iter().any(|f| {
            let id = f["raw_event_id"].as_str().unwrap_or_default();
            id.ends_with("#partial")
        });
        assert!(partial, "{mode}: {facts:?}");
        assert_eq!(log(dir.path()).matches("session/prompt").count(), 1);
    }
    let dir = tempfile::tempdir().unwrap();
    let (outcome, _) = once(dir.path(), "resume", "fake:cut").await;
    assert!(matches!(outcome.end, TurnEnd::Failed { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_engine_that_says_nothing_for_too_long_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spec, _outs) = spec(dir.path(), "resume", "fake:cancel-error");
    spec.limits.answer_seconds = 1.try_into().unwrap();
    let mut runtime = None;
    let never = std::future::pending();
    let outcome = run_turn(&mut runtime, spec, never).await.unwrap();
    assert_eq!(outcome.cause, Some(sei_types::store::Cause::TimedOut));
    assert_eq!(log(dir.path()).matches("session/prompt").count(), 1);
    if let Some(runtime) = runtime {
        runtime.stop().await;
    }
}

#[tokio::test]
async fn a_model_to_ask_does_not_replace_the_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spec, _outs) = spec(dir.path(), "", "hi");
    spec.program = "/bin/echo".into();
    spec.model = Some("m1".into());
    let lease = crate::proxy::Lease {
        class: crate::proxy::Class::Llm,
        token: "t".into(),
        host: None,
        api: Some(sei_types::policy::ModelApi::Responses),
    };
    let leases = [("work".into(), lease)].into();
    spec.proxy = Some(std::sync::Arc::new(crate::proxy::Local { port: 1, leases }));
    assert!(model_name(&spec).is_some());
    let refused = arguments(&spec).err().unwrap().to_string();
    assert!(refused.contains("only in a sandbox"), "{refused}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picture_goes_only_to_an_engine_that_takes_pictures() {
    let dir = tempfile::tempdir().unwrap();
    for (like, taken) in [("resume,system", false), ("resume,system,image", true)] {
        let (mut spec, _outs) = spec(dir.path(), like, "hi");
        spec.attached = vec![super::super::Attached {
            name: "shot.png".into(),
            media_type: "image/png".into(),
            data: "iVBOR".into(),
        }];
        let mut runtime = None;
        let outcome = run_turn(&mut runtime, spec, pending()).await.unwrap();
        assert_eq!(outcome.not_sent.is_none(), taken, "{like}");
        assert_eq!(log(dir.path()).contains("session/prompt"), taken, "{like}");
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
    }
}
