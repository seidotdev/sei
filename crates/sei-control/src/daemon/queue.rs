//! Inputs that wait for a Session. The store decides what may be sent and records it; this
//! starts the turn, one at a time, whenever a Session comes free.
use super::*;
use sei_store::{QueueStore, ScopeStore};
use sei_types::{
    id::{PhysicalSessionId, QueueItemId},
    schema::{BotRole, QueueItemStatus, QueueItemUrgency},
    store::{About, BotView, InputOrigin, QueueEntry, QueueInput, SteerState},
};

/// Send the Session's next waiting input in the background, if there is one and it may go now.
pub(super) fn pump(shared: &Arc<Shared>, session: AgentId) {
    // Keeps the daemon up from before the turn that ended is counted out.
    shared.update(|life| life.turns += 1);
    let mut turns = shared.turns.lock().unwrap();
    while turns.try_join_next().is_some() {}
    let shared = shared.clone();
    turns.spawn(async move {
        if let Err(e) = advance(&shared, session).await {
            crate::log!("sei: the queue of {session} did not go on: {}", e.message);
        }
        shared.queues.send_replace(());
        shared.update(|life| life.turns -= 1);
    });
}

/// Have the running turn, if any, ask whether there is guidance for it.
fn nudge(shared: &Shared, session: AgentId) {
    if let Some(turn) = shared.live.lock().unwrap().get(&session) {
        turn.steer.notify_one();
    }
}

/// The same for every Session with an input waiting, such as after a restart or a rollback.
pub(super) async fn pump_all(shared: &Arc<Shared>) {
    use sei_store::CallStore;
    // The last answer for an agent can have come in just before the daemon left.
    for sessions in [
        shared.store.waiting().await,
        shared.store.answered_calls().await,
    ] {
        match sessions {
            Ok(sessions) => sessions.into_iter().for_each(|s| pump(shared, s)),
            Err(e) => crate::log!("sei: waiting inputs were not read: {}", e.message),
        }
    }
}

async fn advance(shared: &Arc<Shared>, session: AgentId) -> Result<(), SeiError> {
    loop {
        // A turn in flight calls this again when it has ended.
        if shared.held.is_some()
            || shared.life.lock().unwrap().phase != Phase::Serving
            || shared.live.lock().unwrap().contains_key(&session)
        {
            return Ok(());
        }
        // Each answer calls this again.
        if calls::hold(shared, session).await? {
            return Ok(());
        }
        let queue = shared.store.queue(session).await?;
        let next = queue
            .into_iter()
            .find(|e| e.status == QueueItemStatus::Pending);
        let Some(next) = next else {
            let Some(with) = calls::go_on(shared, session, None).await? else {
                return Ok(());
            };
            match shared.store.queue_item(with).await?.status {
                QueueItemStatus::Pending => continue,
                _ => return Ok(()),
            }
        };
        // Everything that can be refused is refused before the input counts as sent.
        let ready = match ready(shared, session, &next).await {
            Ok(ready) => ready,
            Err(e) => {
                shared.store.pause_queue(session, None).await?;
                // What a Bot was woken for is due again after a while.
                shared.alarm.notify_one();
                return Err(e);
            }
        };
        // A rollback is changing the code; its end calls this again.
        let Ok(hold) = shared.begin(&ready.place) else {
            return Ok(());
        };
        if let Some((session, prompt)) = shared.store.dispatch(next.queue_item_id).await? {
            let turn = crate::live::Turn::new(
                session.session_id.agent(),
                session.physical_session_id,
                false,
            );
            if let Some(lent) = shared.loans.of(next.queue_item_id).await {
                let _ = turn.lent.set(lent);
            }
            let launch = Launch {
                session,
                prompt,
                hold,
                gate: None,
                place: ready.place,
                joined: None,
            };
            start_turn(shared, launch, turn);
            return Ok(());
        }
        // Recalled, moved, or its sender lost the right to send it: look at the queue again.
        let after = shared.store.queue(session).await?;
        let head = after.iter().find(|e| e.status == QueueItemStatus::Pending);
        if head.is_some_and(|e| e.queue_item_id == next.queue_item_id) {
            return Ok(());
        }
    }
}

/// Whether a queued input could run now, with nobody at a terminal.
async fn ready(shared: &Shared, session: AgentId, entry: &QueueEntry) -> Result<Ready, SeiError> {
    let summary = listener(&shared.store, &session.to_string()).await?;
    let params = json!({ "pass_env": entry.pass_env, "background": true });
    if summary.bot.is_some() {
        let within = Some(entry.projects.clone());
        return bots::ready(shared, summary, entry.choice.clone(), &params, within).await;
    }
    continuation(shared, summary, entry.choice.clone(), &params).await
}

