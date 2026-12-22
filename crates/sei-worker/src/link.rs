//! The Worker's side of its link to the daemon: claim one activity, run it, report the outcome.
//! The link is the Worker's own stdin and stdout, which the daemon serves as `WorkerOnly`.
use crate::{
    harness::{self, Engine, NotSent, Out, Pending, Runtime, TurnEnd, TurnOutcome},
    policy::Policy,
    process::clean_env,
    stream::Redactor,
    verify::{Status, Verification},
};
use sei_link::frame;
use sei_types::{
    envelope::{Envelope, Reply},
    error::SeiError,
    store::Handover,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Notify, mpsc, watch},
};

/// Where this Session's stream ends now; each committed batch moves `expected_end_seq`.
#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
struct Head {
    segment_id: i64,
    path_version: i64,
    expected_end_seq: i64,
}

/// One activity: a turn in `cwd`.
#[derive(Debug, serde::Deserialize)]
struct Activity {
    #[serde(default)]
    engine: Engine,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    last_turn_id: Option<String>,
    #[serde(default)]
    returning_to: Option<String>,
    #[serde(default)]
    model: Option<String>,
    cwd: PathBuf,
    prompt: String,
    #[serde(default)]
    resume_thread_id: Option<String>,
    /// Extra variables the Owner allowed this harness to see, by name.
    #[serde(default)]
    pass_env: Vec<String>,
    run_marker: String,
    /// The vendor's CLI, which the daemon checked when it accepted the turn.
    program: PathBuf,
    head: Head,
    #[serde(default)]
    capture: sei_types::event::CapturePolicy,
    /// The acceptance check frozen before the first turn, run after this one completes.
    #[serde(default)]
    verify: Option<crate::verify::Check>,
}

/// Largest blob chunk per frame, well inside the link's frame limit.
const BLOB_CHUNK: usize = 1024 * 1024;

/// Requests to the daemon, one at a time, in order; replies come from the reader task.
struct Link<W> {
    writer: W,
    replies: mpsc::Receiver<Envelope>,
    next: u64,
}

impl<W: AsyncWrite + Unpin> Link<W> {
    async fn send(&mut self, method: &str, params: Value) -> io::Result<String> {
        self.next += 1;
        let id = self.next.to_string();
        let request = Envelope::Request {
            id: id.clone(),
            method: method.into(),
            idempotency_key: None,
            traceparent: None,
            params,
        };
        frame::write(&mut self.writer, &request).await?;
        Ok(id)
    }

