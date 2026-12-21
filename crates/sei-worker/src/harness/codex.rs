//! Codex through `codex app-server`. The Worker starts the one process, hands its stdio to the
//! client with `from_child_parts`, answers its approval requests from the policy, and stops the
//! whole process group when the turn ends; the client never starts or retries a process.
use super::{NotSent, Out, TurnEnd, TurnOutcome};
use crate::{
    policy::{Access, Decision, Policy},
    process,
    stream::{self, Block, Redactor},
};
use sei_codex_app_server_client::{
    ChildParts, ClientError, Connection, ConnectionBuilder, ServerRequestConfig,
    ServerRequestContext, ServerRequestHandler, ThreadHandle,
    protocol::{
        InboundNotification, InboundServerRequest, Notification, ServerRequest,
        codex_codes::{ClientInfo, JsonRpcErrorData},
    },
};
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    future::Future,
    io,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};

/// Live text from one stream is merged over this window before it is sent.
const LIVE_WINDOW: Duration = Duration::from_millis(50);

pub struct TurnSpec {
    /// The `codex` binary.
    pub program: PathBuf,
    /// The workspace the turn works in; Codex may write only inside it.
    pub cwd: PathBuf,
    pub prompt: String,
    /// Continue this vendor thread instead of starting one. When it cannot be resumed the
    /// prompt is never sent.
    pub resume_thread_id: Option<String>,
    /// The complete child environment, from [`process::clean_env`].
    pub env: Vec<(OsString, OsString)>,
    pub policy: Policy,
    pub capture: sei_types::event::CapturePolicy,
    /// Every output leaves through this; it holds the secret values this turn was given.
    pub redactor: Arc<Redactor>,
    /// Ordered reports to the daemon. Bounded, so a slow link slows the turn instead of growing.
    pub out: mpsc::Sender<Out>,
}

/// One loaded `codex app-server` with its thread. It serves turn after turn until stopped.
pub struct Runtime {
    pid: u32,
    connection: Connection,
    thread: ThreadHandle,
    approvals: Arc<Approvals>,
    /// Commands that have started and not yet reported a result: their redacted command lines.
    tools: HashMap<String, String>,
    /// Subagent threads with a turn in progress.
    subagents: HashSet<String>,
}

impl Runtime {
    /// Start Codex and open its thread. Nothing of the process is left when this fails.
    async fn start(spec: &TurnSpec) -> Result<Self, (NotSent, io::Error)> {
        let child = process::command(
            &spec.program,
            &["app-server", "--listen", "stdio://"],
            &spec.cwd,
            &spec.env,
        )
        .spawn()
        .map_err(unavailable)?;
        let pid = child
            .id()
            .ok_or_else(|| unavailable("codex exited at start"))?;
        // The daemon stops this group if the Worker dies before it can.
        let _ = spec.out.send(Out::Process(pid)).await;
        let approvals = Arc::new(Approvals {
            policy: spec.policy.clone(),
            cwd: spec.cwd.clone(),
            blocked: Mutex::default(),
            changed: Notify::new(),
        });
        match open(child, spec, approvals.clone()).await {
            Ok((connection, thread)) => Ok(Self {
                pid,
                connection,
                thread,
                approvals,
                tools: HashMap::new(),
                subagents: HashSet::new(),
            }),
            Err(e) => {
                stop(pid).await;
                Err(e)
            }
        }
    }

    /// Work that goes on although no turn is running.
    pub fn background(&self) -> usize {
        self.tools.len() + self.subagents.len()
    }

    /// Wait for background work to change; its facts, if any, are safe to send. `None` when
    /// Codex is gone. Cancel safe.
    pub async fn idle(&mut self, redactor: &Arc<Redactor>) -> Option<Vec<Value>> {
        loop {
            let event = self.thread.next_event().await?;
            if let Some(subagent) = event.subagent_thread_id {
                let before = self.subagents.len();
                track(&mut self.subagents, &subagent.to_string(), event.event);
                if self.subagents.len() != before {
                    return Some(Vec::new());
                }
                continue;
            }
            let Some((method, params)) = read(event.event) else {
                continue;
            };
            let item = &params["item"];
            if method != "item/completed" || item["type"] != "commandExecution" {
                continue;
            }
            let id = item["id"].as_str().unwrap_or_default();
            if self.tools.remove(id).is_none() {
                continue;
            }
            let output = item["aggregatedOutput"].as_str().unwrap_or_default();
            let (result, _) = stream::tool_output(output, redactor, &Default::default());
            let exit = item["exitCode"].as_i64();
            let failed = exit.is_some_and(|c| c != 0) || item["status"] == "failed";
            return Some(vec![tool_fact(
                id,
                json!({ "phase": "settled", "outcome": if failed { "failed" } else { "succeeded" },
                    "reason": exit.map_or("finished after its turn ended".to_owned(),
                        |c| format!("finished after its turn ended, with exit code {c}")),
                    "content_blocks": [{ "type": "text", "text": result["text"] }] }),
            )]);
        }
    }

