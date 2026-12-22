//! The daemon's side of a Worker: start `sei worker` with its stdio as the link, serve that link
//! as `WorkerOnly`, and make sure the Worker's process group is gone afterwards.
use sei_link::frame;
use sei_store::{BlobStore, QueueStore, SessionStore, sqlite::StorePool};
use sei_types::{
    envelope::{Envelope, Flag, Position, Reply},
    error::{ErrorCode, SeiError},
    event::{EventContent, Outcome, Phase, Source, Subject},
    id::{EventId, ProjectId},
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{DelegatedSession, ExpectedHead, NewEvent, TurnSettlement},
};
use sei_worker::session::Hold;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io,
    num::NonZeroU64,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch},
};

/// How long a Worker gets to cancel its turn and stop its harness before it is killed. Its
/// process groups then stop themselves.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(8);

/// A `WorkerOnly` connection reaches only the Worker methods; every management method is
/// refused whatever the Worker sends.
fn admit(method: &str) -> Result<(), SeiError> {
    match method {
        "worker.claim" | "worker.report" | "worker.events" | "worker.delta" | "worker.blob"
        | "worker.process" | "worker.check" | "worker.candidate" | "worker.steer"
        | "worker.steered" | "worker.running" | "worker.opened" | "worker.handed_over" => Ok(()),
        _ => Err(SeiError {
            code: ErrorCode::ScopeForbidden,
            message: format!("a Worker connection cannot call {method}"),
            retryable: false,
            details: None,
        }),
    }
}

/// Read a Worker's frames for as long as the link lasts. What runs without a turn is noted on
/// `hold` as it arrives; everything else waits for the next turn or sweep.
///
/// Unbounded, so a full queue never hides a changed count. During a turn a Worker waits for
/// each reply, so little can queue up.
fn read_link<R>(mut reader: R, hold: Arc<Hold>) -> mpsc::UnboundedReceiver<Envelope>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(frame)) = frame::read(&mut reader).await {
            if let Envelope::Event { data, .. } = &frame {
                hold.set(data["pending"].as_array().map_or(0, Vec::len));
                if data["facts"].as_array().is_none_or(Vec::is_empty) {
                    continue;
                }
            }
            if tx.send(frame).is_err() {
                break;
            }
        }
        // The Worker is gone, and its work with it.
        hold.set(0);
    });
    rx
}

/// The facts a background event carries.
fn facts(mut data: Value) -> Vec<Value> {
    match data["facts"].take() {
        Value::Array(facts) => facts,
        _ => Vec::new(),
    }
}

/// The daemon's end of one Worker link.
struct Link<W> {
    frames: mpsc::UnboundedReceiver<Envelope>,
    writer: W,
    /// A claim the Worker made that has no activity yet.
    claim: Option<String>,
    /// Facts about work that ended without a turn, not yet stored.
    late: Vec<Value>,
}

