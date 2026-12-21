//! One daemon per Space directory: it holds the store's single-writer lock, publishes the
//! local endpoint and stays up while any keep-alive condition holds.
use sei_link::{frame, local::PROTOCOL_VERSION, uds};
use sei_store::{ProjectStore, SessionStore, WorkspaceStore, sqlite::StorePool};
use sei_types::{
    envelope::{Envelope, Flag, Reply},
    error::{ErrorCode, SeiError},
    id::{HostId, ProjectId, WorkspaceId},
    schema::CheckoutKind,
    store::{ProjectRegistration, SessionDelegation, StoreCaller},
};
use serde_json::{Value, json};
use std::{
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::UnixStream, sync::Notify};

/// How long a cold-started daemon waits for its launcher's first connection.
// The launcher connects within milliseconds of a measured cold start; this covers slow disks.
const FIRST_CLIENT: Duration = Duration::from_secs(10);
const HELLO: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum DaemonError {
    /// Another daemon already serves this Space.
    Incumbent,
    Store(sei_store::sqlite::StoreError),
    /// Space initialization failed after the store opened.
    Init(SeiError),
    Io(io::Error),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incumbent => f.write_str("another Sei daemon already serves this Space"),
            Self::Store(e) => write!(f, "{e}"),
            Self::Init(e) => write!(f, "{}", e.message),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl DaemonError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Store(e) => e.code().exit_code(),
            Self::Init(e) => e.code.exit_code(),
            // Temporary: the incumbent is often a daemon still shutting down.
            Self::Incumbent => sei_link::local::EXIT_INCUMBENT,
            Self::Io(_) => 1,
        }
    }
}

/// Keep-alive state. Admission and the final check share this lock, so a new request is
/// either admitted before shutdown begins or refused after it.
#[derive(Default)]
struct Life {
    clients: usize,
    resident: bool,
    stopping: bool,
    seen_client: bool,
}

struct Shared {
    life: Mutex<Life>,
    changed: Notify,
    generation: String,
    home: Value,
    path: std::path::PathBuf,
    store: StorePool,
    host: HostId,
    /// Serializes read-modify-write of the approval file.
    trust: tokio::sync::Mutex<()>,
    workspaces: crate::workspace::Workspaces,
    workers: crate::worker::Workers,
    /// Delegated turns, which outlive the request that started them until they are settled.
    turns: Mutex<tokio::task::JoinSet<()>>,
    ambient: std::collections::HashMap<String, String>,
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut Life)) {
        f(&mut self.life.lock().unwrap());
        self.changed.notify_one();
    }
}