/// What a person says that a message to a Bot is about, or else what its words name.
pub(super) async fn about(
    shared: &Shared,
    bot: &BotView,
    given: &Value,
    words: &str,
) -> Result<About, SeiError> {
    let one = || {
        error(
            ErrorCode::InvalidParams,
            "about is one `project`, one `goal`, or \"nothing\"",
        )
    };
    Ok(match given {
        Value::Null if bot.role == BotRole::Specialist => {
            About::Named(crate::bots::named(words, &shared.store.projects().await?))
        }
        Value::Null => About::Same,
        Value::String(nothing) if nothing == "nothing" => About::Nothing,
        given => match (&given["project"], &given["goal"]) {
            (name @ Value::String(_), Value::Null) => {
                let mut its = crate::bots::by_name(&shared.store, &json!([name])).await?;
                About::Project(its.pop().ok_or_else(one)?)
            }
            (Value::Null, Value::String(id)) => About::Goal(id.parse().map_err(|_| one())?),
            _ => return Err(one()),
        },
    })
}

pub(super) async fn send(
    shared: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    send_with(shared, params, key, None).await
}

/// The same, with something that was done in a panel.
pub(super) async fn send_with(
    shared: &View,
    params: &Value,
    key: Option<String>,
    mut in_panel: Option<Value>,
) -> Result<Value, SeiError> {
    let invalid = |message| error(ErrorCode::InvalidParams, message);
    let key = key.ok_or_else(|| invalid("agent.send needs an idempotency key"))?;
    let steer = match params["urgency"].as_str() {
        None | Some("queued") => false,
        Some("steer") => true,
        Some("interrupt") => {
            return Err(invalid(
                "stop the turn yourself first; an input never stops one",
            ));
        }
        Some(_) => return Err(invalid("urgency is queued or steer")),
    };
    let turn = turn_id(&params["turn"])?;
    if turn.is_some() && !steer {
        return Err(invalid("only guidance is for one turn"));
    }
    let content = params["content"].as_str().unwrap_or_default().trim();
    let summary = listener(&shared.store, params["target"].as_str().unwrap_or_default()).await?;
    let session = summary.session_id;
    let a_bot = summary.bot.is_some();
    if !a_bot && !params["about"].is_null() {
        return Err(invalid("only a message to a Bot says what it is about"));
    }
    let harness = summary.provider.clone();
    if steer && harness != "codex" {
        return Err(error(
            ErrorCode::Conflict,
            "nothing was sent: this harness takes no input during a turn; send it without `steer` to open the next one",
        ));
    }
    let lease = match params["tools"].as_str() {
        None => None,
        Some(_) if !a_bot || steer => {
            return Err(invalid(
                "an editor's tools are lent for one message to a Bot",
            ));
        }
        Some(lease) => Some(shared.loans.known(shared.caller, lease)?),
    };
    let mut asked = params.clone();
    asked["background"] = json!(true);
    let ready = continuation(shared, summary, None, &asked).await?;
    // The waiting text is stored, so unlike a direct turn's prompt it is also sent redacted.
    let stored = clean_prompt(content, &ready.redactor);
    if stored.is_empty() {
        return Err(invalid("the input is empty"));
    }
    if in_panel.is_none() && harness.starts_with(sei_types::policy::AGENT) {
        in_panel = drafts::along(shared, session.agent(), &params["panels"]).await?;
    }
    if harness.starts_with(sei_types::policy::AGENT) && !params["offers"].is_null() {
        let tools = calls::offered(shared.caller, &params["offers"])?;
        in_panel.get_or_insert_with(|| json!({}))["tools"] = tools;
    }
    let said = match a_bot {
        // The words are of the panel.
        true if in_panel.is_none() => {
            let bot = bots::one(shared, &session.agent().to_string()).await?;
            about(shared, &bot, &params["about"], &stored).await?
        }
        _ => About::Same,
    };
    let mut attach = attachments::asked(params)?;
    let panel = in_panel.map(|what| (("panel.json", sei_types::policy::IN_PANEL), what));
    let shown = shown::asked(&params["shown"], a_bot && !steer)?;
    let shown = shown.map(|what| ((shown::NAME, sei_types::policy::SHOWN), what));
    for (kind, what) in panel.into_iter().chain(shown) {
        let device = match shared.caller {
            Caller::Local(_) => None,
            Caller::Device(id) => Some(id),
        };
        let upload = attachments::done(shared, device, kind, &what).await?;
        attach.push(sei_types::store::Attach::Upload { upload });
    }
    let input = QueueInput {
        attach,
        idempotency_key: key,
        session_id: session,
        content: stored.clone(),
        pass_env: ready.place.requested,
        origin: match shared.caller {
            Caller::Local(peer) => InputOrigin::LocalUser(peer),
            Caller::Device(device) => InputOrigin::Device(device),
        },
        steer,
        turn,
        attended: attended(params) && matches!(shared.caller, Caller::Local(_)),
    };
    // Held until it is noted, so that the input does not start without them.
    let mut lent = match lease {
        Some(_) => Some(shared.loans.items.lock().await),
        None => None,
    };
    let entry = (shared.store.enqueue_about(&input, &said).await)
        .map_err(|e| explain(e, CANNOT_CONTINUE))?;
    if let Some((items, lease)) = lent.as_mut().zip(lease) {
        items.insert(entry.queue_item_id, lease);
    }
    drop(lent);
    if !a_bot {
        remember(shared, params, session.agent());
    }
    nudge(shared, session.agent());
    pump(shared, session.agent());
    let mut result = json!(entry);
    result["redacted"] = json!(stored != content);
    Ok(result)
}

