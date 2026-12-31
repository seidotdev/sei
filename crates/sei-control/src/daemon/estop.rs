//! The emergency stop. The store keeps the mark and refuses every new start; here is what
//! reaches the work that it found.
use super::*;
use sei_store::StopStore;
use sei_types::{id::WorkItemId, store::StopScope};
use std::{collections::HashSet, sync::atomic::Ordering};

/// A Worker that does not answer the cancel is suspended after its grace, which takes a moment.
const REACH: Duration = Duration::from_secs(12);

/// Tell a turn to end, and to be suspended if it does not answer.
pub(super) fn hold(turn: &crate::live::Turn) {
    turn.hold.send_replace(true);
    turn.cancel.send_replace(true);
}

/// Sessions with a turn that a stop found and that has not ended yet.
pub(super) async fn at_work(shared: &Shared) -> Result<HashSet<AgentId>, SeiError> {
    let stops = shared.store.stops().await?;
    Ok((stops.iter().flat_map(|stop| &stop.turns))
        .filter(|turn| turn.state == "stopping")
        .map(|turn| turn.session_id.agent())
        .collect())
}

/// Run a check of this Task, unless it may not start. It ends once Sei leaves or a stop holds
/// the Task.
pub(super) async fn check(
    shared: &Shared,
    task: WorkItemId,
    check: &sei_worker::verify::Check,
    root: &std::path::Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    redactor: &Arc<sei_worker::stream::Redactor>,
) -> sei_worker::verify::Verification {
    use sei_worker::verify::{Status, Verification, run};
    if *shared.closing.borrow() || shared.store.work_stopped(task).await.unwrap_or(true) {
        return Verification::not_run(Status::Cancelled, "the check was cancelled");
    }
    run(check, root, env, redactor, async |_| {}, ends(shared, task)).await
}

async fn ends(shared: &Shared, task: WorkItemId) {
    let (mut closing, mut stops) = (shared.closing.subscribe(), shared.stops.subscribe());
    while !*closing.borrow_and_update() && !shared.store.work_stopped(task).await.unwrap_or(true) {
        let more = tokio::select! {
            more = closing.changed() => more,
            more = stops.changed() => more,
        };
        if more.is_err() {
            return;
        }
    }
}

/// Why a check was broken off.
pub(super) fn ended(shared: &Shared) -> SeiError {
    match *shared.closing.borrow() {
        true => moved_on(),
        false => error(ErrorCode::Conflict, "an emergency stop ended the check"),
    }
}

/// Bring what runs here in line with the stops in force. Doing it again changes nothing. Gives who
/// is still at work, and whether all the screens are certain to have ended.
pub(super) async fn enforce(
    shared: &Shared,
) -> Result<(HashSet<AgentId>, Result<(), SeiError>), SeiError> {
    let left = at_work(shared).await?;
    for (session, turn) in shared.live.lock().unwrap().iter() {
        match left.contains(session) {
            true => hold(turn),
            // Released since, so a Worker that never answered may now be ended.
            false => drop(turn.hold.send_replace(false)),
        }
    }
    // Commands that go on after their turn, and screens of a harness, are work too.
    for session in shared.slots.keys() {
        if shared.store.stopped(session).await?
            && let Some(mut lease) = shared.slots.try_acquire(&session)
            && let Some(loaded) = lease.loaded().take()
        {
            unload(shared, loaded).await;
        }
    }
    let of = |surface: &sei_types::schema::WorkspaceSurface| -> Option<AgentId> {
        let session: SessionId = surface.meta_json.as_ref()?["session_id"]
            .as_str()?
            .parse()
            .ok()?;
        Some(session.agent())
    };
    let mut screens = HashSet::new();
    for session in shared.workspaces.terminals.list().iter().filter_map(of) {
        if shared.store.stopped(session).await? {
            screens.insert(session);
        }
    }
    let picked = |surface: &_| of(surface).is_some_and(|session| screens.contains(&session));
    let ended = shared.workspaces.terminals.stop(picked).await;
    if (shared.store.stops().await?.iter()).any(|stop| stop.scope == StopScope::Space) {
        tools::stop_all(shared).await;
        plugins::stop_all(shared).await;
    }
    channels::open(shared).await?;
    if let Err(e) = &ended {
        crate::log!("sei: an emergency stop: {}", e.message);
    }
    Ok((left, ended.map(drop)))
}

