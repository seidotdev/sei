//! What waits for a person, on this machine and on each device as far as it may see, and what
//! comes of the answers. The first valid answer counts; a later one finds the card closed.
use super::*;
use sei_store::FeedStore;
use sei_types::{
    id::WorkItemId,
    store::{FeedCard, WorkItemChange},
};

/// Cards in one list, unless asked otherwise.
const LISTED: u64 = 20;
/// An answer names at least this much of the version that it was given to.
const SEEN: usize = 8;

fn invalid(message: &str) -> SeiError {
    error(ErrorCode::InvalidParams, message)
}

fn closed() -> SeiError {
    error(
        ErrorCode::CardClosed,
        "there is no such card now: it was answered, or it no longer matters. Nothing was done",
    )
}

fn device(view: &View) -> Option<DeviceId> {
    match view.caller {
        Caller::Local(_) => None,
        Caller::Device(id) => Some(id),
    }
}

async fn cards(view: &View) -> Result<Vec<FeedCard>, SeiError> {
    let mut cards = view.store.cards(device(view)).await?;
    if device(view).is_some() {
        // It uses programs and variables of this machine, as `run.retry` does.
        let here = "this can only be done on the Space's own machine";
        for option in cards.iter_mut().flat_map(|card| &mut card.options) {
            if option.id == "retry" {
                option.refused = Some(here.into());
            }
        }
    }
    Ok(cards)
}

pub(super) async fn list(view: &View, params: &Value) -> Result<Value, SeiError> {
    let mut cards = cards(view).await?;
    let needs_you = cards.iter().filter(|card| card.needs_you).count();
    match params["filter"].as_str() {
        None | Some("all") => {}
        Some("needs-you") => cards.retain(|card| card.needs_you),
        Some(_) => return Err(invalid("filter is all or needs-you")),
    }
    let limit = params["limit"].as_u64().unwrap_or(LISTED).clamp(1, 100) as usize;
    let folded = cards.len().saturating_sub(limit);
    cards.truncate(limit);
    Ok(json!({ "cards": cards, "folded": folded, "needs_you": needs_you }))
}

pub(super) async fn respond(
    view: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("an answer needs an idempotency key"))?;
    let text = |name: &str| params[name].as_str().unwrap_or_default();
    let (id, choice, seen) = (text("card_id"), text("choice"), text("version"));
    if seen.len() < SEEN {
        return Err(invalid(
            "an answer names the version of the card that it is for",
        ));
    }
    let card = (cards(view).await?.into_iter()).find(|card| card.card_id == id);
    match &card {
        // Of one that it may not see, a device learns no more than this.
        None if device(view).is_some() => return Err(closed()),
        // It may be this very answer again, which the store knows by its key.
        None => {}
        Some(card) => {
            if !card.version.starts_with(seen) {
                return Err(error(
                    ErrorCode::Conflict,
                    "this has changed since you looked at it; look at the card again",
                ));
            }
            let option = card.options.iter().find(|option| option.id == choice);
            let option = option.ok_or_else(|| {
                let offered: Vec<_> = card.options.iter().map(|o| o.id.as_str()).collect();
                invalid(&format!("choose one of: {}", offered.join(", ")))
            })?;
            if let Some(why) = &option.refused {
                return Err(error(ErrorCode::Conflict, why));
            }
        }
    }
    if id.starts_with("gat_") {
        let said = json!({ "gate_id": id, "answer": choice, "note": params["note"] });
        return tasks::answer(view, &said, Some(key)).await;
    }
    if let Some(card) = card.as_ref().filter(|card| card.kind == "race")
        && let Some(nth) = choice
            .split('-')
            .next()
            .and_then(|n| n.parse::<usize>().ok())
    {
        let of = &card.details["candidates"][nth - 1]["task_id"];
        let candidate = of
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or_else(closed)?;
        let store = acting(view, card, false).await?.store;
        let by = device(view).map_or("host".to_owned(), |device| device.to_string());
        let stop = choice.ends_with("-stop");
        return race::pick(view, &store, (&by, &key), candidate, seen, stop).await;
    }
    if let Ok(task) = id.parse::<WorkItemId>() {
        return about_task(view, task, card, choice, seen, key).await;
    }
    let card = card.ok_or_else(closed)?;
    if card.kind == "undelivered" {
        use sei_store::ChannelStore;
        let store = acting(view, &card, false).await?.store;
        store.message_seen(id, seen).await?;
        return Ok(json!({ "message_id": id, "seen": true }));
    }
    if card.kind == "delivery" {
        let view = acting(view, &card, false).await?;
        deliveries::over(&view, id, seen).await?;
        return Ok(json!({ "operation_id": id, "seen": true }));
    }
    let session = card.session_id.clone();
    let (method, params) = match choice {
        "resume" => (
            "agent.queue_resume",
            json!({ "target": session, "interactive": params["interactive"] }),
        ),
        "stop" => ("session.stop", json!({ "session_id": session })),
        "hand_back" => (
            "agent.hand_back",
            json!({ "target": card.work_item_id, "held_ref": id }),
        ),
        _ => return Err(closed()),
    };
    let view = acting(view, &card, runs(method)).await?;
    Box::pin(handle(&view, method, &params, Some(key))).await
}

/// The request, with a store that checks in every transaction that the device may still do this.
async fn acting(view: &View, card: &FeedCard, runs: bool) -> Result<View, SeiError> {
    use sei_store::DeviceStore;
    let store = match device(view) {
        None => view.store.clone(),
        Some(device) => {
            let target = match card.target() {
                Some(target) => target,
                None => GrantTarget::Space(view.shared.store.space_id().await?),
            };
            (view.shared.store).acting(device, Permission::WorkspaceWrite, target, runs)
        }
    };
    let view = View {
        shared: view.shared.clone(),
        store,
        caller: view.caller,
    };
    view.still_allowed().await?;
    Ok(view)
}

async fn about_task(
    view: &View,
    task: WorkItemId,
    card: Option<FeedCard>,
    choice: &str,
    seen: &str,
    key: String,
) -> Result<Value, SeiError> {
    let change = match choice {
        "accept" => WorkItemChange::Complete,
        "approve" => WorkItemChange::Approve,
        "cancel" | "reject" => WorkItemChange::Cancel,
        "seen" => WorkItemChange::Seen,
        "retry" => {
            let run = card.ok_or_else(closed)?.details["run_id"].clone();
            return tasks::retry(view, run, key).await;
        }
        "run" => {
            card.ok_or_else(closed)?;
            bots::serving(view)?;
            let asked = json!({ "work_item_id": task, "background": true });
            let (result, launch) = tasks::accept_run(view, &asked, Some(key)).await?;
            bots::go(view, launch);
            return Ok(result);
        }
        _ => return Err(closed()),
    };
    let store = match &card {
        Some(card) => acting(view, card, choice == "approve").await?.store,
        None => view.store.clone(),
    };
    let answered = store.answer_task(device(view), &key, task, &change, seen);
    let stuck = answered.await?;
    tasks::changed(view, task, &change, choice == "approve", stuck).await
}
