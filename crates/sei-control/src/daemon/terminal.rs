//! The requests about a workspace's terminals. What one shows is not a record of anything, so
//! none of it is stored.
use super::*;
use crate::terminal::{Wanted, ending};
use data_encoding::BASE64;
use sei_link::terminal::{Said, fit, parse};
use sei_types::{
    id::{WorkspaceId, WorkspaceSurfaceId},
    schema::WorkspaceSurface,
};
use sei_worker::sandbox::Sandbox;
use sha2::{Digest, Sha256};

fn surface_id(params: &Value) -> Result<WorkspaceSurfaceId, SeiError> {
    (params["surface_id"].as_str())
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "a full terminal ID is required"))
}

fn open_one(shared: &Shared, params: &Value) -> Result<WorkspaceSurface, SeiError> {
    (shared.workspaces.terminals.get(surface_id(params)?)).ok_or_else(|| {
        error(
            ErrorCode::Conflict,
            "no such terminal is open; see `sei terminal list`",
        )
    })
}

/// The project a request about a workspace or one of its terminals belongs to.
pub(super) async fn project(shared: &Shared, params: &Value) -> Result<ProjectId, SeiError> {
    let workspace = match params["surface_id"].is_null() {
        true => workspace_id(params)?,
        false => open_one(shared, params)?.workspace_id,
    };
    Ok(shared.store.workspace(workspace).await?.project_id)
}

fn size(params: &Value) -> Option<(u16, u16)> {
    let read = |name: &str| u16::try_from(params[name].as_u64()?).ok();
    Some(fit(read("cols")?, read("rows")?))
}

/// The harness's own screen for a Session, in the Session's workspace. It works on a copy of the
/// vendor's thread: Sei learns nothing of what is said there.
async fn screen(view: &View, params: &Value) -> Result<(WorkspaceId, Wanted), SeiError> {
    if !matches!(view.caller, Caller::Local(_)) {
        return Err(error(
            ErrorCode::ScopeForbidden,
            "a harness's own screen gets its credentials, so it opens only on the Space's machine",
        ));
    }
    let conflict = |message: &str| error(ErrorCode::Conflict, message);
    let session = resolve(&view.store, params["session"].as_str().unwrap_or_default()).await?;
    let gone = || conflict("the Session's workspace is gone");
    let workspace = view
        .store
        .workspace(session.workspace_id.ok_or_else(gone)?)
        .await?;
    let (harness, thread) = (view.store.thread(session.session_id).await?).ok_or_else(|| {
        conflict(
            "the Session is running, or its harness has no thread to go on from. `sei attach` \
             shows what runs",
        )
    })?;
    let root = Path::new(&workspace.root_path);
    if (Sandbox::of(root).map_err(internal)?).is_some() {
        // Its way to the model is open only during a turn.
        return Err(conflict(
            "a Session in a sandbox has no screen of its own; use `sei attach`",
        ));
    }
    let (args, mut env) = sei_worker::harness::screen(&harness, &thread, root)
        .ok_or_else(|| conflict(&format!("{harness} has no screen that Sei can open safely")))?;
    let (names, _) = approved_env(view, workspace.project_id, params).await?;
    env.extend(view.values(&names).map_err(|why| conflict(&why))?);
    // There it works as in a turn outside of a sandbox, so it has to be as good for that.
    let brought = harnesses::Brought::new(&names, Some(root.to_owned()));
    let of = Some(workspace.project_id);
    let ready = harnesses::ready(view, of, &harness, harnesses::Hold::Own, &brought).await;
    let ready = ready.map_err(|why| error(ErrorCode::ProviderPreflightFailed, &why))?;
    let program = ready.program.into_os_string().into_string();
    let program = program.map_err(|_| conflict("the harness's path is not UTF-8"))?;
    let wanted = Wanted {
        name: harness.clone(),
        cols: 80,
        rows: 24,
        stop_on_settle: true,
        program: [vec![program], args].concat(),
        env,
        meta: Some(json!({ "session_id": session.session_id, "harness": harness })),
    };
    Ok((workspace.workspace_id, wanted))
}

fn shell(params: &Value) -> Result<(WorkspaceId, Wanted), SeiError> {
    let name = params["name"].as_str().unwrap_or("shell").trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(error(
            ErrorCode::InvalidParams,
            "a name has 1 to 100 printable characters",
        ));
    }
    let wanted = Wanted {
        name: name.to_owned(),
        cols: 80,
        rows: 24,
        stop_on_settle: params["keep"] != true,
        program: Vec::new(),
        env: Vec::new(),
        meta: None,
    };
    Ok((workspace_id(params)?, wanted))
}