impl<W: AsyncWrite + Unpin> Link<W> {
    /// Take in what arrived without a turn. `false` when the Worker is gone.
    fn drain(&mut self) -> bool {
        loop {
            match self.frames.try_recv() {
                Ok(Envelope::Event { data, .. }) => self.late(data),
                Ok(Envelope::Request { id, method, .. }) if method == "worker.claim" => {
                    self.claim = Some(id);
                }
                // An idle Worker has nothing else to ask.
                Ok(_) => return false,
                Err(mpsc::error::TryRecvError::Empty) => return true,
                Err(mpsc::error::TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn late(&mut self, data: Value) {
        self.late.extend(facts(data));
    }

    async fn reply(&mut self, id: String, result: Result<Value, SeiError>) -> io::Result<()> {
        let reply = match result {
            Ok(result) => Reply::Success { ok: Flag, result },
            Err(error) => Reply::Failure { ok: Flag, error },
        };
        frame::write(&mut self.writer, &Envelope::Response { id, reply }).await
    }

    /// Hand out `activity`, pass what the Worker reports during the turn to `host`, return the
    /// final report. `None` when the Worker left without reporting; `given` says whether it
    /// had taken the activity by then.
    async fn serve(
        &mut self,
        activity: Value,
        mut host: Option<&mut TurnHost<'_>>,
        given: &mut bool,
    ) -> io::Result<Option<Value>> {
        if let Some(id) = self.claim.take() {
            *given = true;
            self.reply(id, Ok(activity.clone())).await?;
        }
        let turn = host.as_ref().map(|host| host.turn.clone());
        loop {
            let frame = tokio::select! {
                frame = self.frames.recv() => frame,
                () = async {
                    match &turn {
                        Some(turn) => turn.steer.notified().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Only a nudge. The Worker asks for the guidance while its turn runs.
                    let nudge = Envelope::Event {
                        sub_id: String::new(),
                        topic: "turn.steer".into(),
                        position: Position::Live { ephemeral: Flag },
                        data: Value::Null,
                    };
                    frame::write(&mut self.writer, &nudge).await?;
                    continue;
                }
            };
            let Some(frame) = frame else {
                return Ok(None);
            };
            let (id, method, params) = match frame {
                Envelope::Request {
                    id, method, params, ..
                } => (id, method, params),
                Envelope::Event { data, .. } => {
                    self.late(data);
                    continue;
                }
                _ => return Ok(None),
            };
            let result = match admit(&method) {
                Err(e) => Err(e),
                Ok(()) => match method.as_str() {
                    "worker.claim" => {
                        *given = true;
                        Ok(activity.clone())
                    }
                    "worker.report" => Ok(json!({})),
                    _ => match host.as_deref_mut() {
                        Some(host) => host.handle(&method, params.clone()).await,
                        None => Ok(json!({})),
                    },
                },
            };
            let report = (result.is_ok() && method == "worker.report").then_some(params);
            let written = self.reply(id, result).await;
            if report.is_some() {
                return Ok(report);
            }
            written?;
        }
    }
}

/// A Worker with its vendor process loaded, serving one Session's turns.
pub(crate) struct Runtime {
    /// The last turn it was given.
    pub session: DelegatedSession,
    pub project: ProjectId,
    /// The approved variables it was started with.
    pub env: Vec<String>,
    /// The harness it runs, and the vendor thread that is open in it.
    pub harness: String,
    pub thread: Option<String>,
    running: Option<Running>,
}

struct Running {
    pid: u32,
    child: tokio::process::Child,
    link: Link<tokio::process::ChildStdin>,
    /// The process groups the Worker started. If it dies, their guards stop them; this end
    /// only looks whether they are gone.
    groups: Groups,
    /// Temporary files of the Worker and everything it runs.
    tmp: std::path::PathBuf,
}

/// The vendor's process group and the running check's.
#[derive(Clone, Copy, Default)]
pub(crate) struct Groups {
    harness: Option<u32>,
    check: Option<u32>,
}

impl Running {
    /// Close the link, which asks the Worker to stop its vendor process and leave. Returns
    /// the facts not stored yet, including what it said on the way out, and whether every
    /// process it started was seen gone.
    async fn stop(self) -> (Vec<Value>, bool) {
        let Self {
            mut child,
            mut link,
            groups,
            tmp,
            ..
        } = self;
        link.drain();
        let Link {
            mut frames,
            writer,
            mut late,
            ..
        } = link;
        drop(writer);
        let left = tokio::time::timeout(STOP_GRACE, child.wait()).await;
        if left.is_err() {
            // Not waited on yet, so this is still our child.
            let _ = child.kill().await;
        }
        let mut clean = true;
        if !matches!(left, Ok(Ok(status)) if status.success()) {
            for group in [groups.harness, groups.check].into_iter().flatten() {
                clean &= sei_worker::process::gone_within(group, STOP_GRACE).await;
            }
        }
        // What is left here if this fails goes when the next daemon starts.
        if clean {
            let _ = tokio::fs::remove_dir_all(tmp).await;
        }
        while let Ok(frame) = frames.try_recv() {
            if let Envelope::Event { data, .. } = frame {
                late.extend(facts(data));
            }
        }
        (late, clean)
    }
}

impl Drop for Runtime {
    /// Covers every path that does not wait for the stop, including a cancelled request.
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            tokio::spawn(async move { running.stop().await });
        }
    }
}

impl Runtime {
    /// Start a Worker. It sees the base environment plus `values`, the approved variables for
    /// this Session, and nothing else. `tmp` is its own temporary directory, removed with it.
    pub(crate) fn start(
        session: &DelegatedSession,
        project: ProjectId,
        harness: String,
        env: Vec<String>,
        values: Vec<(std::ffi::OsString, std::ffi::OsString)>,
        tmp: std::path::PathBuf,
    ) -> io::Result<sei_worker::session::Loaded<Self>> {
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&tmp)?;
        }
        let mut child = tokio::process::Command::new(std::env::current_exe()?)
            .arg("worker")
            .env_clear()
            .envs(sei_worker::process::base_env())
            .envs(values)
            .env("TMPDIR", &tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("the Worker exited at start"))?;
        let hold = Arc::<Hold>::default();
        let link = Link {
            frames: read_link(child.stdout.take().expect("piped"), hold.clone()),
            writer: child.stdin.take().expect("piped"),
            claim: None,
            late: Vec::new(),
        };
        Ok(sei_worker::session::Loaded {
            runtime: Self {
                session: session.clone(),
                project,
                env,
                harness,
                thread: None,
                running: Some(Running {
                    pid,
                    child,
                    link,
                    groups: Groups::default(),
                    tmp,
                }),
            },
            hold,
        })
    }

    /// Give the Worker one turn and return its report, `None` if it died first. `cancel` asks
    /// it to stop the turn; it still reports. `given` is false when it never got the turn.
    pub(crate) async fn turn(
        &mut self,
        activity: Value,
        host: &mut TurnHost<'_>,
        mut cancel: watch::Receiver<bool>,
        given: &mut bool,
    ) -> io::Result<Option<Value>> {
        let running = self.running.as_mut().expect("not stopped");
        self.session = host.session.clone();
        host.groups = Groups {
            check: None,
            ..running.groups
        };
        let pid = running.pid;
        let cancelling = async {
            let _ = cancel.wait_for(|c| *c).await;
            // The Worker treats SIGTERM as a cancel, freezes what streamed and reports.
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
            tokio::time::sleep(STOP_GRACE).await;
            // It is stuck. Without it the link ends, and so does the turn. Nothing waits on
            // the Worker during a turn, so the PID is still its own.
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            std::future::pending::<()>().await;
        };
        let report = tokio::select! {
            report = running.link.serve(activity, Some(host), given) => report,
            () = cancelling => unreachable!(),
        };
        running.groups = host.groups;
        self.thread = report
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(|report| report["outcome"]["thread_id"].as_str().map(str::to_owned));
        report
    }

    /// Take in and store what happened without a turn. `false` when the Worker is gone.
    pub(crate) async fn settle(&mut self, store: &StorePool) -> Result<bool, SeiError> {
        let alive = self.alive();
        let link = &self.running.as_ref().expect("not stopped").link;
        let events = self.late_events(&link.late);
        if !events.is_empty() {
            store.append_late(&self.session, events).await?;
        }
        let link = &mut self.running.as_mut().expect("not stopped").link;
        link.late.clear();
        Ok(alive)
    }

    /// Whether the Worker is still there. What it said stays queued for [`Self::settle`].
    pub(crate) fn alive(&mut self) -> bool {
        self.running.as_mut().is_some_and(|r| r.link.drain())
    }

    /// Stop the Worker and everything it started, and wait until it is gone. Returns the
    /// events it left to store, and whether every process was seen gone.
    pub(crate) async fn shutdown(mut self) -> (Vec<NewEvent>, bool) {
        match self.running.take() {
            Some(running) => {
                let (late, clean) = running.stop().await;
                (self.late_events(&late), clean)
            }
            None => (Vec::new(), true),
        }
    }

    /// Facts about work that ended without a turn, as events.
    fn late_events(&self, facts: &[Value]) -> Vec<NewEvent> {
        facts
            .iter()
            // One malformed fact does not hold back the rest.
            .filter_map(|fact| new_event(&self.session, fact, &HashSet::new()).ok())
            .collect()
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
    /// Told when what is known about an input changes.
    queues: &'a watch::Sender<()>,
    blobs: HashMap<String, String>,
    uploaded: HashSet<String>,
    groups: Groups,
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
        queues: &'a watch::Sender<()>,
        checkpoints: Option<&'a crate::checkpoint::Checkpoints>,
    ) -> Self {
        Self {
            store,
            session,
            turn,
            queues,
            blobs: HashMap::new(),
            uploaded: HashSet::new(),
            groups: Groups::default(),
            checkpoints,
            candidate: None,
        }
    }

    pub(crate) async fn handle(&mut self, method: &str, params: Value) -> Result<Value, SeiError> {
        match method {
            "worker.process" | "worker.check" => {
                let pid = params["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                if method == "worker.check" {
                    self.groups.check = pid;
                } else {
                    self.groups.harness = pid;
                }
                Ok(json!({}))
            }
            "worker.running" => {
                *self.turn.tools.lock().unwrap() = serde_json::from_value(params["tools"].clone())
                    .map_err(|_| invalid("running tools need a name and a start"))?;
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
            "worker.steer" => {
                let steer = self.store.take_steer(self.session).await?;
                if steer.is_some() {
                    self.told();
                }
                Ok(json!(steer))
            }
            "worker.steered" => {
                let item = params["queue_item_id"]
                    .as_str()
                    .and_then(|id| id.parse().ok());
                let state = serde_json::from_value(params["state"].clone()).ok();
                let (Some(item), Some(state)) = (item, state) else {
                    return Err(invalid("guidance needs its ID and what became of it"));
                };
                let reason = params["reason"].as_str().unwrap_or_default().to_owned();
                let end = self
                    .store
                    .note_steer(self.session, item, state, reason)
                    .await?;
                self.told();
                Ok(json!({ "expected_end_seq": end }))
            }
            "worker.opened" => {
                let opened = serde_json::from_value(params)
                    .map_err(|_| invalid("an open thread needs to say if it was resumed"))?;
                let given = self.store.hand_over(self.session, &opened).await?;
                self.told();
                Ok(json!(given))
            }
            "worker.handed_over" => {
                let state = serde_json::from_value(params["state"].clone()).ok();
                let (Some(state), Some(thread)) = (state, params["native_thread_id"].as_str())
                else {
                    return Err(invalid("a handover needs its thread and what became of it"));
                };
                let next = self
                    .store
                    .note_handover(self.session, state, thread)
                    .await?;
                self.told();
                Ok(json!(next))
            }
            _ => Err(invalid("unknown Worker method")),
        }
    }

    /// The host itself wrote about an input: followers read it from history.
    fn told(&self) {
        self.turn.committed();
        self.queues.send_replace(());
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
            events.push(new_event(self.session, fact, &self.uploaded)?);
        }
        let view = crate::live::view(self.store).await?;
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
            view,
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

/// A Worker's fact as an event of `session`'s vendor session. The kinds that are the host's to
/// state are refused.
fn new_event(
    session: &DelegatedSession,
    fact: &Value,
    uploaded: &HashSet<String>,
) -> Result<NewEvent, SeiError> {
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
                && !uploaded.contains(sha)
            {
                return Err(invalid("a result cites an object that was not uploaded"));
            }
            ActorKind::Tool
        }
        EventContent::ExecutionObserved(o)
            if matches!(o.observation().capture.source, Source::Harness)
                // How the turn itself ended is the host's to say.
                && (!matches!(o.observation().subject, Subject::Turn)
                    || o.observation().phase == Phase::Progress)
                && matches!(
                    o.observation().phase,
                    Phase::ObservationLost | Phase::Progress | Phase::Settled
                ) =>
        {
            ActorKind::Tool
        }
        EventContent::Compaction(_) => ActorKind::System,
        _ => {
            return Err(SeiError {
                code: ErrorCode::ScopeForbidden,
                message: "a Worker cannot report this kind of fact".into(),
                retryable: false,
                details: None,
            });
        }
    };
    Ok(NewEvent {
        id,
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: text("turn_id"),
        causation_event_id: None,
        trace_id: None,
        physical_session_id: Some(session.physical_session_id),
        raw_event_id: text("raw_event_id"),
        actor_kind,
        is_state_block: false,
        content,
        occurred_at,
    })
}

/// How the host settles a turn from the Worker's report, or from its absence.
pub(crate) fn settlement(report: Option<&Value>, session: &DelegatedSession) -> TurnSettlement {
    let outcome = report.map(|r| &r["outcome"]);
    if let Some(why) = outcome.and_then(|o| o["not_sent"].as_str()) {
        return TurnSettlement {
            outcome: Outcome::NotRun,
            reason: outcome
                .and_then(|o| o["end"]["reason"].as_str())
                .unwrap_or("the prompt was not sent")
                .to_owned(),
            // Kept unless the vendor said the thread is gone, so a later try can continue it.
            // One that was opened in its place got nothing worth continuing.
            native_thread_id: session.resume_thread_id.clone().filter(|thread| {
                let opened = outcome.and_then(|o| o["thread_id"].as_str());
                why == "unavailable" && opened.is_none_or(|opened| opened == thread)
            }),
            turn_id: None,
            model: None,
            verification: None,
        };
    }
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
        // It may have worked on the prompt, so this must not read as a failure to try again.
        Some("unknown") => (
            Outcome::Unknown,
            end.and_then(|e| e["reason"].as_str())
                .unwrap_or("nobody saw how the turn ended")
                .to_owned(),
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
        model: outcome.and_then(|o| o["model"].as_str()).map(str::to_owned),
        verification: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_types::envelope::Envelope;

    #[tokio::test]
    async fn worker_role_connection_is_confined_to_worker_only_methods() {
        let (daemon, worker) = tokio::io::duplex(64 * 1024);
        let (daemon_r, daemon_w) = tokio::io::split(daemon);
        let served = tokio::spawn(async move {
            let mut link = Link {
                frames: read_link(daemon_r, Arc::default()),
                writer: daemon_w,
                claim: None,
                late: Vec::new(),
            };
            let mut given = false;
            link.serve(json!({ "prompt": "p" }), None, &mut given).await
        });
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
            model: None,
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
        let queues = watch::channel(()).0;
        let mut host = TurnHost::new(&pool, &session, turn, &queues, None);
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
