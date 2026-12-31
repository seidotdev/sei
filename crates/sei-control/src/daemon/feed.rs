//! What waits for a person, on this machine and on each device as far as it may see, and what
//! comes of the answers. The first valid answer counts; a later one finds the card closed.
use super::*;
use crate::interaction::invalid;
use sei_store::{FeedStore, TaskStore};
use sei_types::{
    id::WorkItemId,
    store::{FeedCard, WorkItemChange},
};
use std::collections::HashMap;

/// Cards in one list, unless asked otherwise.
const LISTED: u64 = 20;
/// Cards with one cause that are listed one by one.
const TOGETHER: usize = 20;
/// Those of one workflow, because one answer to all that are listed settles them.
const PAUSED_TOGETHER: usize = 100;
/// An answer names at least this much of the version that it was given to.
pub(super) const SEEN: usize = 8;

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

pub(super) async fn cards(view: &View) -> Result<Vec<FeedCard>, SeiError> {
    let mut cards = view.store.cards(device(view)).await?;
    if let Some(device) = device(view) {
        for card in &mut cards {
            for nth in 0..card.options.len() {
                if let Some(method) = more(card, &card.options[nth].id)
                    && let Err(why) = asking(view, device, method).await
                {
                    card.options[nth].refused.get_or_insert(why.message);
                    if card.kind == "stopped" {
                        // Nor does it learn which other project that is.
                        card.options[nth].label = "Let it run by itself again".into();
                        card.details["schedule"]["hears"] = Value::Null;
                    }
                }
            }
        }
        // It uses programs and variables of this machine, as `run.retry` does.
        let here = "this can only be done on the Space's own machine";
        for option in cards.iter_mut().flat_map(|card| &mut card.options) {
            if option.id == "retry" {
                // What hinders it here as well says what to do.
                option.refused.get_or_insert_with(|| here.into());
            }
        }
    }
    Ok(cards)
}

pub(super) async fn list(view: &View, params: &Value) -> Result<Value, SeiError> {
    listed(cards(view).await?, params)
}

/// The cards as a client asked for them.
pub(super) fn listed(mut cards: Vec<FeedCard>, params: &Value) -> Result<Value, SeiError> {
    let needs_you = cards.iter().filter(|card| card.needs_you).count();
    match params["filter"].as_str() {
        None | Some("all") => {}
        Some("needs-you") => cards.retain(|card| card.needs_you),
        Some(_) => return Err(invalid("filter is all or needs-you")),
    }
    let all = cards.len();
    let minutes: u32 = cards.iter().map(FeedCard::minutes).sum();
    let asked = cards.iter().filter(|card| card.needs_you);
    let oldest = asked
        .map(|card| card.created_at.as_str())
        .filter(|at| !at.is_empty());
    let oldest = oldest.min().map(str::to_owned);
    let limit = params["limit"].as_u64().unwrap_or(LISTED).clamp(1, 100) as usize;
    let cards = together(cards, limit);
    let folded = all - cards.len();
    Ok(
        json!({ "cards": cards, "folded": folded, "needs_you": needs_you,
        "minutes": minutes, "oldest_at": oldest }),
    )
}

/// The first `limit` things to look at. Cards with one cause are one of them and stand together,
/// each with its own ID, version and choices.
fn together(cards: Vec<FeedCard>, limit: usize) -> Vec<Value> {
    let mut found: Vec<Vec<FeedCard>> = Vec::new();
    let mut places = HashMap::new();
    for card in cards {
        let cause = card.cause().map(|cause| cause.map(str::to_owned));
        let place = match cause {
            Some(cause) => *places.entry(cause).or_insert(found.len()),
            None => found.len(),
        };
        match found.get_mut(place) {
            Some(same) => same.push(card),
            None => found.push(vec![card]),
        }
    }
    let shown = found.into_iter().take(limit).flat_map(|same| {
        let count = same.len();
        let most = match same[0].kind.as_str() {
            "workflow" => PAUSED_TOGETHER,
            _ => TOGETHER,
        };
        same.into_iter()
            .take(most)
            .enumerate()
            .map(move |(nth, card)| {
                let (urgent, minutes) = (card.urgent(), card.minutes());
                let mut card = json!(card);
                card["urgent"] = json!(urgent);
                card["minutes"] = json!(minutes);
                card["same_cause"] = json!((count > 1).then_some(count));
                card["leads"] = json!(nth == 0);
                card
            })
    });
    shown.collect()
}