    /// Say what work goes on without a turn, with facts about work that ended. An event,
    /// so it can cross with the reply to a waiting claim.
    async fn background(&mut self, pending: Vec<Pending>, facts: Vec<Value>) -> io::Result<()> {
        let event = Envelope::Event {
            sub_id: String::new(),
            topic: "worker.background".into(),
            position: sei_types::envelope::Position::Live {
                ephemeral: sei_types::envelope::Flag,
            },
            data: json!({ "pending": pending, "facts": facts }),
        };
        frame::write(&mut self.writer, &event).await
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Option<SeiError>> {
        let id = self.send(method, params).await.map_err(|_| None)?;
        match self.replies.recv().await {
            Some(Envelope::Response {
                id: got,
                reply: Reply::Success { result, .. },
            }) if got == id => Ok(result),
            Some(Envelope::Response {
                id: got,
                reply: Reply::Failure { error, .. },
            }) if got == id => Err(Some(error)),
            // A closed link, or a frame the daemon never sends unasked.
            _ => Err(None),
        }
    }
}

/// Each path `git status` lists, with a hash of its content (`None` when it is not a file).
fn snapshot(cwd: &std::path::Path) -> io::Result<BTreeMap<String, Option<[u8; 32]>>> {
    crate::loss::uncommitted(cwd)?
        .into_iter()
        .map(|path| {
            let hash = match std::fs::read(cwd.join(&path)) {
                Ok(bytes) => Some(Sha256::digest(&bytes).into()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
                    ) =>
                {
                    None
                }
                Err(e) => return Err(e),
            };
            Ok((path, hash))
        })
        .collect()
}

/// Paths that appeared, disappeared, or changed content between two snapshots.
fn changed(
    before: &BTreeMap<String, Option<[u8; 32]>>,
    after: &BTreeMap<String, Option<[u8; 32]>>,
) -> Vec<String> {
    let mut paths: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|p| before.get(*p) != after.get(*p))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Serve activities until the daemon closes the link, `stop` resolves, a turn does not
/// complete, or the daemon refuses a batch because this Worker no longer holds the write.
/// Between turns the vendor process stays loaded. A running turn is cancelled first.
pub async fn serve<R, W>(mut reader: R, writer: W, stop: impl Future<Output = ()>) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (reply_tx, replies) = mpsc::channel(4);
    let (cancel, _) = watch::channel(false);
    let link_closed = cancel.clone();
    let steer = Arc::<Notify>::default();
    let kick = steer.clone();
    let reading = tokio::spawn(async move {
        while let Ok(Some(frame)) = frame::read(&mut reader).await {
            // The daemon's only event: guidance may be waiting for the running turn.
            if matches!(frame, Envelope::Event { .. }) {
                kick.notify_one();
                continue;
            }
            if reply_tx.send(frame).await.is_err() {
                break;
            }
        }
        // The daemon is gone: cancel the turn even when no request is waiting for a reply.
        let _ = link_closed.send(true);
    });
    let mut link = Link {
        writer,
        replies,
        next: 0,
    };
    let working = async {
        let mut runtime = None;
        let mut served = false;
        let end = loop {
            match claim(&mut link, &mut runtime, &cancel).await {
                Ok(Some(activity)) => {
                    served = true;
                    if let Err(e) = work(&mut link, &mut runtime, &cancel, &steer, activity).await {
                        break Err(e);
                    }
                    if runtime.is_none() {
                        break Ok(());
                    }
                }
                Ok(None) if served => break Ok(()),
                Ok(None) => break Err(io::Error::other("the daemon closed the link")),
                Err(e) => break Err(e),
            }
        };
        if let Some(runtime) = runtime {
            let lost = runtime.stop().await;
            let _ = link.background(Vec::new(), lost).await;
        }
        end
    };
    tokio::pin!(working);
    let end = tokio::select! {
        end = &mut working => end,
        () = stop => {
            let _ = cancel.send(true);
            working.await
        }
    };
    reading.abort();
    end
}

/// Wait for the next activity, reporting meanwhile how the runtime's background work goes on.
/// `None` when there will be none.
async fn claim<W: AsyncWrite + Unpin>(
    link: &mut Link<W>,
    runtime: &mut Option<Runtime>,
    cancel: &watch::Sender<bool>,
) -> io::Result<Option<Activity>> {
    let mut cancelled = cancel.subscribe();
    let Ok(id) = link.send("worker.claim", json!({})).await else {
        return Ok(None);
    };
    loop {
        let changed = async {
            match runtime.as_mut() {
                Some(loaded) => (loaded.idle().await, loaded.pending()),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|c| *c) => return Ok(None),
            reply = link.replies.recv() => return match reply {
                Some(Envelope::Response { id: got, reply: Reply::Success { result, .. } })
                    if got == id =>
                {
                    serde_json::from_value(result).map(Some).map_err(io::Error::other)
                }
                Some(Envelope::Response { reply: Reply::Failure { error, .. }, .. }) => {
                    Err(io::Error::other(error.message))
                }
                _ => Ok(None),
            },
            (facts, pending) = changed => {
                // The vendor left by itself: nothing to keep, and the next turn needs a new one.
                let Some(facts) = facts else { return Ok(None) };
                if link.background(pending, facts).await.is_err() {
                    return Ok(None);
                }
            }
        }
    }
}