pub(super) async fn open(view: &View, params: &Value) -> Result<Value, SeiError> {
    let (workspace, mut wanted) = match params["session"].is_null() {
        true => shell(params)?,
        false => screen(view, params).await?,
    };
    if let Some((cols, rows)) = size(params) {
        (wanted.cols, wanted.rows) = (cols, rows);
    }
    let workspace = view.store.workspace(workspace).await?;
    let terminals = &view.workspaces.terminals;
    let surface = terminals.open(&view.store, &workspace, wanted).await?;
    Ok(json!({ "surface": surface }))
}

pub(super) async fn list(view: &View) -> Result<Value, SeiError> {
    let mut surfaces = Vec::new();
    for surface in view.workspaces.terminals.list() {
        if let Caller::Device(device) = view.caller {
            let project = view.shared.store.workspace(surface.workspace_id).await?;
            let target = GrantTarget::Project(project.project_id);
            match may(view, device, Permission::TerminalRead, target, false).await {
                Ok(()) => {}
                Err(e) if e.code == ErrorCode::ScopeForbidden => continue,
                Err(e) => return Err(e),
            }
        }
        surfaces.push(surface);
    }
    Ok(json!({ "surfaces": surfaces }))
}

/// Whether a device may read this now.
pub(super) async fn sees(
    shared: &Shared,
    device: DeviceId,
    target: GrantTarget,
) -> Result<bool, SeiError> {
    match may(shared, device, Permission::WorkspaceRead, target, false).await {
        Ok(()) => Ok(true),
        Err(e) if e.code == ErrorCode::ScopeForbidden => Ok(false),
        Err(e) => Err(e),
    }
}

async fn may(
    shared: &Shared,
    device: DeviceId,
    permission: Permission,
    target: GrantTarget,
    runs: bool,
) -> Result<(), SeiError> {
    use sei_store::DeviceStore;
    let store = shared.store.acting(device, permission, target, runs);
    store.readable(device, Vec::new()).await.map(drop)
}

pub(super) async fn resize(view: &View, params: &Value) -> Result<Value, SeiError> {
    let surface = open_one(view, params)?;
    let (cols, rows) = size(params)
        .ok_or_else(|| error(ErrorCode::InvalidParams, "columns and rows are required"))?;
    view.workspaces
        .terminals
        .resize(surface.id, cols, rows)
        .await;
    Ok(json!({}))
}

pub(super) async fn close(view: &View, params: &Value) -> Result<Value, SeiError> {
    let id = open_one(view, params)?.id;
    view.workspaces.terminals.stop(|s| s.id == id).await;
    if view.workspaces.terminals.get(id).is_some() {
        return Err(error(
            ErrorCode::Conflict,
            "the terminal did not end in time",
        ));
    }
    Ok(json!({}))
}

/// A terminal that somebody wants to see, its project, and a connection to its host.
async fn shown(
    view: &View,
    params: &Value,
) -> Result<(WorkspaceSurface, ProjectId, UnixStream), SeiError> {
    let surface = open_one(view, params)?;
    let project = project(view, params).await?;
    let host = view.workspaces.terminals.view(surface.id).await;
    let host = host.map_err(|_| error(ErrorCode::Conflict, "the terminal just ended"))?;
    Ok((surface, project, host))
}

async fn may_type(view: &View, project: ProjectId) -> Result<(), SeiError> {
    let Caller::Device(device) = view.caller else {
        return Ok(());
    };
    let target = GrantTarget::Project(project);
    let may = may(view, device, Permission::TerminalWrite, target, true).await;
    may.map_err(|e| match e.code {
        ErrorCode::ScopeForbidden => error(
            e.code,
            "this device may only watch: to type takes terminal.write and workspace.write \
             for the whole Space, because terminals are not confined to their project",
        ),
        _ => e,
    })
}

