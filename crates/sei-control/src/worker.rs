//! The daemon's side of a Worker: start `sei worker` with its stdio as the link, serve that link
//! as `WorkerOnly`, and make sure the Worker's process group is gone afterwards.
use sei_link::frame;
use sei_store::{BlobStore, SessionStore, sqlite::StorePool};
use sei_types::{
    envelope::{Envelope, Flag, Position, Reply},
    error::{ErrorCode, SeiError},
    event::{EventContent, Outcome, Phase, Source, Subject},
    id::EventId,
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{DelegatedSession, ExpectedHead, NewEvent, TurnSettlement},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io,
    num::NonZeroU64,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::watch,
};

/// How long a Worker gets to cancel its turn and stop its harness before it is killed.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(8);

/// Workers by process group, so shutdown can stop every one of them.
pub(crate) type Workers = Arc<Mutex<HashSet<u32>>>;

/// A `WorkerOnly` connection reaches only the Worker methods; every management method is
/// refused whatever the Worker sends.
fn admit(method: &str) -> Result<(), SeiError> {
    match method {
        "worker.claim" | "worker.report" | "worker.events" | "worker.delta" | "worker.blob"
        | "worker.process" | "worker.candidate" => Ok(()),
        _ => Err(SeiError {
            code: ErrorCode::ScopeForbidden,
            message: format!("a Worker connection cannot call {method}"),
            retryable: false,
            details: None,
        }),
    }
}

/// Serve one Worker link: hand out `activity`, pass what the Worker reports during the turn
/// to `host`, return the final report. `None` when the Worker left without reporting.
pub(crate) async fn serve_link<R, W>(
    mut reader: R,
    mut writer: W,
    activity: Value,
    mut host: Option<&mut TurnHost<'_>>,
) -> io::Result<Option<Value>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    while let Some(Envelope::Request {
        id, method, params, ..
    }) = frame::read(&mut reader).await?
    {
        let result = match admit(&method) {
            Err(e) => Err(e),
            Ok(()) => match method.as_str() {
                "worker.claim" => Ok(activity.clone()),
                "worker.report" => Ok(json!({})),
                _ => match host.as_deref_mut() {
                    Some(host) => host.handle(&method, params.clone()).await,
                    None => Ok(json!({})),
                },
            },
        };
        let report = (result.is_ok() && method == "worker.report").then_some(params);
        let reply = match result {
            Ok(result) => Reply::Success { ok: Flag, result },
            Err(error) => Reply::Failure { ok: Flag, error },
        };
        let written = frame::write(&mut writer, &Envelope::Response { id, reply }).await;
        if report.is_some() {
            return Ok(report);
        }
        written?;
    }
    Ok(None)
}

/// Removes the Worker from the registry once its group is gone, waiting for a graceful stop
/// first. Runs on every exit path, including a cancelled request.
struct Reap {
    pid: u32,
    child: Option<tokio::process::Child>,
    workers: Workers,
}

impl Drop for Reap {
    fn drop(&mut self) {
        let (pid, mut child, workers) = (self.pid, self.child.take(), self.workers.clone());
        tokio::spawn(async move {
            if let Some(child) = child.as_mut()
                && tokio::time::timeout(STOP_GRACE, child.wait())
                    .await
                    .is_err()
            {
                sei_worker::process::stop_group(pid, Duration::from_secs(1)).await;
            }
            workers.lock().unwrap().remove(&pid);
        });
    }
}

/// Largest object a Worker may upload, the capture policy's hard limit.
const MAX_BLOB: usize = 64 * 1024 * 1024;

/// The daemon's half of one delegated turn: it commits what the Worker reports, before
/// acknowledging it, and publishes live text and committed facts to every subscriber.
pub(crate) struct TurnHost<'a> {
    pub store: &'a StorePool,
    pub session: &'a DelegatedSession,
    pub turn: Arc<crate::live::Turn>,
    blobs: HashMap<String, String>,
    uploaded: HashSet<String>,
    /// The running process group, the vendor's or the check's, stopped here if the Worker
    /// dies before it can.
    harness: Option<u32>,
    checkpoints: Option<&'a crate::checkpoint::Checkpoints>,
    /// The code the turn left, captured before its check ran.
    pub candidate: Option<sei_types::id::CheckpointId>,
}