/// Serve the Space at `home` until stopped. `explicit` marks a daemon the user started on purpose.
/// `ambient` is the launching environment less the base variables. It stays in memory: only
/// the names an Owner approved for a project reach that project's Worker.
pub async fn run(
    home: &Path,
    explicit: bool,
    ambient: std::collections::HashMap<String, String>,
) -> Result<(), DaemonError> {
    let store = StorePool::open(home).map_err(|e| match e {
        sei_store::sqlite::StoreError::WriterActive => DaemonError::Incumbent,
        e => DaemonError::Store(e),
    })?;
    // Every Space has its `@sei` from the start.
    let space = store.init_space().await.map_err(DaemonError::Init)?;
    // A turn the previous daemon left running is settled as lost before anyone can connect.
    store
        .reconcile_sessions()
        .await
        .map_err(DaemonError::Init)?;
    let home = home.canonicalize().map_err(DaemonError::Io)?;
    let listener = match uds::publish(&home) {
        Ok(listener) => listener,
        Err(uds::PublishError::Incumbent) => return Err(DaemonError::Incumbent),
        Err(uds::PublishError::Io(e)) => return Err(DaemonError::Io(e)),
    };
    listener.set_nonblocking(true).map_err(DaemonError::Io)?;
    let listener = tokio::net::UnixListener::from_std(listener).map_err(DaemonError::Io)?;
    let meta = std::fs::metadata(&home).map_err(DaemonError::Io)?;
    let shared = Arc::new(Shared {
        life: Mutex::new(Life {
            resident: explicit,
            ..Life::default()
        }),
        changed: Notify::new(),
        generation: ulid::Ulid::generate().to_string(),
        home: json!({ "dev": meta.dev(), "ino": meta.ino() }),
        path: home.clone(),
        store: store.clone(),
        host: space.host_id,
        trust: tokio::sync::Mutex::new(()),
        workspaces: crate::workspace::Workspaces::new(home.clone(), store.clone()),
        workers: crate::worker::Workers::default(),
        turns: Mutex::default(),
        ambient,
    });
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(DaemonError::Io)?;
    let grace = tokio::time::sleep(FIRST_CLIENT);
    tokio::pin!(grace);
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = uds::accept(&listener) => {
                if let Ok(Some(stream)) = accepted {
                    connections.spawn(serve(stream, shared.clone()));
                }
            }
            _ = shared.changed.notified() => {}
            _ = &mut grace => shared.update(|life| life.seen_client = true),
            _ = terminate.recv() => shared.update(|life| life.stopping = true),
            Some(_) = connections.join_next() => {}
        }
        let mut life = shared.life.lock().unwrap();
        if !life.stopping && life.seen_client && life.clients == 0 && !life.resident {
            life.stopping = true;
        }
        if life.stopping {
            break;
        }
    }
    // Refuse new connections, close the open ones, then flush the single writer.
    drop(listener);
    connections.shutdown().await;
    // Workers and repository services never outlive the daemon that started them. A Worker
    // treats SIGTERM as a cancel and stops its harness first.
    let workers: Vec<u32> = shared.workers.lock().unwrap().iter().copied().collect();
    for pid in workers {
        sei_worker::process::stop_group(pid, crate::worker::STOP_GRACE).await;
    }
    // Each stopped Worker has reported or died; let its turn settle before the store closes.
    let mut turns = std::mem::take(&mut *shared.turns.lock().unwrap());
    let _ = tokio::time::timeout(crate::worker::STOP_GRACE, async {
        while turns.join_next().await.is_some() {}
    })
    .await;
    shared.workspaces.running.stop_all().await;
    let _ = store.checkpoint();
    drop(store);
    // The public endpoint is left in place. A successor replaces it; it is never unlinked here.
    Ok(())
}

async fn serve(mut stream: UnixStream, shared: Arc<Shared>) {
    let Ok(Ok(Some(Envelope::Request {
        id, method, params, ..
    }))) = tokio::time::timeout(HELLO, frame::read(&mut stream)).await
    else {
        return;
    };
    if method != "session.hello" {
        let _ = reply(
            &mut stream,
            id,
            Err(error(ErrorCode::Unauthorized, "send session.hello first")),
        )
        .await;
        return;
    }
    let keep_alive = params["keep_alive"].as_bool().unwrap_or(false);
    let admitted = {
        let mut life = shared.life.lock().unwrap();
        if !life.stopping && keep_alive {
            life.clients += 1;
            life.seen_client = true;
        }
        !life.stopping
    };
    if !admitted {
        let _ = reply(
            &mut stream,
            id,
            Err(error(
                ErrorCode::DaemonShuttingDown,
                "the daemon is shutting down",
            )),
        )
        .await;
        return;
    }
    let _guard = keep_alive.then(|| Departure(shared.clone()));
    let ready = json!({
        "protocol_version": PROTOCOL_VERSION,
        "daemon_version": env!("CARGO_PKG_VERSION"),
        "launch_generation": shared.generation,
        "home": shared.home,
        "server_capabilities": [],
    });
    if reply(&mut stream, id, Ok(ready)).await.is_err() {
        return;
    }
    while let Ok(Some(Envelope::Request {
        id,
        method,
        params,
        idempotency_key,
        ..
    })) = frame::read(&mut stream).await
    {
        if method == "session.exec" {
            if !exec_turn(&mut stream, &shared, id, params, idempotency_key).await {
                return;
            }
            continue;
        }
        let result = handle(&shared, &method, &params, idempotency_key).await;
        let stop = method == "daemon.stop" && result.is_ok();
        if reply(&mut stream, id, result).await.is_err() {
            return;
        }
        if stop {
            shared.update(|life| life.stopping = true);
        }
    }
}