    /// Stop Codex and everything it started. Returns the facts about work this cuts short.
    pub async fn stop(mut self) -> Vec<Value> {
        let lost = lost(std::mem::take(&mut self.tools));
        let pid = self.pid;
        // Closing stdin asks Codex to leave.
        drop(self);
        stop(pid).await;
        lost
    }
}

/// Give a process group whose stdin is closed a second to leave, then stop the whole group.
async fn stop(pid: u32) {
    // shortcut: the group is signalled after the leader is reaped, so a reused group ID could
    // be hit in that window; check start time and the run marker when processes are registered.
    tokio::time::sleep(Duration::from_millis(100)).await;
    if process::group_alive(pid) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        process::stop_group(pid, Duration::from_secs(3)).await;
    }
}

fn tool_fact(id: &str, state: Value) -> Value {
    let mut payload = json!({ "scope": "tool", "tool_call_id": id,
        "capture": { "source": "harness", "completeness": "complete" } });
    for (key, value) in state.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    json!({
        "id": format!("evt_{}", ulid::Ulid::generate()),
        "occurred_at": jiff::Timestamp::now().to_string(),
        "content": { "kind": "execution.observed", "payload_json": payload },
    })
}

fn lost(tools: HashMap<String, String>) -> Vec<Value> {
    tools
        .into_keys()
        .map(|id| {
            tool_fact(
                &id,
                json!({ "phase": "observation_lost", "outcome": "unknown",
                    "reason": "Codex was stopped before the command reported a result",
                    "capture": { "source": "harness", "completeness": "unknown" } }),
            )
        })
        .collect()
}

/// Run one turn on `runtime`, starting it first when there is none. The runtime stays only
/// after a turn that completed; after any other end its process group is gone when this
/// returns. `cancel` resolving interrupts the turn.
pub async fn run_turn(
    runtime: &mut Option<Runtime>,
    spec: TurnSpec,
    cancel: impl Future<Output = ()>,
) -> io::Result<TurnOutcome> {
    let mut loaded = match runtime.take() {
        Some(loaded) => loaded,
        None => match Runtime::start(&spec).await {
            Ok(loaded) => loaded,
            Err((why, reason)) if spec.resume_thread_id.is_some() => {
                let mut outcome = TurnOutcome::failed(format!(
                    "the vendor thread could not be resumed, so the prompt was not sent: {reason}"
                ));
                outcome.not_sent = Some(why);
                return Ok(outcome);
            }
            Err((_, e)) => return Err(e),
        },
    };
    let mut capture = Capture {
        policy: spec.capture,
        redactor: spec.redactor,
        out: spec.out,
        started: Instant::now(),
        blocks: HashMap::new(),
        tools: std::mem::take(&mut loaded.tools),
        turn_id: None,
    };
    let result = drive(&mut loaded, &spec.prompt, &mut capture, cancel).await;
    let stays = matches!(&result, Ok(outcome) if outcome.end == TurnEnd::Completed);
    // Whatever was still open when the turn stopped is frozen, in one batch.
    loaded.tools = capture.close(stays).await;
    if stays {
        *runtime = Some(loaded);
    } else {
        loaded.stop().await;
    }
    result
}