pub(super) async fn respond(
    view: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("an answer needs an idempotency key"))?;
    let by = device(view).map_or("host".to_owned(), |device| device.to_string());
    // The card may be gone because of this very answer, whose reply was lost.
    if let Some(told) = view.shared.store.told(&by, &key, params).await? {
        return Ok(told);
    }
    let told = decide(view, params, key.clone()).await?;
    if let Err(e) = view.shared.store.tell(&by, &key, params, &told).await {
        // It was done, so it is no failure.
        crate::log!("sei: the reply to an answer was not kept: {}", e.message);
    }
    Ok(told)
}

async fn decide(view: &View, params: &Value, key: String) -> Result<Value, SeiError> {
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
                invalid(format!("choose one of: {}", offered.join(", ")))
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
    if card.kind == "tools" {
        use sei_store::ToolStore;
        let store = acting(view, &card, false).await?.store;
        store.decline_tools(id, seen).await?;
        return Ok(json!({ "card_id": id, "declined": true }));
    }
    if card.kind == "workflow" {
        let flow = id.parse().map_err(|_| closed())?;
        let store = acting(view, &card, false).await?.store;
        sei_store::FlowStore::resolve_flow(&store, flow, seen, choice == "retry").await?;
        view.alarm.notify_one();
        return Ok(json!({ "flow_id": id, "goes_on": choice == "retry" }));
    }
    if card.kind == "request" {
        let view = acting(view, &card, false).await?;
        let became = requests::settle(&view, id, choice == "arrived").await?;
        return Ok(json!(became));
    }
    if card.kind == "doubt" {
        use sei_types::store::{ResultStore, StoreCaller};
        let store = acting(view, &card, false).await?.store;
        let holds = choice == "holds";
        store.judge_result(&StoreCaller::Host, id, holds).await?;
        view.alarm.notify_one();
        return Ok(json!({ "result": id, "holds": holds }));
    }
    if card.kind == "pull" {
        let store = match device(view) {
            None => view.store.clone(),
            Some(_) if choice == "seen" => acting(view, &card, false).await?.store,
            Some(device) => asking(view, device, "work_item.follow_pull").await?,
        };
        sei_store::PullStore::answer_pull(&store, id, seen, choice).await?;
        view.alarm.notify_one();
        return Ok(json!({ "card_id": id, "goes_on": choice == "again" }));
    }
    if card.kind == "rules" {
        let store = match device(view) {
            None => view.store.clone(),
            Some(device) => asking(view, device, "bot.change_files").await?,
        };
        let take = choice == "approve";
        sei_store::FileStore::answer_rules(&store, id, take).await?;
        return Ok(json!({ "card_id": id, "changed": take }));
    }
    if card.kind == "file" {
        let store = match device(view) {
            None => view.store.clone(),
            Some(device) => asking(view, device, "bot.change_files").await?,
        };
        store.answer_saved(id, choice)?;
        bot_files::look(&view.shared).await;
        return Ok(json!({ "card_id": id, "did": choice }));
    }
    if card.kind == "notes" {
        let store = match device(view) {
            None => view.store.clone(),
            Some(device) => asking(view, device, "bot.tidy_memory").await?,
        };
        let (bot, on) = (id.parse().map_err(|_| closed())?, choice == "tidy");
        sei_store::MemoryStore::tidies(&store, bot, on).await?;
        if on {
            super::memory::begin(&view.shared, bot);
        }
        return Ok(json!({ "bot_id": bot, "tidies": on }));
    }
    if card.kind == "delivery" {
        if choice == "deliver" {
            let store = match device(view) {
                None => view.store.clone(),
                Some(device) => asking(view, device, "work_item.deliver").await?,
            };
            return deliveries::release(&view.shared, &store, (id, seen), key).await;
        }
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
        "decline" => (
            "tool.answer",
            json!({ "call_id": id, "status": "refused", "error": "the user declined" }),
        ),
        "done" | "not_done" => (
            "tool.settle",
            json!({ "call_id": id, "done": choice == "done" }),
        ),
        "hand_back" => (
            "agent.hand_back",
            json!({ "target": card.work_item_id, "held_ref": id }),
        ),
        _ => return Err(closed()),
    };
    let view = acting(view, &card, runs(method, Permission::WorkspaceWrite)).await?;
    Box::pin(handle(&view, method, &params, Some(key))).await
}