/// Carry a terminal over this connection, which is used for nothing else afterwards. Every key
/// is checked: a caller that may only watch, or no longer type, ends it by trying.
pub(super) async fn attach(stream: &mut UnixStream, view: &View, id: String, params: &Value) {
    let (surface, project, host) = match shown(view, params).await {
        Ok(shown) => shown,
        Err(e) => {
            let _ = reply(stream, id, Err(e)).await;
            return;
        }
    };
    let types = may_type(view, project).await.is_ok();
    let (mut from_host, mut to_host) = host.into_split();
    let (mut read, mut write) = stream.split();
    let attached = Envelope::Event {
        sub_id: id.clone(),
        topic: "surface.attached".into(),
        position: sei_types::envelope::Position::Live { ephemeral: Flag },
        data: json!({ "surface": surface, "input": types }),
    };
    if frame::write(&mut write, &attached).await.is_err() {
        return;
    }
    if types && let Some((cols, rows)) = size(params) {
        let _ = frame::write_body(&mut to_host, &Said::Resize(cols, rows).frame(surface.id)).await;
    }
    // Only one side writes to the client, so that no frame ends up inside another.
    let (refuse, mut refused) = tokio::sync::oneshot::channel();
    let typed = async {
        while let Ok(Some(body)) = frame::read_body(&mut read).await {
            let wrong = match parse(surface.id, &body) {
                Some(Said::Data(_) | Said::Resize(..)) => may_type(view, project).await.err(),
                Some(Said::Leave) => None,
                _ => Some(error(
                    ErrorCode::ScopeForbidden,
                    "this connection is for one terminal only",
                )),
            };
            if let Some(wrong) = wrong {
                let _ = refuse.send(wrong);
                return std::future::pending().await;
            }
            if frame::write_body(&mut to_host, &body).await.is_err() {
                // The host says why.
                return std::future::pending().await;
            }
        }
    };
    let mut closing = view.closing.subscribe();
    let shown = async {
        loop {
            let body = tokio::select! {
                biased;
                wrong = &mut refused => {
                    return Err(wrong.unwrap_or_else(|_| shutting_down()));
                }
                () = async { let _ = closing.wait_for(|c| *c).await; } => {
                    return Err(shutting_down());
                }
                body = frame::read_body(&mut from_host) => body,
            };
            let Ok(Some(body)) = body else {
                return Ok(json!({ "exit_code": null }));
            };
            if let Some(how) = ending(&body) {
                return Ok(how);
            }
            view.still_allowed().await?;
            if frame::write_body(&mut write, &body).await.is_err() {
                return Err(shutting_down());
            }
        }
    };
    let over = tokio::select! {
        () = typed => return,
        over = shown => over,
    };
    let _ = reply(&mut write, id, over).await;
}

/// How many inputs may be ahead of one that is still on its way, and how many of the last ones are
/// known again.
const AHEAD: u64 = 64;
const INPUT: usize = 64 * 1024;
/// How long an input waits for the one before it, or for the terminal to take it. A refusal after
/// that still comes as one, not within an answer.
const LATE: Duration = Duration::from_secs(3);

/// Whoever follows a terminal and types into it with requests of their own. It ends with what
/// they follow, so nothing that comes later is typed blindly into a terminal that went on.
pub(super) struct Typing {
    surface: WorkspaceSurfaceId,
    caller: Caller,
    /// The number of the input that comes next.
    next: tokio::sync::watch::Sender<u64>,
    line: tokio::sync::Mutex<Line>,
}

struct Line {
    to: Option<tokio::net::unix::OwnedWriteHalf>,
    lately: std::collections::VecDeque<[u8; 32]>,
}

/// Takes it off the list however its follower ends.
struct Listed<'a>(&'a Shared, String);

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        self.0.typing.lock().unwrap().remove(&self.1);
    }
}

/// Tell what a terminal shows, piece by piece, until it or the client ends. What is typed comes
/// with `surface.input`.
pub(super) async fn follow(
    stream: &mut UnixStream,
    view: &View,
    id: String,
    params: &Value,
) -> bool {
    let (surface, project, host) = match shown(view, params).await {
        Ok(shown) => shown,
        Err(e) => return reply(stream, id, Err(e)).await.is_ok(),
    };
    let types = may_type(view, project).await.is_ok();
    let (mut from_host, mut to_host) = host.into_split();
    if types && let Some((cols, rows)) = size(params) {
        let _ = frame::write_body(&mut to_host, &Said::Resize(cols, rows).frame(surface.id)).await;
    }
    let generation = uuid::Uuid::new_v4().to_string();
    let typing = Arc::new(Typing {
        surface: surface.id,
        caller: view.caller,
        next: tokio::sync::watch::Sender::new(1),
        line: tokio::sync::Mutex::new(Line {
            to: Some(to_host),
            lately: Default::default(),
        }),
    });
    let listed = types.then(|| {
        let mut all = view.typing.lock().unwrap();
        all.insert(generation.clone(), typing.clone());
        Listed(view, generation.clone())
    });
    let (read, mut write) = stream.split();
    let mut closing = view.closing.subscribe();
    let attached = json!({ "surface": surface, "input": types.then_some(generation) });
    let told = async {
        if (notice(&mut write, &id, "surface.attached", attached).await).is_err() {
            return None;
        }
        let mut seq = 0_u64;
        loop {
            let body = tokio::select! {
                biased;
                () = closed(&read) => return None,
                () = async { let _ = closing.wait_for(|c| *c).await; } => {
                    return Some(Err(shutting_down()));
                }
                body = frame::read_body(&mut from_host) => body,
            };
            let Ok(Some(body)) = body else {
                // How it ended is the last thing that it would have said.
                return Some(Err(error(
                    ErrorCode::Conflict,
                    "the view of this terminal was lost; follow it again if it is still open",
                )));
            };
            if let Some(how) = ending(&body) {
                return Some(Ok(how));
            }
            if let Err(e) = view.still_allowed().await {
                return Some(Err(e));
            }
            let mut data = match parse(surface.id, &body) {
                Some(Said::Data(bytes)) => json!({ "data": BASE64.encode(bytes) }),
                Some(Said::Redraw(bytes)) => {
                    json!({ "data": BASE64.encode(bytes), "redraw": true })
                }
                Some(Said::Resize(cols, rows)) => json!({ "cols": cols, "rows": rows }),
                _ => continue,
            };
            seq += 1;
            data["seq"] = json!(seq);
            data["surface_id"] = json!(surface.id);
            if (notice(&mut write, &id, "surface.output", data).await).is_err() {
                return None;
            }
        }
    };
    let over = told.await;
    drop(listed);
    // Also for an input that waits for one before it.
    typing.line.lock().await.to = None;
    match over {
        Some(over) => reply(&mut write, id, over).await.is_ok(),
        None => false,
    }
}