/// Run a delegated turn in its own task, streaming its live text and committed facts to the
/// client. When the client goes away the turn is cancelled, but it is still settled. Returns
/// `false` when the connection is gone.
async fn exec_turn(
    stream: &mut UnixStream,
    shared: &Arc<Shared>,
    id: String,
    params: Value,
    key: Option<String>,
) -> bool {
    let (live_tx, mut live) = tokio::sync::mpsc::unbounded_channel();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let (done_tx, mut done) = tokio::sync::oneshot::channel();
    shared.turns.lock().unwrap().spawn(settle_turn(
        shared.clone(),
        params,
        key,
        id.clone(),
        live_tx,
        cancelled,
        done_tx,
    ));
    let (read, mut write) = stream.split();
    let result = loop {
        tokio::select! {
            biased;
            Some(event) = live.recv() => {
                if frame::write(&mut write, &event).await.is_err() {
                    let _ = cancel.send(true);
                    return false;
                }
            }
            result = &mut done => {
                break result.unwrap_or_else(|_| Err(internal("the turn ended without a result")));
            }
            () = closed(&read) => {
                let _ = cancel.send(true);
                return false;
            }
        }
    };
    // Frames sent before the result keep their order.
    while let Ok(event) = live.try_recv() {
        if frame::write(&mut write, &event).await.is_err() {
            return false;
        }
    }
    reply(&mut write, id, result).await.is_ok()
}

async fn settle_turn(
    shared: Arc<Shared>,
    params: Value,
    key: Option<String>,
    sub_id: String,
    live: tokio::sync::mpsc::UnboundedSender<Envelope>,
    cancel: tokio::sync::watch::Receiver<bool>,
    done: tokio::sync::oneshot::Sender<Result<Value, SeiError>>,
) {
    let _ = done.send(exec(&shared, &params, key, sub_id, live, cancel).await);
}

/// Counts a keep-alive client out when its connection ends, however it ends.
struct Departure(Arc<Shared>);

impl Drop for Departure {
    fn drop(&mut self) {
        self.0.update(|life| life.clients -= 1);
    }
}

