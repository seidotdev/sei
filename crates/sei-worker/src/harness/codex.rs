//! Codex through `codex app-server`. The Worker starts the one process, hands its stdio to the
//! client with `from_child_parts`, answers its approval requests from the policy, and stops the
//! whole process group when the turn ends; the client never starts or retries a process.
use super::{TurnEnd, TurnOutcome};
use crate::{
    policy::{Access, Decision, Policy},
    process,
};
use sei_codex_app_server_client::{
    ChildParts, ConnectionBuilder, ServerRequestConfig, ServerRequestContext, ServerRequestHandler,
    protocol::{
        InboundNotification, InboundServerRequest, Notification, ServerRequest,
        codex_codes::{ClientInfo, JsonRpcErrorData},
    },
};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

pub struct TurnSpec {
    /// The `codex` binary.
    pub program: PathBuf,
    /// The workspace the turn works in; Codex may write only inside it.
    pub cwd: PathBuf,
    pub prompt: String,
    /// The complete child environment, from [`process::clean_env`].
    pub env: Vec<(OsString, OsString)>,
    pub policy: Policy,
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
    let approvals = Arc::new(Approvals {
        policy: spec.policy,
        cwd: spec.cwd.clone(),
        blocked: Mutex::default(),
        changed: Notify::new(),
    });
    let result = drive(child, &spec.cwd, &spec.prompt, approvals.clone(), cancel).await;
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
    approvals: Arc<Approvals>,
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
    let mut thread = connection
        .thread_start(params(json!({
            "cwd": cwd, "approvalPolicy": "on-request", "sandbox": "workspace-write",
        }))?)
        .await
        .map_err(io::Error::other)?
        .handle;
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
    tokio::pin!(cancel);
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
                if let Some(end) = observe(&mut outcome, event.event) {
                    outcome.end = end;
                    break;
                }
            }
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

/// Fold one event into the outcome; `Some` when the turn ended. Payloads are read as JSON so a
/// schema drift still settles the turn.
fn observe(outcome: &mut TurnOutcome, event: InboundNotification) -> Option<TurnEnd> {
    let (method, params) = match event {
        InboundNotification::Typed(typed) => match *typed {
            Notification::ItemCompleted(n) => {
                ("item/completed".to_owned(), serde_json::to_value(n).ok())
            }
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
    match method.as_str() {
        "item/completed" => {
            let item = &params["item"];
            match item["type"].as_str() {
                Some("agentMessage") => {
                    outcome.message = item["text"].as_str().unwrap_or_default().to_owned()
                }
                Some("fileChange") => outcome.changed_files.extend(
                    item["changes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["path"].as_str().map(str::to_owned)),
                ),
                Some("commandExecution") => {
                    outcome
                        .observed_tools
                        .push(item["command"].as_str().unwrap_or_default().to_owned());
                }
                _ => {}
            }
            None
        }
        "turn/completed" => {
            let turn = &params["turn"];
            Some(match turn["status"].as_str() {
                Some("completed") => TurnEnd::Completed,
                Some("interrupted") => TurnEnd::Interrupted,
                _ => TurnEnd::Failed {
                    reason: turn["error"]["message"]
                        .as_str()
                        .unwrap_or("the turn failed")
                        .to_owned(),
                },
            })
        }
        _ => None,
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