/// Type into a terminal that this caller follows. Each input has the next number, and is typed
/// once and in that order, however often and in whatever order it arrives.
pub(super) async fn input(view: &View, params: &Value) -> Result<Value, SeiError> {
    let conflict = |message: &str| error(ErrorCode::Conflict, message);
    let surface = open_one(view, params)?;
    let seq = params["seq"].as_u64().filter(|seq| *seq > 0);
    let bytes = (params["data"].as_str()).and_then(|data| BASE64.decode(data.as_bytes()).ok());
    let (Some(generation), Some(seq), Some(bytes)) = (params["generation"].as_str(), seq, bytes)
    else {
        return Err(error(
            ErrorCode::InvalidParams,
            "an input has the generation that `surface.follow` gave, a seq from 1 and data in \
             Base64",
        ));
    };
    if bytes.is_empty() || bytes.len() > INPUT {
        return Err(error(
            ErrorCode::InvalidParams,
            "one input has 1 to 65536 bytes",
        ));
    }
    let project = (view.shared.store.workspace(surface.workspace_id).await?).project_id;
    may_type(view, project).await?;
    let gone = || {
        conflict(
            "the view that this was typed in has ended, so nothing is typed now; follow the \
             terminal again and see what it shows",
        )
    };
    let typing = view.typing.lock().unwrap().get(generation).cloned();
    let typing = typing
        .filter(|typing| typing.surface == surface.id && typing.caller == view.caller)
        .ok_or_else(gone)?;
    let mut next = typing.next.subscribe();
    let expected = *next.borrow();
    if seq >= expected.saturating_add(AHEAD) {
        return Err(conflict(&format!(
            "input {expected} comes next, and this is too far ahead"
        )));
    }
    let before = tokio::time::timeout(LATE, async {
        let _ = next.wait_for(|next| *next >= seq).await;
    });
    if before.await.is_err() {
        let missing = *typing.next.borrow();
        return Err(conflict(&format!(
            "input {missing} did not arrive, so {seq} was not typed; send both again"
        )));
    }
    let mut line = typing.line.lock().await;
    let at = *typing.next.borrow();
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    if seq < at {
        let back = usize::try_from(at - seq).unwrap_or(usize::MAX);
        let known = (line.lately.len().checked_sub(back)).map(|i| line.lately[i]);
        return match known {
            Some(known) if known == digest => Ok(json!({ "acknowledged": at - 1 })),
            Some(_) => Err(conflict(&format!(
                "something else was typed as input {seq}"
            ))),
            None => Err(conflict(&format!(
                "input {seq} is too old to say what was typed with it"
            ))),
        };
    }
    // It may have waited, and the device may have been revoked meanwhile.
    may_type(view, project).await?;
    let to = line.to.as_mut().ok_or_else(gone)?;
    let frame = Said::Data(&bytes).frame(surface.id);
    let written = tokio::time::timeout(LATE, frame::write_body(to, &frame)).await;
    if !matches!(written, Ok(Ok(()))) {
        // Half of it may be there, so nothing can follow it.
        line.to = None;
        return Err(conflict(
            "the terminal took no more input, and nobody knows how much of this was typed",
        ));
    }
    if line.lately.len() as u64 == AHEAD {
        line.lately.pop_front();
    }
    line.lately.push_back(digest);
    typing.next.send_replace(seq + 1);
    Ok(json!({ "acknowledged": seq }))
}
