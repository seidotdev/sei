//! The requests about a workspace's terminals. What one shows is not a record of anything, so
//! none of it is stored.
use super::*;
use crate::terminal::{Wanted, ending};
use sei_link::terminal::{Said, fit, parse};
use sei_types::{
    id::{WorkspaceId, WorkspaceSurfaceId},
    schema::WorkspaceSurface,
};
use sei_worker::sandbox::Sandbox;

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
    let told = program_name(&harness).and_then(|name| view.ambient.get(name));
    let program = view.providers.ready(&harness, told).await?;
    let program = program.into_os_string().into_string();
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
            if !sees(view, device, target).await? {
                continue;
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

/// Carry a terminal over this connection, which is used for nothing else afterwards. Every key
/// is checked: a caller that may only watch, or no longer type, ends it by trying.
pub(super) async fn attach(stream: &mut UnixStream, view: &View, id: String, params: &Value) {
    let prepared = async {
        let surface = open_one(view, params)?;
        let project = project(view, params).await?;
        let host = view.workspaces.terminals.view(surface.id).await;
        let host = host.map_err(|_| error(ErrorCode::Conflict, "the terminal just ended"))?;
        Ok((surface, project, host))
    };
    let (surface, project, host) = match prepared.await {
        Ok(prepared) => prepared,
        Err(e) => {
            let _ = reply(stream, id, Err(e)).await;
            return;
        }
    };
    let may_type = async || match view.caller {
        Caller::Local(_) => Ok(()),
        Caller::Device(device) => {
            let target = GrantTarget::Project(project);
            (may(view, device, Permission::TerminalWrite, target, true).await).map_err(|e| match e
                .code
            {
                ErrorCode::ScopeForbidden => error(
                    e.code,
                    "this device may only watch: to type takes terminal.write and workspace.write \
                         for the whole Space, because terminals are not confined to their project",
                ),
                _ => e,
            })
        }
    };
    let types = may_type().await.is_ok();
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
                Some(Said::Data(_) | Said::Resize(..)) => may_type().await.err(),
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