/// Run one activity and report it.
async fn work<W: AsyncWrite + Unpin>(
    link: &mut Link<W>,
    runtime: &mut Option<Runtime>,
    cancel: &watch::Sender<bool>,
    steer: &Arc<Notify>,
    activity: Activity,
) -> io::Result<()> {
    let cancelled = async || {
        let _ = cancel.subscribe().wait_for(|c| *c).await;
    };
    let before = snapshot(&activity.cwd);
    let cwd = activity.cwd.clone();
    // The values of the approved variables are the secrets this turn must never show.
    let redactor = Redactor::new(
        activity
            .pass_env
            .iter()
            .filter_map(|n| std::env::var(n).ok()),
    );
    let (out, mut outs) = mpsc::channel(64);
    let spec = harness::TurnSpec {
        engine: activity.engine,
        instructions: activity.instructions,
        last_turn_id: activity.last_turn_id,
        returning_to: activity.returning_to,
        model: activity.model,
        program: activity.program.clone(),
        env: clean_env(
            std::env::vars_os(),
            &activity.pass_env,
            &activity.run_marker,
        ),
        cwd: activity.cwd,
        prompt: activity.prompt,
        resume_thread_id: activity.resume_thread_id,
        // Nobody answers approvals over this link yet: anything not granted fails closed.
        policy: Policy::default(),
        capture: activity.capture,
        redactor: redactor.clone(),
        out,
        steer: steer.clone(),
    };
    let turn = harness::run_turn(runtime, spec, cancelled());
    // Send everything the turn reports, in order, until the turn drops its sender.
    let report_link = async {
        let mut head = activity.head;
        let mut fenced = None;
        while let Some(item) = outs.recv().await {
            // The host writes a handover, and what became of it, on the same stream.
            let mut handover = |given: Value, answer: tokio::sync::oneshot::Sender<Handover>| {
                if let Ok(given) = serde_json::from_value::<Handover>(given) {
                    head.expected_end_seq = given.expected_end_seq;
                    let _ = answer.send(given);
                }
            };
            let sent = match item {
                Out::Opened(opened, answer) => link
                    .call("worker.opened", json!(opened))
                    .await
                    .map(|given| handover(given, answer)),
                Out::HandedOver { state, thread, answer } => link
                    .call("worker.handed_over", json!({ "state": state, "native_thread_id": thread }))
                    .await
                    .map(|given| handover(given, answer)),
                Out::Process(pid) => link.call("worker.process", json!({ "pid": pid })).await.map(drop),
                _ if fenced.is_some() => continue,
                Out::Delta(d) => link
                    .call("worker.delta", json!({ "block": d.block, "revision": d.revision, "offset": d.offset, "text": d.text }))
                    .await
                    .map(drop),
                Out::Blob { sha256, text } => upload(link, &sha256, &text).await,
                Out::Facts(facts) => {
                    let count = facts.len() as i64;
                    let sent = link.call("worker.events", json!({ "head": head, "facts": facts })).await;
                    if sent.is_ok() {
                        head.expected_end_seq += count;
                    }
                    sent.map(drop)
                }
                Out::Running(tools) => link
                    .call("worker.running", json!({ "tools": tools }))
                    .await
                    .map(drop),
                // The host puts the guidance, and later what became of it, on the same stream.
                Out::Claim(give) => link.call("worker.steer", json!({})).await.map(|taken| {
                    if let Some(end) = taken["expected_end_seq"].as_i64() {
                        head.expected_end_seq = end;
                    }
                    let _ = give.send(serde_json::from_value(taken).ok());
                }),
                Out::Steered { item, state, reason } => link
                    .call("worker.steered", json!({ "queue_item_id": item, "state": state, "reason": reason }))
                    .await
                    .map(|noted| {
                        if let Some(end) = noted["expected_end_seq"].as_i64() {
                            head.expected_end_seq = end;
                        }
                    }),
            };
            if let Err(refused) = sent {
                // Fail-stop: a closed link or a refused batch ends the turn; nothing more is sent.
                fenced = Some(refused.map_or("the daemon closed the link".into(), |e| e.message));
                let _ = cancel.send(true);
            }
        }
        fenced
    };
    let (outcome, fenced) = tokio::join!(turn, report_link);
    let mut outcome = outcome.unwrap_or_else(|e| TurnOutcome {
        not_sent: Some(NotSent::NotStarted),
        ..TurnOutcome::failed(e.to_string())
    });
    if let Some(reason) = fenced {
        outcome.end = TurnEnd::Failed { reason };
        if let Some(runtime) = runtime.take() {
            runtime.stop().await;
        }
    }
    match (before, snapshot(&cwd)) {
        (Ok(before), Ok(after)) => outcome.workspace_changes = Some(changed(&before, &after)),
        (Err(e), _) | (_, Err(e)) => outcome.workspace_check_error = Some(e.to_string()),
    }
    let verification = match &activity.verify {
        None => None,
        Some(check) => Some(match &outcome.end {
            // It could still change what the check would judge.
            TurnEnd::Completed if !outcome.pending.is_empty() => Verification::not_run(
                Status::Unverified,
                "work the turn started is still running, so the check was not run",
            ),
            TurnEnd::Completed => {
                // The approved variables are for the harness; the check gets none of them.
                let env = clean_env(std::env::vars_os(), &[], &activity.run_marker);
                verify(link, check, &cwd, &env, &redactor, &outcome, cancelled()).await
            }
            TurnEnd::Cancelled => Verification::not_run(
                Status::Cancelled,
                "the turn was cancelled before the check ran",
            ),
            _ => Verification::not_run(
                Status::Unverified,
                "the turn did not complete, so the check was not run",
            ),
        }),
    };
    if let Some(runtime) = runtime.as_ref() {
        // Before the report: the daemon must know what is still running when the turn ends.
        let _ = link.background(runtime.pending(), Vec::new()).await;
    }
    let report = json!({ "outcome": outcome, "verification": verification,
        "stays": runtime.is_some() });
    // The link may already be gone after a cancel; the daemon then settles the turn itself.
    let _ = link.call("worker.report", report).await;
    Ok(())
}