/// One input by its ID, or everything that waits, runs or needs a review.
pub(super) async fn list(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let session = session(shared, params).await?;
    if params["queue_item_id"].is_null() {
        return Ok(
            json!({ "session_id": SessionId::from(session), "items": shared.store.queue(session).await? }),
        );
    }
    Ok(json!(item(shared, params, Some(session)).await?))
}

/// Whether an input's own turn is still to come or under way, and nobody has to do anything first.
pub(super) async fn waits(
    shared: &Shared,
    session: AgentId,
    entry: &QueueEntry,
) -> Result<bool, SeiError> {
    Ok(match entry.status {
        QueueItemStatus::Pending => true,
        // Guidance has no turn of its own: read, refused, or its turn is over.
        QueueItemStatus::Dispatched if entry.urgency == QueueItemUrgency::Steer => {
            let over = shared
                .store
                .progress(session)
                .await?
                .is_none_or(|now| Some(now.turn) != entry.physical_session_id);
            !over && matches!(entry.steer, None | Some(SteerState::HandedOver))
        }
        // Settled, a turn is live until what follows from it is decided too.
        QueueItemStatus::Dispatched => {
            entry.outcome.is_none()
                || (shared.live.lock().unwrap().get(&session))
                    .is_some_and(|t| Some(t.request) == entry.physical_session_id)
        }
        _ => false,
    })
}

/// Answer once the input's own turn is settled, or once it needs somebody. The Session need
/// not be idle then. Giving up the wait changes nothing.
pub(super) async fn wait(
    stream: &mut UnixStream,
    shared: &View,
    id: String,
    params: &Value,
) -> bool {
    let mut changed = shared.queues.subscribe();
    let mut leaving = shared.leaving.subscribe();
    let (read, mut write) = stream.split();
    let settled = async {
        let session = session(shared, params).await?;
        loop {
            changed.mark_unchanged();
            let entry = item(shared, params, Some(session)).await?;
            let waits = waits(shared, session, &entry).await?;
            if !waits {
                return Ok(json!(entry));
            }
            let stopping = shared.life.lock().unwrap().phase == super::Phase::Stopping;
            if stopping && !*shared.leaving.borrow() {
                let why = "the daemon was stopped; the input still waits";
                return Err(error(ErrorCode::HostUnreachable, why));
            }
            let _ = changed.changed().await;
        }
    };
    let result = tokio::select! {
        result = settled => result,
        () = crate::worker::left(&mut leaving) => Err(moved_on()),
        () = closed(&read) => return false,
    };
    reply(&mut write, id, result).await.is_ok()
}

pub(super) async fn recall(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let entry = item(shared, params, None).await?;
    let entry = shared.store.recall(entry.queue_item_id).await?;
    shared.queues.send_replace(());
    Ok(json!(entry))
}

pub(super) async fn reorder(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let entry = item(shared, params, None).await?;
    let before = match (&params["before"], params["first"] == true) {
        (Value::Null, false) => None,
        (Value::Null, true) => shared
            .store
            .queue(entry.session_id.agent())
            .await?
            .into_iter()
            .map(|e| (e.queue_item_id, e.status))
            .find(|(id, status)| {
                *id != entry.queue_item_id && *status != QueueItemStatus::Dispatched
            })
            .map(|(id, _)| id),
        (before, _) => Some(item_id(before)?),
    };
    let moved = shared.store.reorder(entry.queue_item_id, before).await;
    moved.map(|e| json!(e)).map_err(|e| match e.code {
        ErrorCode::Conflict => error(
            ErrorCode::Conflict,
            "only inputs of one Session that still wait can be moved",
        ),
        _ => e,
    })
}

