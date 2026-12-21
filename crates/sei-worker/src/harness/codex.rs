//! Codex through `codex app-server`. The Worker starts the one process, hands its stdio to the
//! client with `from_child_parts`, answers its approval requests from the policy, and stops the
//! whole process group when the turn ends; the client never starts or retries a process.
use super::{Out, TurnEnd, TurnOutcome};
use crate::{
    policy::{Access, Decision, Policy},
    process,
    stream::{self, Block, Redactor},
};
use sei_codex_app_server_client::{
    ChildParts, ConnectionBuilder, ServerRequestConfig, ServerRequestContext, ServerRequestHandler,
    protocol::{
        InboundNotification, InboundServerRequest, Notification, ServerRequest,
        codex_codes::{ClientInfo, JsonRpcErrorData},
    },
};
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    collections::HashMap,
    ffi::OsString,
    future::Future,
    io,
    path::{Path, PathBuf},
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

/// Run one turn. `cancel` resolving interrupts it; either way the process group is gone when
/// this returns.
pub async fn run_turn(spec: TurnSpec, cancel: impl Future<Output = ()>) -> io::Result<TurnOutcome> {
    let child = process::command(
        &spec.program,
        &["app-server", "--listen", "stdio://"],
        &spec.cwd,
        &spec.env,
    )
    .spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("codex exited at start"))?;
    // The daemon stops this group if the Worker dies before it can.
    let _ = spec.out.send(Out::Process(pid)).await;
    let approvals = Arc::new(Approvals {
        policy: spec.policy,
        cwd: spec.cwd.clone(),
        blocked: Mutex::default(),
        changed: Notify::new(),
    });
    let mut capture = Capture {
        policy: spec.capture,
        redactor: spec.redactor,
        out: spec.out,
        started: Instant::now(),
        blocks: HashMap::new(),
        tools: HashMap::new(),
        turn_id: None,
    };
    let result = drive(
        child,
        &spec.cwd,
        &spec.prompt,
        spec.resume_thread_id.as_deref(),
        approvals.clone(),
        &mut capture,
        cancel,
    )
    .await;
    // Whatever was still open when the turn stopped is frozen as partial, in one batch.
    capture.close().await;
    // Closing stdin asks Codex to leave; give it a second, then stop the whole group.
    // shortcut: the group is signalled after the leader is reaped, so a reused group ID could
    // be hit in that window; check start time and the run marker when processes are registered.
    tokio::time::sleep(Duration::from_millis(100)).await;
    if process::group_alive(pid) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        process::stop_group(pid, Duration::from_secs(3)).await;
    }
    result
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> io::Result<T> {
    serde_json::from_value(v).map_err(io::Error::other)
}

async fn drive(
    child: tokio::process::Child,
    cwd: &Path,
    prompt: &str,
    resume: Option<&str>,
    approvals: Arc<Approvals>,
    capture: &mut Capture,
    cancel: impl Future<Output = ()>,
) -> io::Result<TurnOutcome> {
    let parts =
        ChildParts::from_child(child).ok_or_else(|| io::Error::other("codex stdio not piped"))?;
    let info = ClientInfo {
        name: "sei".into(),
        title: None,
        version: env!("CARGO_PKG_VERSION").into(),
    };
    let connection = ConnectionBuilder::new(info, ServerRequestConfig::Handler(approvals.clone()))
        .from_child_parts(parts)
        .await
        .map_err(io::Error::other)?;
    let settings =
        json!({ "cwd": cwd, "approvalPolicy": "on-request", "sandbox": "workspace-write" });
    let mut thread = match resume {
        None => {
            connection
                .thread_start(params(settings)?)
                .await
                .map_err(io::Error::other)?
                .handle
        }
        Some(id) => {
            let mut settings = settings;
            settings["threadId"] = json!(id);
            connection
                .thread_resume(params(settings)?)
                .await
                .map_err(|e| {
                    io::Error::other(format!(
                        "the vendor thread could not be resumed, so the prompt was not sent: {e}"
                    ))
                })?
                .handle
        }
    };
    let mut outcome = TurnOutcome {
        end: TurnEnd::Interrupted,
        thread_id: Some(thread.thread_id().to_owned()),
        turn_id: None,
        message: String::new(),
        changed_files: Vec::new(),
        workspace_changes: None,
        workspace_check_error: None,
        observed_tools: Vec::new(),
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
                if event.subagent_thread_id.is_some() {
                    continue;
                }
                if let Some(end) = capture.observe(&mut outcome, event.event).await {
                    outcome.end = end;
                    break;
                }
            }
            _ = window.tick() => capture.flush().await,
            () = approvals.changed.notified() => {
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
        let (method, params) = match event {
            InboundNotification::Typed(typed) => match *typed {
                Notification::ItemStarted(n) => {
                    ("item/started".to_owned(), serde_json::to_value(n).ok())
                }
                Notification::ItemCompleted(n) => {
                    ("item/completed".to_owned(), serde_json::to_value(n).ok())
                }
                Notification::AgentMessageDelta(n) => (
                    "item/agentMessage/delta".to_owned(),
                    serde_json::to_value(n).ok(),
                ),
                Notification::TurnCompleted(n) => {
                    ("turn/completed".to_owned(), serde_json::to_value(n).ok())
                }
                _ => return None,
            },
            InboundNotification::MalformedKnown {
                method, raw_params, ..
            }
            | InboundNotification::Unknown { method, raw_params } => (method, raw_params),
            _ => return None,
        };
        let params = params.unwrap_or_default();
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

    /// Freeze every open message as partial and record every unfinished command as lost, in
    /// one batch, so the turn's end is atomic in the history.
    async fn close(&mut self) {
        let now = Instant::now();
        let mut facts = Vec::new();
        for (id, block) in std::mem::take(&mut self.blocks) {
            let frozen = block.interrupt(&self.redactor, now);
            facts.push(self.fact(Some(format!("{id}#partial")), frozen));
        }
        for id in std::mem::take(&mut self.tools).into_keys() {
            let lost = json!({ "kind": "execution.observed", "payload_json": {
                "scope": "tool", "tool_call_id": id, "phase": "observation_lost", "outcome": "unknown",
                "reason": "the turn ended before the command reported a result",
                "capture": { "source": "harness", "completeness": "unknown" },
            } });
            facts.push(self.fact(Some(format!("{id}#lost")), lost));
        }
        if !facts.is_empty() {
            self.send(Out::Facts(facts)).await;
        }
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