async fn verify<W: AsyncWrite + Unpin>(
    link: &mut Link<W>,
    check: &crate::verify::Check,
    cwd: &std::path::Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    redactor: &std::sync::Arc<Redactor>,
    outcome: &TurnOutcome,
    cancel: impl Future<Output = ()>,
) -> Verification {
    // The daemon captures the code as it is now; that revision is what is judged.
    let captured = link
        .call("worker.candidate", json!({ "turn_id": outcome.turn_id }))
        .await;
    if let Err(e) = captured {
        return Verification::not_run(
            Status::Unverified,
            e.map_or("the daemon closed the link".into(), |e| {
                format!("the candidate was not captured: {}", e.message)
            }),
        );
    }
    let started = async |pid: u32| {
        let _ = link.call("worker.check", json!({ "pid": pid })).await;
    };
    crate::verify::run(check, cwd, env, redactor, started, cancel).await
}

/// Send a blob in chunks that fit a frame, cut at character boundaries.
async fn upload<W: AsyncWrite + Unpin>(
    link: &mut Link<W>,
    sha256: &str,
    text: &str,
) -> Result<(), Option<SeiError>> {
    let mut rest = text;
    loop {
        let mut cut = rest.len().min(BLOB_CHUNK);
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (chunk, tail) = rest.split_at(cut);
        link.call(
            "worker.blob",
            json!({ "sha256": sha256, "text": chunk, "done": tail.is_empty() }),
        )
        .await?;
        if tail.is_empty() {
            return Ok(());
        }
        rest = tail;
    }
}
