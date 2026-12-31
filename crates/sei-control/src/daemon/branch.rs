//! Going on from an earlier point: a fork beside the Session, or a rewind of the Session itself.
//! The store moves the conversation; this restores the code first and holds everything that
//! could change either meanwhile.
use super::*;
use sei_store::BranchStore;
use sei_types::{
    schema::CheckoutKind,
    store::{Cut, CutPoint, SessionFork, SessionRewind},
};
use sei_worker::sandbox::Sandbox;

fn conflict(message: impl AsRef<str>) -> SeiError {
    error(ErrorCode::Conflict, message.as_ref())
}

const NO_CODE: &str = "no snapshot holds the code exactly as it was at that point; \
                       only the conversation can go back there";

pub(super) async fn fork(
    shared: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let invalid = |message| error(ErrorCode::InvalidParams, message);
    let key = key.ok_or_else(|| invalid("agent.fork needs an idempotency key"))?;
    let at_seq = params["at_seq"]
        .as_i64()
        .ok_or_else(|| invalid("at_seq is required"))?;
    let session_id = resolve(&shared.store, params["target"].as_str().unwrap_or_default())
        .await?
        .session_id;
    let mut request = SessionFork {
        idempotency_key: key.clone(),
        session_id,
        at_seq,
        workspace_id: None,
        code: None,
        with_code: params["code"] == true,
        running: Vec::new(),
    };
    if let Some(original) = shared.store.forked(&StoreCaller::Host, &request).await? {
        return Ok(json!(original));
    }
    if request.with_code {
        let source = resolve(&shared.store, &session_id.to_string()).await?;
        if let Some(id) = source.workspace_id {
            let root = shared.store.workspace(id).await?.root_path;
            if (Sandbox::of(Path::new(&root)).map_err(internal)?).is_some() {
                // The copy would be an ordinary worktree, and what is in it would run outside.
                return Err(conflict(
                    "code from a sandbox does not leave it with a fork; fork only the conversation",
                ));
            }
        }
        let cut = (shared
            .store
            .preview_cut(session_id.agent(), CutPoint::At(at_seq)))
        .await?;
        let snapshot = cut.checkpoint_id.ok_or_else(|| conflict(NO_CODE))?;
        let (commit, head) = shared.checkpoints.commit_of(snapshot).await?;
        let project = source
            .project_id
            .ok_or_else(|| conflict("the Session's project is gone"))?;
        // Its own worktree, so the source and whoever works there are not disturbed.
        let opened = shared
            .workspaces
            .create(
                &StoreCaller::Host,
                project,
                None,
                CheckoutKind::Worktree,
                false,
                Some(commit.clone()),
                Vec::new(),
                format!("{key}:code"),
            )
            .await?;
        let root = opened.workspace.root_path.clone().into();
        crate::checkpoint::uncommit(root, commit, head).await?;
        request.workspace_id = Some(opened.workspace.workspace_id);
        request.code = Some(json!({ "checkpoint_id": snapshot, "mode": "isolated" }));
    }
    if let Some(turn) = shared.live.lock().unwrap().get(&session_id.agent()) {
        let tools = turn.tools.lock().unwrap();
        request.running = tools.iter().map(|tool| tool.what.clone()).collect();
    }
    let forked = shared.store.fork_session(&StoreCaller::Host, &request);
    Ok(json!(forked.await?))
}