/// A failure that says nothing about whether the vendor still has the thread.
fn unavailable(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> (NotSent, io::Error) {
    (NotSent::Unavailable, io::Error::other(e))
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> io::Result<T> {
    serde_json::from_value(v).map_err(io::Error::other)
}

async fn open(
    child: tokio::process::Child,
    spec: &TurnSpec,
    approvals: Arc<Approvals>,
) -> Result<(Connection, ThreadHandle), (NotSent, io::Error)> {
    let parts =
        ChildParts::from_child(child).ok_or_else(|| unavailable("codex stdio not piped"))?;
    let info = ClientInfo {
        name: "sei".into(),
        title: None,
        version: env!("CARGO_PKG_VERSION").into(),
    };
    let connection = ConnectionBuilder::new(info, ServerRequestConfig::Handler(approvals))
        .from_child_parts(parts)
        .await
        .map_err(unavailable)?;
    let mut settings =
        json!({ "cwd": spec.cwd, "approvalPolicy": "on-request", "sandbox": "workspace-write" });
    let thread = match &spec.resume_thread_id {
        None => {
            let settings = params(settings).map_err(unavailable)?;
            connection
                .thread_start(settings)
                .await
                .map_err(unavailable)?
                .handle
        }
        Some(id) => {
            settings["threadId"] = json!(id);
            let settings = params(settings).map_err(unavailable)?;
            connection
                .thread_resume(settings)
                .await
                .map_err(|e| match &e {
                    // Only Codex's own word that the thread is missing ends it.
                    ClientError::RpcRefusal { message, .. }
                        if ["no rollout found", "thread not found"]
                            .iter()
                            .any(|gone| message.to_lowercase().contains(gone)) =>
                    {
                        (
                            NotSent::ThreadGone,
                            io::Error::other("Codex no longer has it"),
                        )
                    }
                    _ => unavailable(e),
                })?
                .handle
        }
    };
    Ok((connection, thread))
}

async fn drive(
    runtime: &mut Runtime,
    prompt: &str,
    capture: &mut Capture,
    cancel: impl Future<Output = ()>,
) -> io::Result<TurnOutcome> {
    let Runtime {
        connection,
        thread,
        approvals,
        subagents,
        ..
    } = runtime;
    // A request refused while no turn was running does not block this one.
    approvals.blocked.lock().unwrap().clear();
    let mut outcome = TurnOutcome {
        end: TurnEnd::Interrupted,
        thread_id: Some(thread.thread_id().to_owned()),
        ..TurnOutcome::failed(String::new())
    };
    // Raw, so a reply that drifted from the pinned schema still yields the turn ID.
    let started = connection
        .raw_request(
            "turn/start",
            Some(json!({ "threadId": thread.thread_id(), "input": [{ "type": "text", "text": prompt }] })),
        )
        .await
        .map_err(io::Error::other)?;
    let turn_id = started["turn"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    outcome.turn_id = Some(turn_id.clone());
    capture.turn_id = Some(turn_id.clone());
    tokio::pin!(cancel);
    let mut window = tokio::time::interval(LIVE_WINDOW);
    loop {
        tokio::select! {
            event = thread.next_event() => {
                let Some(event) = event else {
                    outcome.end = TurnEnd::Failed { reason: "codex closed the connection".into() };
                    break;
                };
                if let Some(subagent) = event.subagent_thread_id {
                    track(subagents, &subagent.to_string(), event.event);
                    continue;
                }
                if let Some(end) = capture.observe(&mut outcome, event.event).await {
                    outcome.end = end;
                    break;
                }
            }
            _ = window.tick() => capture.flush().await,
            () = approvals.changed.notified() => {
                if approvals.blocked.lock().unwrap().is_empty() {
                    continue;
                }
                // Refused without anyone to ask: stop now rather than wait for the turn to end.
                let _ = tokio::time::timeout(Duration::from_secs(1), thread.turn_interrupt(&turn_id)).await;
                outcome.end = TurnEnd::Blocked { requests: approvals.blocked.lock().unwrap().clone() };
                break;
            }
            () = &mut cancel => {
                let _ = tokio::time::timeout(Duration::from_secs(1), thread.turn_interrupt(&turn_id)).await;
                outcome.end = TurnEnd::Cancelled;
                break;
            }
        }
    }
    Ok(outcome)
}

/// Whether a subagent thread is working, from its own turn notifications.
fn track(subagents: &mut HashSet<String>, thread: &str, event: InboundNotification) {
    match read(event) {
        Some((method, _)) if method == "turn/started" => {
            subagents.insert(thread.to_owned());
        }
        Some((method, _)) if method == "turn/completed" || method == "thread/closed" => {
            subagents.remove(thread);
        }
        _ => {}
    }
}

/// A notification as its method and JSON payload, so a schema drift still settles a turn.
fn read(event: InboundNotification) -> Option<(String, Value)> {
    let (method, params) = match event {
        InboundNotification::Typed(typed) => match *typed {
            Notification::ItemStarted(n) => ("item/started", serde_json::to_value(n)),
            Notification::ItemCompleted(n) => ("item/completed", serde_json::to_value(n)),
            Notification::AgentMessageDelta(n) => {
                ("item/agentMessage/delta", serde_json::to_value(n))
            }
            Notification::TurnStarted(n) => ("turn/started", serde_json::to_value(n)),
            Notification::TurnCompleted(n) => ("turn/completed", serde_json::to_value(n)),
            Notification::ThreadClosed(n) => ("thread/closed", serde_json::to_value(n)),
            _ => return None,
        },
        InboundNotification::MalformedKnown {
            method, raw_params, ..
        }
        | InboundNotification::Unknown { method, raw_params } => {
            return Some((method, raw_params.unwrap_or_default()));
        }
        _ => return None,
    };
    Some((method.to_owned(), params.unwrap_or_default()))
}

/// What the turn has streamed so far and where its facts go.
struct Capture {
    policy: sei_types::event::CapturePolicy,
    redactor: Arc<Redactor>,
    out: mpsc::Sender<Out>,
    started: Instant,
    /// Agent messages that have started streaming and not yet completed.
    blocks: HashMap<String, Block>,
    /// Commands that have started and not yet reported a result: their redacted command lines.
    tools: HashMap<String, String>,
    turn_id: Option<String>,
}

impl Capture {
    fn fact(&self, raw_event_id: Option<String>, content: Value) -> Value {
        json!({
            "id": format!("evt_{}", ulid::Ulid::generate()),
            "turn_id": self.turn_id,
            "raw_event_id": raw_event_id,
            "occurred_at": jiff::Timestamp::now().to_string(),
            "content": content,
        })
    }

    async fn send(&self, out: Out) {
        // The link is gone only when the daemon is; the turn is then being cancelled anyway.
        let _ = self.out.send(out).await;
    }

    async fn flush(&mut self) {
        let deltas: Vec<_> = self.blocks.values_mut().filter_map(Block::flush).collect();
        for delta in deltas {
            self.send(Out::Delta(delta)).await;
        }
    }

    /// Fold one event in; `Some` when the turn ended. Payloads are read as JSON so a schema
    /// drift still settles the turn. Only a completed item becomes a fact: a command that has
    /// started but not finished never yields a `tool.call`.
    async fn observe(
        &mut self,
        outcome: &mut TurnOutcome,
        event: InboundNotification,
    ) -> Option<TurnEnd> {
        let (method, params) = read(event)?;
        let item = &params["item"];
        let id = item["id"].as_str().unwrap_or_default().to_owned();
        let now = Instant::now();
        match (method.as_str(), item["type"].as_str()) {
            ("item/agentMessage/delta", _) => {
                let block = params["itemId"].as_str().unwrap_or_default().to_owned();
                let (redactor, started, policy) =
                    (self.redactor.clone(), self.started, &self.policy);
                self.blocks
                    .entry(block.clone())
                    .or_insert_with(|| Block::new(block, redactor, started, policy))
                    .delta(params["delta"].as_str().unwrap_or_default(), now, policy);
            }
            ("item/started", Some("commandExecution")) => {
                let command = self
                    .redactor
                    .all(item["command"].as_str().unwrap_or_default())
                    .text;
                self.tools.insert(id, command);
            }
            ("item/completed", Some("agentMessage")) => {
                let block = self.blocks.remove(&id).unwrap_or_else(|| {
                    Block::new(
                        id.clone(),
                        self.redactor.clone(),
                        self.started,
                        &self.policy,
                    )
                });
                let fact = block.complete(
                    item["text"].as_str().unwrap_or_default(),
                    &self.redactor,
                    now,
                );
                outcome.message = fact["payload_json"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let fact = self.fact(Some(format!("{id}#message")), fact);
                self.send(Out::Facts(vec![fact])).await;
            }
            ("item/completed", Some("commandExecution")) => {
                let command = self.tools.remove(&id).unwrap_or_else(|| {
                    self.redactor
                        .all(item["command"].as_str().unwrap_or_default())
                        .text
                });
                let output = item["aggregatedOutput"].as_str().unwrap_or_default();
                let (result, blob) = stream::tool_output(output, &self.redactor, &self.policy);
                let exit = item["exitCode"].as_i64();
                let mut payload = json!({
                    "tool_call_id": id,
                    "is_error": exit.is_some_and(|c| c != 0) || item["status"] == "failed",
                    "content_blocks": [{ "type": "text", "text": result["text"] }],
                });
                if let Some(code) = exit {
                    payload["exit_code"] = json!(code);
                }
                if let Some(blob) = blob {
                    let sha256 = format!("{:x}", sha2::Sha256::digest(blob.as_bytes()));
                    payload["blob_sha256"] = json!(sha256);
                    self.send(Out::Blob { sha256, text: blob }).await;
                }
                for key in ["byte_length", "capture"] {
                    if !result[key].is_null() {
                        payload[key] = result[key].clone();
                    }
                }
                let call = json!({ "kind": "tool.call", "payload_json": {
                    "tool_call_id": id, "tool_name": "shell",
                    "producer": { "provider": null, "api": null, "model": null },
                    "input": { "command": command }, "input_is_raw_string": false,
                } });
                outcome.observed_tools.push(command);
                let facts = vec![
                    self.fact(Some(format!("{id}#call")), call),
                    self.fact(
                        Some(format!("{id}#result")),
                        json!({ "kind": "tool.result", "payload_json": payload }),
                    ),
                ];
                self.send(Out::Facts(facts)).await;
            }
            ("item/completed", Some("fileChange")) => outcome.changed_files.extend(
                item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["path"].as_str().map(str::to_owned)),
            ),
            ("turn/completed", _) => {
                let turn = &params["turn"];
                return Some(match turn["status"].as_str() {
                    Some("completed") => TurnEnd::Completed,
                    Some("interrupted") => TurnEnd::Interrupted,
                    _ => TurnEnd::Failed {
                        reason: turn["error"]["message"]
                            .as_str()
                            .unwrap_or("the turn failed")
                            .to_owned(),
                    },
                });
            }
            _ => {}
        }
        None
    }

    /// Freeze every open message as partial, in one batch, so the turn's end is atomic in the
    /// history. Unfinished commands are recorded as running on when Codex stays, and are
    /// returned; otherwise they are recorded as lost.
    async fn close(&mut self, stays: bool) -> HashMap<String, String> {
        let now = Instant::now();
        let mut facts = Vec::new();
        for (id, block) in std::mem::take(&mut self.blocks) {
            let frozen = block.interrupt(&self.redactor, now);
            facts.push(self.fact(Some(format!("{id}#partial")), frozen));
        }
        let mut tools = std::mem::take(&mut self.tools);
        if stays {
            facts.extend(tools.keys().map(|id| {
                let running = json!({ "phase": "progress",
                    "reason": "still running when the turn ended" });
                tool_fact(id, running)
            }));
        } else {
            facts.extend(lost(std::mem::take(&mut tools)));
        }
        for fact in &mut facts {
            fact["turn_id"] = json!(self.turn_id);
        }
        if !facts.is_empty() {
            self.send(Out::Facts(facts)).await;
        }
        tools
    }
}

struct Approvals {
    policy: Policy,
    cwd: PathBuf,
    blocked: Mutex<Vec<String>>,
    changed: Notify,
}

impl Approvals {
    fn decide(
        &self,
        context: &ServerRequestContext,
        request: &ServerRequest,
    ) -> (Decision, String) {
        let subagent = context.subagent_thread_id.is_some();
        let (path, what) = match request {
            ServerRequest::CmdExecApproval(r) => (
                r.cwd
                    .as_ref()
                    .map_or_else(|| self.cwd.clone(), |c| PathBuf::from(&c.0)),
                format!("run `{}`", r.command.as_deref().unwrap_or("a command")),
            ),
            ServerRequest::FileChangeApproval(r) => (
                r.grant_root
                    .as_ref()
                    .map_or_else(|| self.cwd.clone(), PathBuf::from),
                "write files".to_owned(),
            ),
            // No grant covers user input, extra permissions, or tool calls.
            other => return (self.unanswerable(), other.method().to_owned()),
        };
        let what = format!("{what} in {}", path.display());
        (self.policy.decide(&path, Access::Write, subagent), what)
    }

    fn unanswerable(&self) -> Decision {
        if self.policy.interactive {
            Decision::Ask
        } else {
            Decision::FailClosed
        }
    }
}

impl ServerRequestHandler for Approvals {
    fn handle(
        &self,
        context: ServerRequestContext,
        request: InboundServerRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value, JsonRpcErrorData>> + Send + '_>> {
        let (decision, what) = match &request {
            InboundServerRequest::Typed(typed) => self.decide(&context, typed),
            InboundServerRequest::MalformedKnown { method, .. }
            | InboundServerRequest::Unknown { method, .. } => (self.unanswerable(), method.clone()),
            _ => (self.unanswerable(), "an unrecognized request".to_owned()),
        };
        let approval = matches!(
            &request,
            InboundServerRequest::Typed(t) if matches!(**t, ServerRequest::CmdExecApproval(_) | ServerRequest::FileChangeApproval(_))
        );
        // shortcut: `Ask` is refused like `FailClosed` until approval cards reach a person.
        if decision != Decision::Allow && decision != Decision::Deny {
            self.blocked.lock().unwrap().push(what);
            self.changed.notify_one();
        }
        Box::pin(async move {
            match (decision, approval) {
                (Decision::Allow, true) => Ok(json!({ "decision": "accept" })),
                (_, true) => Ok(json!({ "decision": "decline" })),
                _ => Err(JsonRpcErrorData {
                    code: -32601,
                    message: "not authorized".into(),
                    data: None,
                }),
            }
        })
    }
}