async fn handle(
    shared: &Shared,
    method: &str,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    // Explicit start and stop apply only to the launch the caller observed.
    let current = || params["generation"].as_str() == Some(shared.generation.as_str());
    match method {
        "session.ping" => Ok(json!({})),
        "daemon.status" => {
            let life = shared.life.lock().unwrap();
            Ok(
                json!({ "launch_generation": shared.generation, "resident": life.resident, "clients": life.clients }),
            )
        }
        "daemon.start" if current() => {
            shared.update(|life| life.resident = true);
            Ok(json!({ "launch_generation": shared.generation, "resident": true }))
        }
        // Shutdown begins once the reply is sent, in `serve`.
        "daemon.stop" if current() => Ok(json!({ "launch_generation": shared.generation })),
        "daemon.start" | "daemon.stop" => Err(error(
            ErrorCode::Conflict,
            "the daemon was restarted; check its status again",
        )),
        "project.register" => {
            let path = params["path"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "path is required"))?;
            let (path, host) = (std::path::PathBuf::from(path), shared.host);
            let identity =
                tokio::task::spawn_blocking(move || crate::project::identify(&path, host))
                    .await
                    .map_err(internal)?
                    .map_err(|e| error(ErrorCode::InvalidParams, &e.to_string()))?;
            let request = ProjectRegistration {
                // Without a key the call cannot be retried safely; it still registers once.
                idempotency_key: key.unwrap_or_else(|| ulid::Ulid::generate().to_string()),
                canonical_key: identity.canonical_key,
                kind: identity.kind,
                title: identity.title,
                root_path: identity.root_path,
            };
            let project = shared
                .store
                .register_project(&StoreCaller::Host, &request)
                .await?;
            Ok(serde_json::to_value(project).map_err(internal)?)
        }
        // Both are state changes, so a retry converges without a receipt.
        "project.remove" => {
            let id = project_id(params)?;
            shared.store.remove_project(&StoreCaller::Host, id).await?;
            Ok(json!({ "project_id": id, "removed": true }))
        }
        "project.restore" => {
            let project = shared
                .store
                .restore_project(&StoreCaller::Host, project_id(params)?)
                .await?;
            Ok(serde_json::to_value(project).map_err(internal)?)
        }
        "project.harness_env" => {
            let id = project_id(params)?;
            let names = match params.get("allow") {
                Some(allow) => {
                    let names = serde_json::from_value(allow.clone()).map_err(|_| {
                        error(ErrorCode::InvalidParams, "allow must be a list of names")
                    })?;
                    shared
                        .store
                        .set_harness_env(&StoreCaller::Host, id, names)
                        .await?
                }
                None => shared.store.harness_env(id).await?,
            };
            Ok(json!({ "project_id": id, "harness_env": names }))
        }
        "project.inspect" => {
            let project = shared.store.project(project_id(params)?).await?;
            let path = shared.path.clone();
            let root = std::path::PathBuf::from(&project.root_path);
            let (review, approved) = tokio::task::spawn_blocking(move || {
                Ok::<_, io::Error>((
                    crate::trust::review(&root)?,
                    crate::trust::approved(&path, &project)?.is_some(),
                ))
            })
            .await
            .map_err(internal)?
            .map_err(refusal)?;
            Ok(json!({ "config": review, "config_approved": approved }))
        }
        "project.approve_config" => {
            let project = shared.store.project(project_id(params)?).await?;
            let reviewed = params["config_sha256"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "config_sha256 is required"))?
                .to_owned();
            let _serial = shared.trust.lock().await;
            let path = shared.path.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::trust::approve(&path, &project, &reviewed)
            })
            .await
            .map_err(internal)?;
            match outcome {
                Ok(review) => Ok(json!({ "config": review, "config_approved": true })),
                Err(crate::trust::TrustError::Changed(review)) => Err(SeiError {
                    details: Some(json!({ "config": review })),
                    ..error(
                        ErrorCode::Conflict,
                        "the configuration changed; review it again",
                    )
                }),
                Err(crate::trust::TrustError::SelfGranting) => Err(error(
                    ErrorCode::ScopeForbidden,
                    "the Space directory is inside this project; a repository cannot approve itself",
                )),
                Err(crate::trust::TrustError::Io(e)) => Err(refusal(e)),
            }
        }
        "workspace.create" => {
            let kind = match params["checkout"].as_str().unwrap_or("local") {
                "local" => CheckoutKind::LocalCheckout,
                "worktree" => CheckoutKind::Worktree,
                "dir" => CheckoutKind::Directory,
                "task_folder" => CheckoutKind::TaskFolder,
                _ => {
                    return Err(error(
                        ErrorCode::InvalidParams,
                        "checkout must be local, worktree, dir or task_folder",
                    ));
                }
            };
            let repos = params["repos"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| r.as_str().and_then(|r| r.parse().ok()))
                .collect::<Option<Vec<ProjectId>>>()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "repos must be project IDs"))?;
            let opened = shared
                .workspaces
                .create(
                    &StoreCaller::Host,
                    project_id(params)?,
                    params["title"].as_str().map(str::to_owned),
                    kind,
                    params["base"].as_str().map(str::to_owned),
                    repos,
                    key.unwrap_or_else(|| ulid::Ulid::generate().to_string()),
                )
                .await?;
            serde_json::to_value(opened).map_err(internal)
        }
        "workspace.inspect_hooks" => shared.workspaces.hooks_review(workspace_id(params)?).await,
        "workspace.approve_hooks" => {
            let reviewed = params["config_sha256"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "config_sha256 is required"))?;
            shared
                .workspaces
                .approve_hooks(workspace_id(params)?, reviewed.to_owned())
                .await
        }
        "workspace.settle" => shared.workspaces.settle(workspace_id(params)?).await,
        "workspace.archive" => {
            let archived = shared
                .workspaces
                .archive(
                    &StoreCaller::Host,
                    workspace_id(params)?,
                    // Every local connection passed the same-user check at accept.
                    Some(LOCAL_OWNER),
                    params["reason"].as_str().unwrap_or_default(),
                    params["force"].as_bool().unwrap_or(false),
                )
                .await?;
            serde_json::to_value(archived).map_err(internal)
        }
        _ => Err(error(ErrorCode::InvalidParams, "unknown method")),
    }
}

/// The actor recorded for cleanup requested over the local, same-user socket.
const LOCAL_OWNER: &str = "owner@local";