fn invalid(message: &str) -> SeiError {
    SeiError {
        code: ErrorCode::InvalidParams,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

impl<'a> TurnHost<'a> {
    pub(crate) fn new(
        store: &'a StorePool,
        session: &'a DelegatedSession,
        turn: Arc<crate::live::Turn>,
        checkpoints: Option<&'a crate::checkpoint::Checkpoints>,
    ) -> Self {
        Self {
            store,
            session,
            turn,
            blobs: HashMap::new(),
            uploaded: HashSet::new(),
            harness: None,
            checkpoints,
            candidate: None,
        }
    }

    pub(crate) async fn handle(&mut self, method: &str, params: Value) -> Result<Value, SeiError> {
        match method {
            "worker.process" => {
                self.harness = params["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                Ok(json!({}))
            }
            "worker.delta" => {
                let (Some(block), Some(revision), Some(offset), Some(text)) = (
                    params["block"].as_str(),
                    params["revision"].as_u64(),
                    params["offset"]
                        .as_u64()
                        .and_then(|o| usize::try_from(o).ok()),
                    params["text"].as_str(),
                ) else {
                    return Err(invalid("a delta needs block, revision, offset and text"));
                };
                self.turn.delta(block, revision, offset, text);
                Ok(json!({}))
            }
            "worker.candidate" => {
                let checkpoints = self
                    .checkpoints
                    .ok_or_else(|| invalid("this turn has no check"))?;
                let captured = checkpoints
                    .capture(
                        self.session.workspace_id,
                        self.session.session_id,
                        sei_types::schema::CheckpointKind::TurnEnd,
                        params["turn_id"].as_str().map(str::to_owned),
                    )
                    .await?;
                self.candidate = Some(captured.id);
                Ok(json!({ "candidate_revision": captured.id }))
            }
            "worker.blob" => self.blob(&params).await,
            "worker.events" => self.events(&params).await,
            _ => Err(invalid("unknown Worker method")),
        }
    }

    async fn blob(&mut self, params: &Value) -> Result<Value, SeiError> {
        let sha = params["sha256"]
            .as_str()
            .ok_or_else(|| invalid("sha256 is required"))?;
        let text = params["text"]
            .as_str()
            .ok_or_else(|| invalid("text is required"))?;
        let buffer = self.blobs.entry(sha.to_owned()).or_default();
        if buffer.len() + text.len() > MAX_BLOB {
            self.blobs.remove(sha);
            return Err(invalid("the object exceeds the capture limit"));
        }
        buffer.push_str(text);
        if params["done"] == true {
            let bytes = self.blobs.remove(sha).unwrap_or_default();
            // The digest the event will cite must be the digest of what was stored.
            let digest = self.store.put(bytes.as_bytes()).await?;
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            if hex != sha {
                return Err(invalid("the uploaded object does not match its digest"));
            }
            self.uploaded.insert(hex);
        }
        Ok(json!({}))
    }

    /// Commit one batch, then acknowledge it. A Worker reports only what it observed: messages,
    /// tool calls and results, and its own lost observations. Settling the turn is the host's.
    async fn events(&mut self, params: &Value) -> Result<Value, SeiError> {
        let head = &params["head"];
        let field = |name: &str| {
            head[name]
                .as_i64()
                .ok_or_else(|| invalid("head is incomplete"))
        };
        let expected = ExpectedHead {
            agent_id: self.session.session_id,
            head_segment_id: field("segment_id")?,
            path_version: field("path_version")?,
            stream_seq: field("expected_end_seq")?,
        };
        let facts = params["facts"]
            .as_array()
            .ok_or_else(|| invalid("facts are required"))?;
        let mut events = Vec::with_capacity(facts.len());
        for fact in facts {
            let text = |name: &str| fact[name].as_str().map(str::to_owned);
            let id: EventId = text("id")
                .and_then(|id| id.parse().ok())
                .ok_or_else(|| invalid("a fact needs an event ID"))?;
            let occurred_at = text("occurred_at")
                .filter(|t| t.parse::<jiff::Timestamp>().is_ok())
                .ok_or_else(|| invalid("a fact needs a timestamp"))?;
            let content: EventContent = serde_json::from_value(fact["content"].clone())
                .map_err(|e| invalid(&format!("invalid fact: {e}")))?;
            let actor_kind = match &content {
                EventContent::Assistant { .. } | EventContent::ToolCall(_) => ActorKind::Agent,
                EventContent::ToolResult { result, .. } => {
                    if let Some(sha) = &result.content.blob_sha256
                        && !self.uploaded.contains(sha)
                    {
                        return Err(invalid("a result cites an object that was not uploaded"));
                    }
                    ActorKind::Tool
                }
                EventContent::ExecutionObserved(o)
                    if matches!(o.observation().capture.source, Source::Harness)
                        && !matches!(o.observation().subject, Subject::Turn)
                        && o.observation().phase == Phase::ObservationLost =>
                {
                    ActorKind::Tool
                }
                _ => {
                    return Err(SeiError {
                        code: ErrorCode::ScopeForbidden,
                        message: "a Worker cannot report this kind of fact".into(),
                        retryable: false,
                        details: None,
                    });
                }
            };
            events.push(NewEvent {
                id,
                channel: DiaryChannel::Cli,
                subagent_key: None,
                acts_for_role: TrustRole::Owner,
                turn_id: text("turn_id"),
                causation_event_id: None,
                trace_id: None,
                physical_session_id: Some(self.session.physical_session_id),
                raw_event_id: text("raw_event_id"),
                actor_kind,
                is_state_block: false,
                content,
                occurred_at,
            });
        }
        let receipt = self
            .store
            .append_turn(self.session.physical_session_id, expected, events)
            .await?;
        // Only committed facts reach subscribers, each with its batch's cursor.
        let end = expected.stream_seq + facts.len() as i64;
        let cursor = crate::live::Cursor {
            session: self.session.session_id,
            segment: expected.head_segment_id,
            path_version: expected.path_version,
            seq: end,
            event: receipt
                .appended
                .last()
                .copied()
                .ok_or_else(|| invalid("empty batch"))?,
        }
        .encode();
        for (i, fact) in facts.iter().enumerate() {
            let seq = expected.stream_seq + i as i64 + 1;
            let position = Position::Durable {
                ephemeral: Flag,
                seq: NonZeroU64::new(u64::try_from(seq).unwrap_or(1)).unwrap_or(NonZeroU64::MIN),
                cursor: cursor.clone(),
            };
            let raw = fact["raw_event_id"].as_str();
            let event = crate::live::event_view(
                fact["id"].as_str().unwrap_or_default(),
                &fact["content"]["kind"],
                &fact["content"]["payload_json"],
                seq,
                end,
                fact["turn_id"].as_str(),
                raw,
            );
            self.turn.event(
                raw.and_then(sei_link::live::block_of),
                position,
                json!({ "session_id": self.session.session_id, "event": event }),
            );
        }
        Ok(json!({ "appended": receipt.appended }))
    }
}

/// How the host settles a turn from the Worker's report, or from its absence.
pub(crate) fn settlement(report: Option<&Value>) -> TurnSettlement {
    let outcome = report.map(|r| &r["outcome"]);
    let end = outcome.map(|o| &o["end"]);
    let (outcome_kind, reason) = match end.and_then(|e| e["status"].as_str()) {
        Some("completed") => (
            Outcome::Succeeded,
            "the vendor reported the turn completed".to_owned(),
        ),
        Some("cancelled") => (Outcome::Cancelled, "the turn was cancelled".to_owned()),
        Some("interrupted") => (
            Outcome::Interrupted,
            "the vendor interrupted the turn".to_owned(),
        ),
        Some("blocked") => (
            Outcome::Failed,
            "a request needed an approval nobody could give".to_owned(),
        ),
        Some(_) => (
            Outcome::Failed,
            end.and_then(|e| e["reason"].as_str())
                .unwrap_or("the turn failed")
                .to_owned(),
        ),
        None => (
            Outcome::Unknown,
            "the Worker exited during the turn; nothing was run again".to_owned(),
        ),
    };
    TurnSettlement {
        outcome: outcome_kind,
        reason,
        native_thread_id: outcome
            .and_then(|o| o["thread_id"].as_str())
            .map(str::to_owned),
        turn_id: outcome
            .and_then(|o| o["turn_id"].as_str())
            .map(str::to_owned),
        verification: None,
    }
}

/// Run `activity` in a new Worker process and return its report, `None` if the Worker died
/// first. The Worker sees the base environment plus `env`, the approved variables for this
/// activity, and nothing else. `cancel` asks the Worker to stop its turn; it still reports.
pub(crate) async fn run(
    activity: Value,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    workers: &Workers,
    host: &mut TurnHost<'_>,
    mut cancel: watch::Receiver<bool>,
) -> Result<Option<Value>, SeiError> {
    let fail = |e: io::Error| SeiError {
        code: ErrorCode::Internal,
        message: e.to_string(),
        retryable: false,
        details: None,
    };
    let mut child = tokio::process::Command::new(std::env::current_exe().map_err(fail)?)
        .arg("worker")
        .env_clear()
        .envs(sei_worker::process::base_env())
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(fail)?;
    let pid = child
        .id()
        .ok_or_else(|| fail(io::Error::other("the Worker exited at start")))?;
    workers.lock().unwrap().insert(pid);
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let _reap = Reap {
        pid,
        child: Some(child),
        workers: workers.clone(),
    };
    let cancelling = async {
        let _ = cancel.wait_for(|c| *c).await;
        // The Worker treats SIGTERM as a cancel, freezes what streamed and reports.
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
        std::future::pending::<()>().await;
    };
    let served = serve_link(
        stdout.expect("piped"),
        stdin.expect("piped"),
        activity,
        Some(host),
    );
    let report = tokio::select! {
        report = served => report,
        () = cancelling => unreachable!(),
    };
    if !matches!(report, Ok(Some(_)))
        && let Some(harness) = host.harness
    {
        // shortcut: the group ID could be reused once its leader is reaped; check the process
        // identity when processes are registered.
        sei_worker::process::stop_group(harness, Duration::from_secs(1)).await;
    }
    report.map_err(fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_types::envelope::Envelope;

    #[tokio::test]
    async fn worker_role_connection_is_confined_to_worker_only_methods() {
        let (daemon, worker) = tokio::io::duplex(64 * 1024);
        let (daemon_r, daemon_w) = tokio::io::split(daemon);
        let served = tokio::spawn(serve_link(
            daemon_r,
            daemon_w,
            json!({ "prompt": "p" }),
            None,
        ));
        let (mut r, mut w) = tokio::io::split(worker);
        let mut ask = async |method: &str| {
            let request = Envelope::Request {
                id: method.into(),
                method: method.into(),
                idempotency_key: None,
                traceparent: None,
                params: json!({}),
            };
            frame::write(&mut w, &request).await.unwrap();
            match frame::read(&mut r).await.unwrap() {
                Some(Envelope::Response { reply, .. }) => reply,
                other => panic!("{other:?}"),
            }
        };
        for method in [
            "session.hello",
            "daemon.stop",
            "daemon.status",
            "project.register",
            "project.remove",
            "project.approve_config",
            "workspace.create",
            "workspace.archive",
            "workspace.approve_hooks",
            "session.exec",
            "access.grant",
            "device.list",
            "diary.read",
            "gate.answer",
        ] {
            match ask(method).await {
                Reply::Failure { error, .. } => {
                    assert_eq!(error.code, ErrorCode::ScopeForbidden, "{method}")
                }
                Reply::Success { .. } => panic!("{method} was allowed on a Worker connection"),
            }
        }
        assert!(
            matches!(ask("worker.claim").await, Reply::Success { result, .. } if result["prompt"] == "p")
        );
        assert!(matches!(ask("worker.report").await, Reply::Success { .. }));
        assert_eq!(served.await.unwrap().unwrap(), Some(json!({})));
    }

    /// A Space with one delegated Session, as `sei exec` leaves it before the Worker starts.
    async fn delegated(space: &std::path::Path) -> (StorePool, DelegatedSession) {
        use sei_store::{ProjectStore, WorkspaceStore};
        use sei_types::{
            schema::{CheckoutKind, ProjectKind},
            store::{ProjectRegistration, SessionDelegation, StoreCaller, WorkspaceCreate},
        };
        let pool = StorePool::open(space).unwrap();
        pool.init_space().await.unwrap();
        let registration = ProjectRegistration {
            idempotency_key: "p".into(),
            canonical_key: "git:h/a/demo".into(),
            kind: ProjectKind::Git,
            title: "Demo".into(),
            root_path: "/work/demo".into(),
        };
        let project = pool
            .register_project(&StoreCaller::Host, &registration)
            .await
            .unwrap();
        let create = WorkspaceCreate {
            idempotency_key: "w".into(),
            project_id: project.project_id,
            title: "w".into(),
            kind: CheckoutKind::LocalCheckout,
            root_path: "/work/demo".into(),
            branch: None,
            base_ref: None,
            managed: false,
            repos: None,
        };
        let workspace = pool
            .create_workspace(&StoreCaller::Host, &create)
            .await
            .unwrap();
        let delegation = SessionDelegation {
            idempotency_key: "s".into(),
            workspace_id: workspace.workspace_id,
            title: "t".into(),
            provider: "codex".into(),
            prompt: "fix the build".into(),
            verify: None,
        };
        let session = pool
            .delegate_session(&StoreCaller::Host, &delegation)
            .await
            .unwrap();
        (pool, session)
    }

    #[tokio::test]
    async fn a_worker_cannot_settle_the_turn_or_cite_objects_it_did_not_upload() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, session) = delegated(&dir.path().join("space")).await;
        let turn = crate::live::Turn::new(session.session_id);
        let (mut frames, _) = turn.subscribe();
        let mut host = TurnHost::new(&pool, &session, turn, None);
        // The turn's prompt is already on the stream.
        let start = pool.stream_head(session.session_id).await.unwrap();
        let head = json!({ "segment_id": start.head_segment_id,
                           "path_version": start.path_version, "expected_end_seq": start.stream_seq });
        let fact = |id: &str, content: Value| json!({ "id": id, "occurred_at": "2026-12-21T20:00:00Z", "content": content });
        let batch = |facts: Vec<Value>| json!({ "head": head, "facts": facts });

        // Settling the turn is the host's: a Worker's claim that it succeeded is refused.
        let forged = fact(
            "evt_01KD0000000000000000000001",
            json!({ "kind": "execution.observed", "payload_json": {
            "scope": "turn", "phase": "settled", "outcome": "succeeded", "reason": "trust me",
            "capture": { "source": "host", "completeness": "complete" } } }),
        );
        let err = host
            .handle("worker.events", batch(vec![forged]))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ScopeForbidden);

        // A result may cite only an object this turn uploaded, under its true digest.
        let cited = |sha: &str| {
            fact(
                "evt_01KD0000000000000000000002",
                json!({ "kind": "tool.result", "payload_json": {
            "tool_call_id": "c1", "is_error": false, "content_blocks": [{ "type": "text", "text": "preview" }],
            "blob_sha256": sha } }),
            )
        };
        let sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"; // sha256("hello")
        let err = host
            .handle("worker.events", batch(vec![cited(sha)]))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        let lie = json!({ "sha256": sha, "text": "not hello", "done": true });
        assert!(host.handle("worker.blob", lie).await.is_err());
        let err = host
            .handle("worker.events", batch(vec![cited(sha)]))
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::InvalidParams,
            "a refused upload is not citable"
        );
        for (text, done) in [("hel", false), ("lo", true)] {
            host.handle(
                "worker.blob",
                json!({ "sha256": sha, "text": text, "done": done }),
            )
            .await
            .unwrap();
        }
        assert!(
            frames.try_recv().is_err(),
            "nothing reaches the client before a commit"
        );
        host.handle("worker.events", batch(vec![cited(sha)]))
            .await
            .unwrap();
        // Subscribers see the fact only now, at its durable position.
        let Some(crate::live::Frame {
            topic,
            position: Position::Durable { seq, .. },
            ..
        }) = frames.try_recv().ok()
        else {
            panic!("the committed fact was not forwarded");
        };
        assert_eq!((topic, seq.get()), ("agent.event", 2));
        assert_eq!(
            pool.get(&{
                let mut d = [0u8; 32];
                for (i, b) in d.iter_mut().enumerate() {
                    *b = u8::from_str_radix(&sha[2 * i..2 * i + 2], 16).unwrap();
                }
                d
            })
            .await
            .unwrap()
            .as_deref(),
            Some(&b"hello"[..])
        );
    }
}