/// The request that a choice is as well, where to answer cards of the project is not enough.
fn more(card: &FeedCard, choice: &str) -> Option<&'static str> {
    let hears = card.details["schedule"]["hears"][0].as_str();
    match choice {
        "deliver" => Some("work_item.deliver"),
        _ if matches!(card.kind.as_str(), "rules" | "file") => Some("bot.change_files"),
        _ if card.kind == "notes" => Some("bot.tidy_memory"),
        "holds" | "wrong" if card.kind == "doubt" => Some("result.judge"),
        "again" | "leave" if card.kind == "pull" => Some("work_item.follow_pull"),
        "resume" if card.kind == "check" => Some("work_item.resume"),
        "resume" if hears.is_some() && hears != card.project_id.as_deref() => {
            Some("work_item.schedule")
        }
        _ => None,
    }
}

/// A store for what the device asks for, as if it had asked for it without a card.
async fn asking(view: &View, device: DeviceId, method: &str) -> Result<StorePool, SeiError> {
    let mut params = json!({});
    let caller = Caller::Device(device);
    Ok((super::view(&view.shared, caller, method, &mut params).await?).store)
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
        "look" => WorkItemChange::Look,
        "resume" => WorkItemChange::Resume,
        "off" => WorkItemChange::Schedule(None),
        "retry" => {
            let run = card.ok_or_else(closed)?.details["run_id"].clone();
            return tasks::retry(view, run, key).await;
        }
        "run" => {
            card.ok_or_else(closed)?;
            bots::serving(view)?;
            // What a Bot wanted to start goes on the way it would have.
            let found = view.store.work_items(Some(task)).await?.pop();
            if found.is_some_and(|task| task.session_id.is_none() && task.bot_id.is_some()) {
                return Ok(json!({ "work_item_id": task, "run": bots::start(view, task).await }));
            }
            let asked = json!({ "work_item_id": task, "background": true });
            let (result, launch) = tasks::accept_run(view, &asked, Some(key), false).await?;
            bots::go(view, launch);
            return Ok(result);
        }
        _ => return Err(closed()),
    };
    let runs = matches!(choice, "approve" | "resume");
    let store = match (&card, device(view)) {
        (Some(card), Some(device)) if let Some(method) = more(card, choice) => {
            asking(view, device, method).await?
        }
        (Some(card), _) => acting(view, card, runs).await?.store,
        (None, _) => view.store.clone(),
    };
    let answered = store.answer_task(device(view), &key, task, &change, seen);
    let stuck = answered.await?;
    tasks::changed(view, task, &change, choice == "approve", stuck).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_paused_for_one_reason_is_one_thing_with_all_that_one_answer_can_settle() {
        let card = |kind: &str, nth: usize, details: Value| FeedCard {
            card_id: format!("{kind}{nth}"),
            kind: kind.into(),
            version: nth.to_string(),
            needs_you: true,
            title: "t".into(),
            project_id: Some("p".into()),
            work_item_id: None,
            session_id: None,
            lead: None,
            options: Vec::new(),
            details,
            blocks: 0,
            created_at: String::new(),
        };
        let work = |nth, plugin: &str, workflow: &str, why: &str| {
            let of = json!({ "plugin_id": plugin, "workflow": workflow, "reason": why });
            card("workflow", nth, of)
        };
        let mut all: Vec<_> = (0..103).map(|nth| work(nth, "a", "w", "why")).collect();
        all.push(work(103, "b", "w", "why"));
        all.push(work(104, "a", "v", "why"));
        all.push(work(105, "a", "w", "other"));
        all.extend((0..25).map(|nth| card("failed", nth, json!({ "reason": "why" }))));
        let shown = together(all, 20);
        let count = |of: &dyn Fn(&&Value) -> bool| shown.iter().filter(of).count();
        assert_eq!(count(&|card| card["leads"] == true), 5);
        assert_eq!(count(&|card| card["same_cause"] == 103), 100);
        assert_eq!(count(&|card| card["same_cause"] == 25), 20);
    }
}