fn workspace_id(params: &Value) -> Result<WorkspaceId, SeiError> {
    params["workspace_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "workspace_id is required"))
}

/// Delegate one Codex turn to a new Session of the project's coordinator.
async fn exec(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
    sub_id: String,
    live: tokio::sync::mpsc::UnboundedSender<Envelope>,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| {
        error(
            ErrorCode::InvalidParams,
            "session.exec needs an idempotency key",
        )
    })?;
    let prompt = params["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "prompt is required"))?;
    let title: String = prompt.chars().take(60).collect();
    let existing = match params["workspace_id"].as_str() {
        Some(_) => Some(shared.store.workspace(workspace_id(params)?).await?),
        None => None,
    };
    let project = match &existing {
        Some(workspace) => workspace.project_id,
        None => project_id(params)?,
    };
    // Only names this project's Owner approved, checked before anything is created.
    let requested: Vec<String> = params["pass_env"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| {
            n.as_str()
                .map(str::to_owned)
                .ok_or_else(|| error(ErrorCode::InvalidParams, "pass_env must be names"))
        })
        .collect::<Result<_, _>>()?;
    let approved = shared.store.harness_env(project).await?;
    let refused: Vec<&str> = requested
        .iter()
        .filter(|n| !approved.contains(n))
        .map(String::as_str)
        .collect();
    if !refused.is_empty() {
        return Err(error(
            ErrorCode::ScopeForbidden,
            &format!(
                "not approved for this project: {}; an Owner can allow them with `sei project env`",
                refused.join(", ")
            ),
        ));
    }
    let workspace = match existing {
        Some(workspace) => workspace,
        // The project's own checkout, the default local isolation.
        None => {
            shared
                .workspaces
                .create(
                    &StoreCaller::Host,
                    project,
                    Some(title.clone()),
                    CheckoutKind::LocalCheckout,
                    None,
                    Vec::new(),
                    format!("{key}/workspace"),
                )
                .await?
                .workspace
        }
    };
    let session = shared
        .store
        .delegate_session(
            &StoreCaller::Host,
            &SessionDelegation {
                idempotency_key: key,
                workspace_id: workspace.workspace_id,
                title,
                provider: "codex".into(),
            },
        )
        .await?;
    let mut result = json!({ "session": session, "workspace_id": workspace.workspace_id });
    if !session.fresh {
        // A retry never runs the turn again; the original outcome is reported where it ran.
        return Ok(result);
    }
    // Names travel over the link; the values only in the Worker's environment.
    let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = requested
        .iter()
        .filter_map(|n| shared.ambient.get(n).map(|v| (n.into(), v.into())))
        .collect();
    let head = shared.store.stream_head(session.session_id).await?;
    let activity = json!({
        "cwd": workspace.root_path, "prompt": prompt, "pass_env": requested,
        "program": shared.ambient.get("SEI_CODEX_BIN"),
        "run_marker": session.physical_session_id,
        "head": { "segment_id": head.head_segment_id, "path_version": head.path_version,
                  "expected_end_seq": head.stream_seq },
        "capture": sei_types::event::CapturePolicy::default(),
    });
    let mut host = crate::worker::TurnHost::new(&shared.store, &session, live, sub_id);
    let report = crate::worker::run(activity, env, &shared.workers, &mut host, cancel).await;
    // The host settles every turn exactly once, whether the Worker reported, failed or died.
    let settlement = crate::worker::settlement(report.as_ref().ok().and_then(Option::as_ref));
    let lost = settlement.outcome == sei_types::event::Outcome::Unknown;
    shared
        .store
        .finish_session(&session, settlement.clone())
        .await?;
    let report = report?;
    if lost {
        return Err(error(ErrorCode::Internal, &settlement.reason));
    }
    result["outcome"] = report.map_or(Value::Null, |r| r["outcome"].clone());
    Ok(result)
}

fn project_id(params: &Value) -> Result<ProjectId, SeiError> {
    params["project_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "project_id is required"))
}

/// A repository the review refuses to read is the caller's problem to fix, not a daemon fault.
fn refusal(e: io::Error) -> SeiError {
    match e.kind() {
        io::ErrorKind::PermissionDenied => error(ErrorCode::ScopeForbidden, &e.to_string()),
        _ => internal(e),
    }
}

fn internal(e: impl std::fmt::Display) -> SeiError {
    error(ErrorCode::Internal, &e.to_string())
}

fn error(code: ErrorCode, message: &str) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: code == ErrorCode::DaemonShuttingDown,
        details: None,
    }
}

/// Resolves when the peer closes the connection. Clients wait for each reply, so any data
/// arriving meanwhile is a protocol error and also ends the call.
async fn closed(stream: &tokio::net::unix::ReadHalf<'_>) {
    let mut probe = [0u8; 1];
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        match stream.try_read(&mut probe) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            _ => return,
        }
    }
}

async fn reply(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    id: String,
    result: Result<Value, SeiError>,
) -> io::Result<()> {
    let reply = match result {
        Ok(result) => Reply::Success { ok: Flag, result },
        Err(error) => Reply::Failure { ok: Flag, error },
    };
    frame::write(stream, &Envelope::Response { id, reply }).await
}