fn scope(params: &Value) -> Result<StopScope, SeiError> {
    let invalid = |message| error(ErrorCode::InvalidParams, message);
    match (&params["goal_id"], &params["project_id"]) {
        (Value::Null, Value::Null) => Ok(StopScope::Space),
        (goal, Value::Null) => (goal.as_str().and_then(|id| id.parse().ok()))
            .map(|goal_id| StopScope::Goal { goal_id })
            .ok_or_else(|| invalid("goal_id is not a Goal's ID")),
        (Value::Null, _) => Ok(StopScope::Project {
            project_id: project_id(params)?,
        }),
        _ => Err(invalid("name a Goal or a project, not both")),
    }
}

fn keyed(key: Option<String>) -> Result<String, SeiError> {
    key.ok_or_else(|| {
        error(
            ErrorCode::InvalidParams,
            "an emergency stop needs an idempotency key",
        )
    })
}

pub(super) async fn trigger(
    view: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let (scope, key) = (scope(params)?, keyed(key)?);
    // From here on nothing new starts, whatever happens to this daemon.
    view.store.stop(&StoreCaller::Host, &key, scope).await?;
    view.stops.send_replace(());
    let shared = view.shared.clone();
    // It goes on if the one who asked is gone.
    let reaching = tokio::spawn(async move {
        let until = tokio::time::Instant::now() + REACH;
        loop {
            let (left, ended) = enforce(&shared).await?;
            ended?;
            let moving = {
                let live = shared.live.lock().unwrap();
                (left.iter().filter_map(|session| live.get(session)))
                    .any(|turn| !turn.frozen.load(Ordering::Relaxed))
            };
            let moving = moving || shared.channels.tunnel.is_open();
            if !moving || tokio::time::Instant::now() >= until {
                return Ok::<_, SeiError>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    // It is in force already. How far it came is in `estop.status`.
    if params["wait"] != false {
        reaching.await.map_err(internal)??;
    }
    let mut stops = status(view).await?;
    let stops = stops["stops"].as_array_mut().expect("a list");
    let mine = stops.iter().position(|stop| match scope {
        StopScope::Space => stop["scope"] == "space",
        StopScope::Goal { goal_id } => stop["goal_id"] == json!(goal_id),
        StopScope::Project { project_id } => stop["project_id"] == json!(project_id),
    });
    // Somebody may have released it meanwhile.
    Ok(json!({ "stop": mine.map(|at| stops.swap_remove(at)) }))
}

pub(super) async fn status(view: &View) -> Result<Value, SeiError> {
    let mut stops = view.store.stops().await?;
    let live = view.live.lock().unwrap();
    for turn in stops.iter_mut().flat_map(|stop| &mut stop.turns) {
        if turn.state == "stopping" {
            let frozen = (live.get(&turn.session_id.agent()))
                .is_some_and(|turn| turn.frozen.load(Ordering::Relaxed));
            turn.state = if frozen { "frozen" } else { "unconfirmed" }.into();
        }
    }
    Ok(json!({ "stops": stops }))
}

pub(super) async fn release(
    view: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let invalid = |message| error(ErrorCode::InvalidParams, message);
    let at = params["at"]
        .as_str()
        .ok_or_else(|| invalid("say which stop you looked at: its time"))?;
    let restore: Vec<String> = match &params["restore"] {
        Value::Null => Vec::new(),
        ids => serde_json::from_value(ids.clone())
            .map_err(|_| invalid("restore is a list of permission IDs"))?,
    };
    let (scope, key) = (scope(params)?, keyed(key)?);
    (view
        .store
        .release(&StoreCaller::Host, &key, scope, at, &restore))
    .await?;
    let (_, _logged) = enforce(view).await?;
    view.update(|life| life.resting = true);
    view.alarm.notify_one();
    view.queues.send_replace(());
    Ok(json!({ "released": true }))
}
