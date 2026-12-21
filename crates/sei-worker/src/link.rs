//! The Worker's side of its link to the daemon: claim one activity, run it, report the outcome.
//! The link is the Worker's own stdin and stdout, which the daemon serves as `WorkerOnly`.
use crate::{
    harness::{Out, TurnEnd, TurnOutcome, codex},
    policy::Policy,
    process::clean_env,
    stream::Redactor,
};
use sei_link::frame;
use sei_types::{
    envelope::{Envelope, Reply},
    error::SeiError,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, path::PathBuf};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch},
};

/// Where this Session's stream ends now; each committed batch moves `expected_end_seq`.
#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
struct Head {
    segment_id: i64,
    path_version: i64,
    expected_end_seq: i64,
}

/// One activity: a Codex turn in `cwd`.
#[derive(Debug, serde::Deserialize)]
struct Activity {
    cwd: PathBuf,
    prompt: String,
    #[serde(default)]
    resume_thread_id: Option<String>,
    /// Extra variables the Owner allowed this harness to see, by name.
    #[serde(default)]
    pass_env: Vec<String>,
    run_marker: String,
    /// The `codex` binary, when the daemon was told one; else the first on `PATH`.
    #[serde(default)]
    program: Option<PathBuf>,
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
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Option<SeiError>> {
        self.next += 1;
        let id = self.next.to_string();
        let request = Envelope::Request {
            id: id.clone(),
            method: method.into(),
            idempotency_key: None,
            traceparent: None,
            params,
        };
        frame::write(&mut self.writer, &request)
            .await
            .map_err(|_| None)?;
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

/// The first `codex` on `PATH`.
fn codex_on_path() -> io::Result<PathBuf> {
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("codex"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "codex is not installed on PATH"))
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

/// Serve one activity. The run is cancelled when the daemon closes the link, `stop` resolves,
/// or the daemon refuses a batch because this Worker no longer holds the write.
pub async fn serve<R, W>(mut reader: R, writer: W, stop: impl Future<Output = ()>) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (reply_tx, replies) = mpsc::channel(4);
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let mut verify_cancel = cancel_rx.clone();
    // A stop is turned into the cancel flag and never completes, so every phase can wait on it.
    let stopper = cancel_tx.clone();
    let stop = async move {
        stop.await;
        let _ = stopper.send(true);
        std::future::pending::<()>().await
    };
    let mut stop = std::pin::pin!(stop);
    let link_closed = cancel_tx.clone();
    let reading = tokio::spawn(async move {
        while let Ok(Some(frame)) = frame::read(&mut reader).await {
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
    let activity: Activity =
        serde_json::from_value(link.call("worker.claim", json!({})).await.map_err(|e| {
            io::Error::other(e.map_or("the daemon closed the link".into(), |e| e.message))
        })?)
        .map_err(io::Error::other)?;
    let before = snapshot(&activity.cwd);
    let cwd = activity.cwd.clone();
    let check = activity.verify.clone();
    // The approved variables are for the harness; the check gets none of them.
    let check_env = clean_env(std::env::vars_os(), &[], &activity.run_marker);
    // The values of the approved variables are the secrets this turn must never show.
    let redactor: std::sync::Arc<Redactor> = Redactor::new(
        activity
            .pass_env
            .iter()
            .filter_map(|n| std::env::var(n).ok()),
    );
    let (out, mut outs) = mpsc::channel(64);
    let spec = codex::TurnSpec {
        program: match activity.program.clone() {
            Some(program) => program,
            None => codex_on_path()?,
        },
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
    };
    let cancelled = async {
        tokio::select! {
            _ = cancel_rx.wait_for(|c| *c) => {}
            () = stop.as_mut() => {}
        }
    };
    let turn = codex::run_turn(spec, cancelled);
    // Send everything the turn reports, in order, until the turn drops its sender.
    let report_link = async {
        let mut head = activity.head;
        let mut fenced = None;
        while let Some(item) = outs.recv().await {
            let sent = match item {
                Out::Process(pid) => link.call("worker.process", json!({ "pid": pid })).await.map(drop),
                Out::Delta(_) | Out::Facts(_) | Out::Blob { .. } if fenced.is_some() => continue,
                Out::Delta(d) => link
                    .call("worker.delta", json!({ "block": d.block, "revision": d.revision, "offset": d.offset, "text": d.text }))
                    .await
                    .map(drop),
                Out::Blob { sha256, text } => upload(&mut link, &sha256, &text).await,
                Out::Facts(facts) => {
                    let count = facts.len() as i64;
                    let sent = link.call("worker.events", json!({ "head": head, "facts": facts })).await;
                    if sent.is_ok() {
                        head.expected_end_seq += count;
                    }
                    sent.map(drop)
                }
            };
            if let Err(refused) = sent {
                // Fail-stop: a closed link or a refused batch ends the turn; nothing more is sent.
                fenced = Some(refused.map_or("the daemon closed the link".into(), |e| e.message));
                let _ = cancel_tx.send(true);
            }
        }
        fenced
    };
    let (outcome, fenced) = tokio::join!(turn, report_link);
    let report = match outcome {
        Ok(mut outcome) => {
            if let Some(reason) = fenced {
                outcome.end = TurnEnd::Failed { reason };
            }
            match (before, snapshot(&cwd)) {
                (Ok(before), Ok(after)) => {
                    outcome.workspace_changes = Some(changed(&before, &after))
                }
                (Err(e), _) | (_, Err(e)) => outcome.workspace_check_error = Some(e.to_string()),
            }
            let verification = match (&check, &outcome.end) {
                (None, _) => None,
                (Some(check), TurnEnd::Completed) => {
                    // The daemon captures the code as it is now; that revision is what is judged.
                    let captured = link
                        .call("worker.candidate", json!({ "turn_id": outcome.turn_id }))
                        .await;
                    Some(match captured {
                        Err(e) => crate::verify::Verification::not_run(
                            crate::verify::Status::Unverified,
                            e.map_or("the daemon closed the link".into(), |e| {
                                format!("the candidate was not captured: {}", e.message)
                            }),
                        ),
                        Ok(_) => {
                            let started = async |pid: u32| {
                                let _ = link.call("worker.process", json!({ "pid": pid })).await;
                            };
                            let cancel = async {
                                tokio::select! {
                                    _ = verify_cancel.wait_for(|c| *c) => {}
                                    () = stop.as_mut() => {}
                                }
                            };
                            crate::verify::run(check, &cwd, &check_env, &redactor, started, cancel)
                                .await
                        }
                    })
                }
                (Some(_), TurnEnd::Cancelled) => Some(crate::verify::Verification::not_run(
                    crate::verify::Status::Cancelled,
                    "the turn was cancelled before the check ran",
                )),
                (Some(_), _) => Some(crate::verify::Verification::not_run(
                    crate::verify::Status::Unverified,
                    "the turn did not complete, so the check was not run",
                )),
            };
            json!({ "outcome": outcome, "verification": verification })
        }
        Err(e) => json!({ "outcome": TurnOutcome {
            end: TurnEnd::Failed { reason: e.to_string() },
            thread_id: None, turn_id: None, message: String::new(),
            changed_files: Vec::new(), workspace_changes: None,
            workspace_check_error: None, observed_tools: Vec::new(),
        } }),
    };
    // The link may already be gone after a cancel; the daemon then settles the turn itself.
    let _ = link.call("worker.report", report).await;
    reading.abort();
    Ok(())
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