/// With `preview`, only say what would happen. Otherwise do it, if the Session is still as the
/// caller saw it.
pub(super) async fn rewind(
    shared: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let invalid = |message| error(ErrorCode::InvalidParams, message);
    let session = resolve(&shared.store, params["target"].as_str().unwrap_or_default())
        .await?
        .session_id;
    let point = match params["at_seq"].as_i64() {
        _ if params["undo"] == true => CutPoint::Undo,
        Some(at_seq) => CutPoint::At(at_seq),
        None if params["preview"] == true => CutPoint::Latest,
        None => return Err(invalid("at_seq or undo is required")),
    };
    if params["preview"] == true {
        return Ok(json!(
            shared.store.preview_cut(session.agent(), point).await?
        ));
    }
    let (chat, code) = match params["mode"].as_str() {
        Some("chat") => (true, false),
        Some("code") => (false, true),
        Some("both") => (true, true),
        _ => return Err(invalid("mode must be chat, code or both")),
    };
    let (Some(path_version), Some(last_seq)) =
        (params["path_version"].as_i64(), params["last_seq"].as_i64())
    else {
        return Err(invalid(
            "path_version and last_seq of the preview are required",
        ));
    };
    let mut request = SessionRewind {
        idempotency_key: key.ok_or_else(|| invalid("agent.rewind needs an idempotency key"))?,
        session_id: session,
        point,
        path_version,
        last_seq,
        chat,
        code: None,
        with_code: code,
    };
    if let Some(original) = shared.store.rewound(&StoreCaller::Host, &request).await? {
        return Ok(json!(original));
    }
    let done = apply(shared, &mut request).await;
    // Inputs that came free meanwhile had to wait for the code.
    queue::pump_all(shared).await;
    shared.queues.send_replace(());
    done
}

async fn apply(shared: &View, request: &mut SessionRewind) -> Result<Value, SeiError> {
    const RUNNING: &str = "the Session is working; stop it with `sei stop` first, then look again";
    let session = request.session_id;
    if shared.live.lock().unwrap().contains_key(&session.agent()) {
        return Err(conflict(RUNNING));
    }
    let gate = tokio::time::timeout(
        crate::worker::STOP_GRACE,
        shared.slots.acquire(session.agent()),
    );
    let mut lease = gate.await.map_err(|_| conflict(RUNNING))?;
    if (lease.loaded().as_ref()).is_some_and(|loaded| loaded.hold.count() > 0) {
        return Err(conflict(RUNNING));
    }
    let cut = shared
        .store
        .preview_cut(session.agent(), request.point)
        .await?;
    if (cut.path_version, cut.last_seq) != (request.path_version, request.last_seq) {
        return Err(conflict(
            "the Session went on since you looked; look at what would change again",
        ));
    }
    if let Some(why) = &cut.fork_only {
        return Err(conflict(format!(
            "{why}; the Session cannot go back there itself, but a fork can start there"
        )));
    }
    let snapshot = match request.with_code {
        true => Some(cut.checkpoint_id.ok_or_else(|| conflict(NO_CODE))?),
        false => None,
    };
    // Held until the conversation moved too, so no turn starts between the two.
    let alone = match snapshot {
        Some(snapshot) => Some(shared.checkpoints.alone(snapshot).await?),
        None => None,
    };
    if request.chat
        && let Some(loaded) = lease.loaded().take()
    {
        // It still knows what is about to leave the conversation.
        unload(shared, loaded).await;
    }
    if let (Some(alone), Some(snapshot)) = (&alone, snapshot) {
        // Waiting for all that took a while, and files are not in the store.
        shared.still_allowed().await?;
        // With the conversation it must be this directory or nothing.
        request.code = Some(
            shared
                .checkpoints
                .restore(alone, snapshot, request.chat)
                .await?,
        );
    }
    let moved = async {
        // The process that ended and the restored code may each have left a record.
        let Cut { last_seq, .. } = shared
            .store
            .preview_cut(session.agent(), request.point)
            .await?;
        request.last_seq = last_seq;
        (shared.store.rewind_session(&StoreCaller::Host, request)).await
    };
    match moved.await {
        Ok(done) => Ok(json!(done)),
        Err(mut e) => {
            let before = (request.code.as_ref())
                .filter(|code| code["mode"] == "in_place")
                .and_then(|code| code["protection_checkpoint_id"].as_str()?.parse().ok());
            if let (Some(alone), Some(before)) = (&alone, before)
                && let Err(left) = shared.checkpoints.restore(alone, before, true).await
            {
                e.message = format!(
                    "{}; the code is still changed, because restoring checkpoint {before} failed: {}",
                    e.message, left.message
                );
            }
            Err(e)
        }
    }
}