/// Give an input that still waits to the running turn. If that cannot be done it goes on waiting.
pub(super) async fn steer(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let entry = item(shared, params, None).await?;
    let session = listener(&shared.store, &entry.session_id.to_string()).await?;
    if session.provider != "codex" {
        return Err(error(
            ErrorCode::Conflict,
            "this harness takes no input during a turn; the input still waits for its own",
        ));
    }
    let steered = shared
        .store
        .steer(entry.queue_item_id, turn_id(&params["turn"])?);
    let entry = steered.await.map_err(|e| match e.code {
        ErrorCode::Conflict => error(
            ErrorCode::Conflict,
            "nothing changed: that turn is over, or the input is paused, taken back or already sent",
        ),
        _ => e,
    })?;
    nudge(shared, entry.session_id.agent());
    shared.queues.send_replace(());
    Ok(json!(entry))
}

/// Send guidance that its turn did not take as a message of its own.
pub(super) async fn send_draft(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let entry = item(shared, params, None).await?;
    let entry = (shared.store.send_draft(entry.queue_item_id).await).map_err(|e| match e.code {
        ErrorCode::Conflict => error(
            ErrorCode::Conflict,
            "nothing changed: only guidance that certainly did not reach its turn can be sent as a message of its own",
        ),
        _ => e,
    })?;
    let session = entry.session_id.agent();
    nudge(shared, session);
    pump(shared, session);
    shared.queues.send_replace(());
    Ok(json!(entry))
}

/// Let paused inputs go on, or take them all back with `discard`. `reviewed` names the input
/// whose outcome was unknown and that the user has checked; nothing goes past it otherwise.
pub(super) async fn resume(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let session = session(shared, params).await?;
    if !params["reviewed"].is_null() {
        let found = item(
            shared,
            &json!({ "queue_item_id": params["reviewed"] }),
            Some(session),
        )
        .await?;
        (shared.store.review(found.queue_item_id).await).map_err(|e| match e.code {
            ErrorCode::Conflict => error(
                ErrorCode::Conflict,
                "that input does not need a review: it waits, still runs, or its end is known",
            ),
            _ => e,
        })?;
    }
    let waiting =
        |e: &&QueueEntry| matches!(e.status, QueueItemStatus::Pending | QueueItemStatus::Paused);
    let queue = shared.store.queue(session).await?;
    if params["discard"] == true {
        let mut recalled = Vec::new();
        for entry in queue.iter().filter(waiting) {
            recalled.push(shared.store.recall(entry.queue_item_id).await?);
        }
        shared.queues.send_replace(());
        return Ok(json!({ "session_id": SessionId::from(session), "recalled": recalled }));
    }
    if attended(params) {
        shared.store.close_circuit(session).await?;
    }
    // Say now what would only pause it again.
    let draft = |e: &&QueueEntry| e.urgency == QueueItemUrgency::Steer;
    if let Some(first) = queue.iter().find(|e| waiting(e) && !draft(e)) {
        ready(shared, session, first).await?;
    }
    let items =
        (shared.store.resume_queue(session).await).map_err(|e| explain(e, CANNOT_CONTINUE))?;
    nudge(shared, session);
    pump(shared, session);
    Ok(json!({ "session_id": SessionId::from(session), "items": items }))
}

async fn session(shared: &Shared, params: &Value) -> Result<AgentId, SeiError> {
    let target = params["target"].as_str().unwrap_or_default();
    Ok(listener(&shared.store, target).await?.session_id.agent())
}

pub(super) fn turn_id(turn: &Value) -> Result<Option<PhysicalSessionId>, SeiError> {
    if turn.is_null() {
        return Ok(None);
    }
    let id = turn.as_str().and_then(|id| id.parse().ok());
    id.map(Some).ok_or_else(|| {
        error(
            ErrorCode::InvalidParams,
            "a turn must be named by its full ID",
        )
    })
}

fn item_id(id: &Value) -> Result<QueueItemId, SeiError> {
    id.as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "a full queue item ID is required"))
}

async fn item(shared: &View, params: &Value, of: Option<AgentId>) -> Result<QueueEntry, SeiError> {
    let found = shared
        .store
        .queue_item(item_id(&params["queue_item_id"])?)
        .await;
    let missing = || error(ErrorCode::InvalidParams, "no such input in this queue");
    match found {
        Ok(entry) if of.is_none_or(|of| entry.session_id == of.into()) => Ok(entry),
        Err(e) if e.code != ErrorCode::Conflict => Err(e),
        _ => Err(missing()),
    }
}
