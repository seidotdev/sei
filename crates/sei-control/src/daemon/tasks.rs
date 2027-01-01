//! Tasks and Goals as a client creates and reads them, how a run of one is accepted, and how it
//! goes from one step to the next, across restarts and while it rests.
use super::*;
use crate::interaction::invalid;
use crate::{cancel, verify::Gate};
use sei_store::{DeviceStore, DutyStore, FailureStore, FeedStore, TaskStore};
use sei_types::{
    id::WorkItemId,
    schema::WorkItemKind,
    store::{
        AtLimit, DelegatedSession, DueStep, GateAnswer, NextStep, QUESTION, Repository, RunRequest,
        RunState, Way, When, WorkItemChange, WorkItemDraft, WorkItemView,
    },
};
use std::time::SystemTime;

fn results(params: &Value, name: &str) -> Result<Vec<String>, SeiError> {
    match &params[name] {
        Value::Null => Ok(Vec::new()),
        given => serde_json::from_value(given.clone())
            .map_err(|_| invalid(format!("{name} is a list of results"))),
    }
}

fn items(params: &Value, name: &str) -> Result<Vec<WorkItemId>, SeiError> {
    let given = match &params[name] {
        Value::Null => return Ok(Vec::new()),
        Value::Array(given) => given,
        _ => return Err(invalid(format!("{name} is a list of full Task IDs"))),
    };
    let ids = given
        .iter()
        .map(|id| id.as_str().unwrap_or_default().parse());
    ids.collect::<Result<_, _>>()
        .map_err(|_| invalid(format!("{name} is a list of full Task IDs")))
}

fn item(params: &Value, name: &str) -> Result<Option<WorkItemId>, SeiError> {
    let id = params[name].as_str().map(str::parse).transpose();
    id.map_err(|_| invalid(format!("{name} must be a full Task or Goal ID")))
}

fn budget(params: &Value) -> Result<Option<sei_types::policy::Budget>, SeiError> {
    serde_json::from_value(params["budget"].clone()).map_err(|e| invalid(format!("budget: {e}")))
}

pub(super) async fn create(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    make(shared, params, key, None).await
}

async fn make(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
    from: Option<&str>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("work_item.create needs an idempotency key"))?;
    let kind = match params["kind"].as_str() {
        None | Some("task" | "check") => WorkItemKind::Task,
        Some("goal") => WorkItemKind::Goal,
        Some(_) => return Err(invalid("kind is task, goal or check")),
    };
    let project = project_id(params)?;
    let check = match params["kind"] == "check" {
        true => Some(checks::reads(shared, project, &params["read"]).await?),
        false => None,
    };
    let (_, redactor) = approved_env(shared, project, &json!({})).await?;
    // Stored as a prompt is: without the secrets known here.
    let mut cut = false;
    let mut text = |name: &str| {
        let given = params[name].as_str()?;
        let kept = clean_prompt(given, &redactor);
        cut |= kept != given.trim();
        Some(kept).filter(|t| !t.is_empty())
    };
    let title = text("title").ok_or_else(|| invalid("a title is required"))?;
    let (objective, done_when) = (text("objective"), text("done_when"));
    let root = shared.store.project(project).await?.root_path;
    // Every run freezes the check again, against the files as they are then.
    let gate = Gate::requested(params, &root, &redactor).await?;
    let draft = WorkItemDraft {
        idempotency_key: key,
        kind,
        project_id: project,
        parent_id: item(params, "parent_id")?,
        goal_id: item(params, "goal_id")?,
        title,
        objective,
        done_when,
        verify: gate.as_ref().map(Gate::request),
        depends_on: items(params, "depends_on")?,
        uses: results(params, "uses")?,
        draft: params["draft"].as_bool().unwrap_or(false),
        from_task: item(params, "from_task_id")?,
        budget: budget(params)?,
        no_review: params["no_review"] == true,
        independent_review: params["review"] == true,
        notify: params["notify"] == true,
        check,
        ongoing: params["ongoing"] == true,
        copied_from: item(params, "copied_from")?,
        how: crate::ways::asked(&shared.store, params, project).await?,
        goes_on: item(params, "goes_on_from")?.map(|task| sei_types::store::GoOnFrom {
            task,
            apart: params["new_session"] == true,
            same: params["same_session"] == true,
        }),
    };
    let id = match from {
        Some(program) => shared.store.submit_work_item(program, &draft).await?,
        None => (shared.store.create_work_item(&StoreCaller::Host, &draft)).await?,
    };
    let mut made = json!({ "work_item_id": id });
    if cut {
        made["redacted"] = json!(true);
    }
    Ok(made)
}

/// New work with the text of a Task as it is now, and nothing else of that one.
pub(super) async fn copy(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let id = item(params, "work_item_id")?.ok_or_else(|| invalid("a full Task ID is required"))?;
    let of = (shared.store.work_items(Some(id)).await?.pop())
        .ok_or_else(|| invalid("there is no such Task"))?;
    let check = of.verify.unwrap_or_default();
    let title = Some(&params["title"]).filter(|title| !title.is_null());
    let asked = json!({ "project_id": of.project_id, "title": title.unwrap_or(&json!(of.title)),
        "objective": of.objective, "done_when": of.done_when, "verify": check["command"],
        "repair_attempts": check["repair_attempts"], "draft": params["draft"], "copied_from": id,
        "repositories": called(&of.repositories) });
    make(shared, &asked, key, None).await
}

/// The names of these repositories.
fn called(all: &[Repository]) -> Vec<&str> {
    all.iter().map(|one| one.name.as_str()).collect()
}

/// The one repository that a Task works in, or `None` for several.
async fn only(
    shared: &Shared,
    project: ProjectId,
    all: &[Repository],
) -> Result<Option<String>, SeiError> {
    Ok(match all {
        [] => Some(shared.store.project(project).await?.root_path),
        [one] => Some(one.path.clone()),
        _ => None,
    })
}

/// Something new that goes on from a Task that is done, or from its Session. What that one was asked
/// for, and what was accepted of it, stays as it is. With `dry_run` it only says where this would go
/// on. Nothing runs yet.
pub(super) async fn go_on_from(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let target = params["target"].as_str().unwrap_or_default();
    let from = match target.parse::<WorkItemId>() {
        Ok(task) => task.to_string(),
        Err(_) => (resolve(&shared.store, target).await?.session_id.agent()).to_string(),
    };
    let goal = item(params, "goal_id")?.map(|id| id.to_string());
    let apart = (params["new_session"] == true).then(|| "another one was asked for".to_owned());
    let same = params["same_session"] == true;
    let planned = |apart| (shared.store).goes_on_from(from.clone(), goal.clone(), apart, same);
    let mut plan = match planned(apart).await? {
        on if on.session_id.is_none() => on,
        on => {
            let place = on
                .workspace_id
                .ok_or_else(|| invalid("no such workspace"))?;
            let place = shared.store.workspace(place).await?;
            match Path::new(&place.root_path).exists() {
                true => on,
                false => planned(Some("its files are gone".to_owned())).await?,
            }
        }
    };
    // Only what can still be had, and it has to be kept for that.
    let mut there = Vec::new();
    let mut undelivered = false;
    if let (Ok(task), Some(project)) = (plan.from.parse(), plan.project_id) {
        let of = shared.store.work_items(Some(task)).await?.pop();
        there = of.map(|of| of.repositories).unwrap_or_default();
        if let Some(repo) = only(shared, project, &there).await? {
            undelivered = deliveries::early(shared, task, project, &repo)
                .await
                .is_ok();
        }
    }
    plan.undelivered &= plan.session_id.is_none() && undelivered;
    let mut told = json!({ "goes_on": plan });
    if params["dry_run"] == true {
        return Ok(told);
    }
    let content = params["content"].as_str().unwrap_or_default().trim();
    if content.is_empty() {
        return Err(invalid("say what is to be done"));
    }
    let title: String = match params["title"].as_str() {
        Some(title) => title.to_owned(),
        None => (content.lines().next().unwrap_or_default().chars().take(80)).collect(),
    };
    let mut asked = params.clone();
    for (name, value) in [
        ("kind", json!("task")),
        ("project_id", json!(plan.project_id)),
        ("goal_id", json!(plan.goal_id)),
        ("title", json!(title)),
        ("objective", json!(content)),
        ("goes_on_from", json!(plan.from)),
        ("new_session", json!(plan.session_id.is_none())),
        ("refers", json!([plan.from])),
    ] {
        asked[name] = value;
    }
    // It is about the same code, unless they say another.
    if asked["repositories"].is_null() {
        asked["repositories"] = json!(called(&there));
    }
    let made = make(shared, &asked, key, None).await?;
    let task = item(&made, "work_item_id")?;
    let task = shared.store.work_items(task).await?.pop();
    // Something may have come in between, and what counts is what was made.
    if task.is_some_and(|task| task.session_id.is_none()) && plan.session_id.is_some() {
        told["goes_on"] = json!(planned(None).await?);
    }
    told["work_item_id"] = made["work_item_id"].clone();
    told["redacted"] = made["redacted"].clone();
    Ok(told)
}

/// What a person changes about the text of a Task or a Goal.
async fn wording(
    shared: &Shared,
    params: &Value,
    id: WorkItemId,
) -> Result<(sei_types::store::Wording, bool), SeiError> {
    let of = (shared.store.work_items(Some(id)).await?.pop())
        .ok_or_else(|| invalid("there is no such Task or Goal"))?;
    let project = of
        .project_id
        .ok_or_else(|| invalid("it belongs to no project"))?;
    let (_, redactor) = approved_env(shared, Some(project), &Value::Null).await?;
    let root = shared.store.project(project).await?.root_path;
    let verify = (Gate::requested(params, &root, &redactor).await?.as_ref()).map(Gate::request);
    let mut cut = false;
    let mut text = |name: &str| {
        let given = params[name].as_str()?;
        let kept = clean_prompt(given, &redactor);
        cut |= kept != given.trim();
        Some(kept)
    };
    let new = sei_types::store::Wording {
        title: text("title"),
        objective: text("objective"),
        done_when: text("done_when"),
        verify,
        ongoing: params["ongoing"].as_bool(),
        review: params["review"].as_bool(),
    };
    Ok((new, cut))
}

/// What went wrong with a Task so far, and what of it the next try is told.
pub(super) async fn failures(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = item(params, "work_item_id")?.ok_or_else(|| invalid("a full Task ID is required"))?;
    Ok(json!({ "failures": shared.store.failures(id).await? }))
}

/// Correct one of them, or keep it from the next try. Without either, take that back.
pub(super) async fn note_failure(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = item(params, "work_item_id")?.ok_or_else(|| invalid("a full Task ID is required"))?;
    let failure = params["failure_id"].as_str().unwrap_or_default();
    let project = shared.store.work_items(Some(id)).await?.pop();
    let project = project.and_then(|task| task.project_id);
    let (_, redactor) = approved_env(shared, project, &Value::Null).await?;
    let says = params["says"]
        .as_str()
        .map(|says| clean_prompt(says, &redactor));
    let says = says.filter(|says| !says.is_empty());
    if says.as_ref().is_some_and(|says| says.len() > 2000) {
        return Err(invalid("a correction has 2000 bytes at most"));
    }
    let note = sei_types::store::FailureNote {
        ignored: params["ignored"] == true,
        says,
    };
    let left = shared.store.note_failure(id, failure, note).await?;
    Ok(json!({ "failures": left }))
}

fn program(params: &Value) -> Result<&str, SeiError> {
    (params["program"].as_str()).ok_or_else(|| invalid("the program that asks needs a name"))
}

/// Another program on this machine asks for a Task. It gets a draft and never more, whatever else
/// it sends, and a person decides about it.
pub(super) async fn submit(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let of = |name: &str| params[name].clone();
    let asked = json!({ "project_id": of("project_id"), "title": of("title"),
        "objective": of("objective"), "done_when": of("done_when"), "draft": true });
    make(shared, &asked, key, Some(program(params)?)).await
}

/// How far a Task is that the same program submitted. Not what was said or done in it.
pub(super) async fn submitted(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = item(params, "work_item_id")?.ok_or_else(|| invalid("a full Task ID is required"))?;
    if !shared.store.submitted(program(params)?, id).await? {
        return Err(invalid("you submitted no such Task"));
    }
    let found = shared.store.work_items(Some(id)).await?;
    let task = found
        .first()
        .ok_or_else(|| invalid("there is no such Task"))?;
    let run = task.runs.first();
    let state = match (task.lifecycle.as_str(), task.plan_status.as_str()) {
        ("completed", _) => "completed",
        ("open", "draft") => "waits for the user's approval",
        ("open", "ready") => match run.map(|run| run.outcome.as_deref()) {
            None => "approved",
            Some(None) => "running",
            Some(Some("completed")) => "waits for the user to accept it",
            Some(Some(_)) => "did not succeed; the user decides what is next",
        },
        _ => "turned down or cancelled",
    };
    Ok(json!({ "work_item_id": id, "state": state }))
}

/// What shows all of some work and what it is a part of is for who may read all of it.
async fn sees_all(shared: &View) -> Result<(), SeiError> {
    let Caller::Device(device) = shared.caller else {
        return Ok(());
    };
    let all = GrantTarget::Space(shared.shared.store.space_id().await?);
    match terminal::sees(shared, device, all).await? {
        true => Ok(()),
        false => Err(error(
            ErrorCode::ScopeForbidden,
            "this device may not see all of the work that this is about",
        )),
    }
}

/// Decide about a Task or a Goal. Whoever waited for that is looked at again at once.
pub(super) async fn change(
    shared: &View,
    method: &str,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("a change needs an idempotency key"))?;
    let id = item(params, "work_item_id")?.ok_or_else(|| invalid("a full ID is required"))?;
    let limit = |name: &str| match &params[name] {
        Value::Null => Ok(None),
        given => (given.as_u64().and_then(|n| u32::try_from(n).ok()))
            .map(Some)
            .ok_or_else(|| invalid(format!("{name} is a whole number"))),
    };
    let mut cut = false;
    let change = match method {
        "work_item.approve" => WorkItemChange::Approve,
        "work_item.complete" => WorkItemChange::Complete,
        "work_item.cancel" => WorkItemChange::Cancel,
        "work_item.look" => WorkItemChange::Look,
        "work_item.end" => WorkItemChange::End,
        "work_item.resume" => WorkItemChange::Resume,
        "work_item.promote" => WorkItemChange::Promote,
        "work_item.edit" => {
            let (new, redacted) = wording(shared, params, id).await?;
            cut = redacted;
            WorkItemChange::Edit(new)
        }
        "work_item.lead" => {
            sees_all(shared).await?;
            let to = bots::one(shared, params["bot"].as_str().unwrap_or_default()).await?;
            let also = items(params, "also")?;
            match params["seen"].as_str() {
                Some(seen) => WorkItemChange::Lead {
                    to: to.id,
                    seen: seen.to_owned(),
                    also,
                },
                // Only to look at. Nothing is changed by that.
                None => {
                    let plan = shared.store.led_by(id, to.id, also).await?;
                    let now = match plan.from {
                        Some(id) => Some(bots::one(shared, &id.to_string()).await?.slug),
                        None => None,
                    };
                    let mut plan = json!(plan);
                    plan["now"] = json!(now);
                    plan["runs_on"] = json!(to.choice);
                    return Ok(plan);
                }
            }
        }
        "work_item.allow" => {
            let (days, max_open) = (limit("days")?, limit("max_open")?);
            let projects = crate::bots::by_name(&shared.store, &params["projects"]).await?;
            let on = bots::on(params)?;
            match (
                days,
                projects.is_empty() && on.is_empty() && max_open.is_none(),
            ) {
                (_, true) => WorkItemChange::Allow { days },
                (Some(days), false) => WorkItemChange::AllowIn {
                    days,
                    projects,
                    on,
                    max_open,
                },
                (None, false) => return Err(invalid("say for how many days that is allowed")),
            }
        }
        _ if params["no_goal"] == true => {
            let with = [
                "depends_on",
                "not_depends_on",
                "uses",
                "not_uses",
                "goal_id",
                "max_open",
                "max_drafts",
                "budget",
                "share_results",
            ];
            let given = |name: &&str| match &params[*name] {
                Value::Null => false,
                Value::Array(all) => !all.is_empty(),
                _ => true,
            };
            if with.iter().any(given) {
                return Err(invalid("no_goal goes with no other change"));
            }
            WorkItemChange::Alone
        }
        _ => WorkItemChange::Update {
            depends_on: items(params, "depends_on")?,
            not_depends_on: items(params, "not_depends_on")?,
            uses: results(params, "uses")?,
            not_uses: results(params, "not_uses")?,
            goal_id: item(params, "goal_id")?,
            max_open: limit("max_open")?,
            max_drafts: limit("max_drafts")?,
            budget: budget(params)?,
            share_results: params["share_results"].as_bool(),
        },
    };
    let moves = match &change {
        WorkItemChange::Promote | WorkItemChange::Alone => true,
        WorkItemChange::Update { goal_id, .. } => goal_id.is_some(),
        _ => false,
    };
    if moves {
        sees_all(shared).await?;
    }
    let change = match (moves, params["seen"].as_str()) {
        (true, Some(seen)) => WorkItemChange::Confirmed {
            seen: seen.to_owned(),
            change: Box::new(change),
        },
        // Only to look at. Nothing is changed by that.
        (true, None) => {
            let plan = shared.store.would_bring(id, change).await?;
            let mut names = serde_json::Map::new();
            for one in &plan.work {
                for bot in [&one.now.bot_id, &one.then.bot_id].into_iter().flatten() {
                    if !names.contains_key(bot) {
                        names.insert(bot.clone(), json!(bots::one(shared, bot).await?.slug));
                    }
                }
            }
            let mut plan = json!(plan);
            plan["bots"] = Value::Object(names);
            return Ok(plan);
        }
        _ => change,
    };
    let store = &shared.store;
    // A suggestion is only that until somebody approves it, and then it is carried out.
    let suggested = matches!(change, WorkItemChange::Approve)
        && (store.work_items(Some(id)).await?.first()).is_some_and(|t| t.proposed);
    let stuck = match (&change, params["version"].as_str()) {
        (WorkItemChange::Approve | WorkItemChange::Complete, Some(seen))
            if seen.len() < super::feed::SEEN =>
        {
            return Err(invalid(
                "that is too little of the version to tell it from another",
            ));
        }
        (WorkItemChange::Approve | WorkItemChange::Complete, Some(seen)) => {
            store.answer_task(None, &key, id, &change, seen).await?
        }
        _ => (store.change_work_item(&StoreCaller::Host, &key, id, &change)).await?,
    };
    let mut done = changed(shared, id, &change, suggested, stuck).await?;
    if cut {
        done["redacted"] = json!(true);
    }
    Ok(done)
}

/// Wait no longer for what a Bot was to look at.
pub(super) async fn unwatch(
    shared: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("a change needs an idempotency key"))?;
    let duty = params["duty_id"].as_str().unwrap_or_default();
    let work = (shared.store.unwatch(&StoreCaller::Host, &key, duty)).await?;
    shared.alarm.notify_one();
    Ok(json!({ "duty_id": duty, "work_item_id": work, "state": "cancelled" }))
}

/// Stop what still runs of a Task that is being cancelled. Returns the turns not seen to end.
pub(super) async fn stop(shared: &Shared, id: WorkItemId) -> Result<Vec<Value>, SeiError> {
    cancel::tree(&shared.store, id, cancel::LIMIT, |session| {
        // Accepted a moment ago, it is not live yet and is told the next time.
        if let Some(turn) = shared.live.lock().unwrap().get(&session) {
            turn.stop();
        }
    })
    .await
}

/// What follows from a decision that is stored: `suggested` work starts, other work stops.
pub(super) async fn changed(
    shared: &Arc<Shared>,
    id: WorkItemId,
    change: &WorkItemChange,
    suggested: bool,
    stuck: Vec<sei_types::store::MutualWait>,
) -> Result<Value, SeiError> {
    let running = match change {
        WorkItemChange::Cancel => stop(shared, id).await?,
        _ => Vec::new(),
    };
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    let mut done = json!({ "work_item_id": id, "stuck": stuck });
    if !running.is_empty() {
        done["unconfirmed"] = json!(running);
    }
    // A Goal only groups work, so nothing of it starts.
    if suggested
        && (shared.store.work_items(Some(id)).await?.first()).is_some_and(|one| one.kind == "task")
    {
        done["run"] = bots::start(shared, id).await;
    }
    Ok(done)
}

pub(super) async fn board(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let only = item(params, "work_item_id")?;
    let mut all = shared.store.work_items(only).await?;
    if let Some(event) = params["event_id"].as_str() {
        let event = event.parse();
        let event = event.map_err(|_| invalid("event_id is the full ID of a message"))?;
        let from = shared.store.work_from(event).await?;
        all.retain(|one| from.contains(&one.id));
    }
    let cards = shared.store.cards(None).await?;
    let shown = all.iter().map(|one| {
        let mut shown = json!(one);
        if one.kind == "task" {
            shown["group"] = group(one, &cards);
        }
        shown
    });
    Ok(json!(shown.collect::<Vec<_>>()))
}

/// Where a Task stands in the overview of its project, and why there.
fn group(task: &WorkItemView, cards: &[sei_types::store::FeedCard]) -> Value {
    let is = |name: &str, why: Option<&str>| json!({ "name": name, "why": why });
    let its: Vec<_> = cards
        .iter()
        .filter(|card| card.needs_you && card.work_item_id.as_ref() == Some(&task.id))
        .collect();
    let review = |card: &&&sei_types::store::FeedCard| {
        card.kind == "review" || card.kind == "pull" && card.details["is"] == "ready"
    };
    if !its.is_empty() {
        // What holds work up comes before what only waits to be looked at.
        let all = its.iter().filter(review).count() == its.len();
        return is("needs_you", Some(if all { "review" } else { "decision" }));
    }
    let open = |pull: &&sei_types::store::PullView| matches!(pull.state.as_str(), "open" | "draft");
    let last = task.runs.first().filter(|run| run.outcome.is_none());
    if let Some(run) = last {
        let phase = run.steps.last().map(|step| step.phase.as_str());
        return match phase {
            Some("sleeping") => is("waiting", Some("limit")),
            _ => is("working", None),
        };
    }
    if task.pulls.iter().filter(open).any(|pull| pull.landing) {
        return is("waiting", Some("landing"));
    }
    if task.lifecycle != "open" {
        return match task.pulls.iter().any(|pull| open(&pull)) {
            true => is("idle", Some("pull_request")),
            false => is("settled", None),
        };
    }
    let later = (task.schedule.as_ref()).is_some_and(|schedule| schedule.next_run_at.is_some());
    match () {
        () if later => is("waiting", Some("time")),
        () if task.held_back.is_some() => is("waiting", task.held_back.as_deref()),
        () if task.runs.is_empty() => is("waiting", Some("start")),
        () => is("idle", None),
    }
}

/// Whether the Session of a Task goes on with its pull requests by itself.
pub(super) async fn follow(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let id = item(params, "work_item_id")?.ok_or_else(|| invalid("a full Task ID is required"))?;
    let on = params["on"].as_bool();
    let on = on.ok_or_else(|| invalid("it is either on or off"))?;
    sei_store::PullStore::follow_pull(&shared.store, id, on).await?;
    shared.alarm.notify_one();
    Ok(json!({ "work_item_id": id, "follows": on }))
}

pub(super) async fn goals(shared: &Shared) -> Result<Value, SeiError> {
    Ok(json!(shared.store.goals().await?))
}

/// Accept another attempt of a run that failed, with all that it was admitted with.
pub(super) async fn accept_retry(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<(Value, Option<Launch>), SeiError> {
    let id = params["run_id"].as_str().unwrap_or_default();
    // shortcut: reads every Task, as `sei run show` does, until there is a lookup by run.
    for mut task in shared.store.work_items(None).await? {
        let Some(run) = task.runs.iter().position(|run| run.run_id == id) else {
            continue;
        };
        let run = task.runs.swap_remove(run);
        let (verify, choice) = (&run.definition["verify"], &run.definition["choice"]);
        task.verify = Some(verify.clone()).filter(|verify| !verify.is_null());
        let names = match &params["pass_env"] {
            Value::Null => &run.definition["pass_env"],
            names => names,
        };
        let asked = json!({ "harness": choice["provider"], "model": choice["model"],
            "effort": choice["effort"], "pass_env": names, "background": params["background"],
            "interactive": params["interactive"] });
        return accept(shared, &asked, key, task, Some(run.run_id), None, false).await;
    }
    Err(invalid("there is no such run"))
}

/// Try a run again as the answer to its card, without a client that waits for it.
pub(super) async fn retry(
    shared: &Arc<Shared>,
    run: Value,
    key: String,
) -> Result<Value, SeiError> {
    bots::serving(shared)?;
    let asked = json!({ "run_id": run, "background": true });
    let (result, launch) = accept_retry(shared, &asked, Some(key)).await?;
    bots::go(shared, launch);
    Ok(result)
}

/// Accept one run of a Task, in the Session that every run of it uses.
pub(super) async fn accept_run(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
    for_lead: bool,
) -> Result<(Value, Option<Launch>), SeiError> {
    let task_id = item(params, "work_item_id")?.ok_or_else(|| invalid("a Task ID is required"))?;
    let found = shared.store.work_items(Some(task_id)).await?;
    let task: WorkItemView = (found.into_iter().next()).ok_or_else(|| invalid("no such Task"))?;
    accept(shared, params, key, task, None, None, for_lead).await
}

pub(super) async fn accept(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
    task: WorkItemView,
    retry: Option<String>,
    scheduled_at: Option<String>,
    for_lead: bool,
) -> Result<(Value, Option<Launch>), SeiError> {
    let key = key.ok_or_else(|| invalid("a run needs an idempotency key"))?;
    let task_id: WorkItemId = task.id.parse().map_err(internal)?;
    let project = task.project_id.ok_or_else(|| invalid("no such Task"))?;
    let wanted = (params["workspace_id"].as_str())
        .map(|_| workspace_id(params))
        .transpose()?;
    // All candidates of a race begin at the same commit, whatever became of the branch since.
    let seat = sei_store::RaceStore::seat(&shared.store, task_id).await?;
    if seat.is_some() && !(params["on"].is_null() && params["workspace_id"].is_null()) {
        return Err(invalid(
            "a candidate of a race works in a checkout of its own, from where the race began",
        ));
    }
    if task.way.is_some() {
        crate::ways::alone(params)?;
        if !(params["on"].is_null() && params["workspace_id"].is_null()) {
            return Err(invalid(
                "a Task that only looks into something has a place of its own, from the commit that \
                 the project is at",
            ));
        }
    }
    let (ready, choice) = match task.session_id {
        Some(session) => {
            let summary = resolve(&shared.store, &session.to_string()).await?;
            if wanted.is_some() && wanted != summary.workspace_id {
                return Err(invalid("a Task stays in the workspace of its first run"));
            }
            if !params["on"].is_null() {
                return Err(invalid(
                    "a Task goes on from what its first run started with",
                ));
            }
            let choice = asked(params, &summary)?;
            let ready = continuation(shared, summary, choice.clone(), params).await?;
            (ready, choice)
        }
        None if task.way == Some(Way::Reads) => {
            let choice = match (&task.worker, params["harness"].as_str()) {
                (Some(named), None) => named.choice.clone(),
                _ => picks(shared, project, params).await?,
            };
            crate::ways::reader(&choice.provider)?;
            let repo = only(shared, project, &task.repositories).await?;
            let repo = repo.ok_or_else(|| invalid("it reads one repository"))?;
            let commit = begins(shared, &repo, task_id).await?;
            let at = shared.path.join("reading").join(&task.id);
            let once = format!("reads/{}", task.id);
            let workspace = folder(shared, project, at, once, &task.title).await?;
            let ready = reads(shared, project, &workspace, choice.clone(), (commit, repo)).await?;
            (ready, Some(choice))
        }
        None => {
            // Nobody else does it in the place of who was named.
            let choice = match &task.worker {
                Some(named) if params["harness"].is_null() => named.choice.clone(),
                _ => picks(shared, project, params).await?,
            };
            let choice = seat.as_ref().map_or(choice, |seat| seat.choice.clone());
            let repo = only(shared, project, &task.repositories).await?;
            let begins = match (task.way, &repo) {
                (Some(_), Some(repo)) => Some(begins(shared, repo, task_id).await?),
                _ => None,
            };
            let (requested, redactor) = approved_env(shared, project, params).await?;
            let existing = match wanted.or(task.workspace_id) {
                Some(id) => Some(shared.store.workspace(id).await?),
                None => None,
            };
            let early = match item(params, "on")? {
                Some(_) if existing.is_some() => {
                    return Err(invalid(
                        "a workspace has its own code; leave out one of the two",
                    ));
                }
                Some(on) => {
                    let repo = repo.as_deref().ok_or_else(|| {
                        invalid("a Task in several repositories starts from what is delivered")
                    })?;
                    Some(deliveries::early(shared, on, project, repo).await?)
                }
                None => None,
            };
            let early = early.or(seat.as_ref().map(|s| (s.start.clone(), s.sandbox)));
            let early = early.or(begins.clone().map(|commit| (commit, true)));
            let sandbox =
                params["sandbox"] == true || early.as_ref().is_some_and(|(_, sandbox)| *sandbox);
            let sandboxed = existing.as_ref().map_or(sandbox, sandboxed);
            if task.outside && !sandboxed {
                return Err(invalid(
                    "somebody outside wrote a part of this Task, so it runs only in a sandbox: \
                     approve it with `sei feed answer`, or name one with `--workspace`",
                ));
            }
            if seat.as_ref().is_some_and(|seat| seat.alone) && !sandboxed {
                return Err(invalid(
                    "a candidate works in a sandbox until one is picked, so that it knows nothing of \
                     the others; leave out `--workspace`",
                ));
            }
            let (program, instructions) =
                prepare(shared, project, &choice.provider, sandboxed, params).await?;
            let workspace = match existing {
                Some(workspace) => workspace,
                None => {
                    let base = early.map(|(commit, _)| commit);
                    let at = &task.repositories;
                    own_checkout(shared, project, at, (sandbox, base), &task.title, &key).await?
                }
            };
            if workspace.project_id != project {
                return Err(invalid(
                    "that workspace is of another project than the Task",
                ));
            }
            let place = Place {
                project: Some(project),
                checkout: Some(workspace.checkout_id),
                cwd: workspace.root_path,
                requested,
                choice: choice.clone(),
                program,
                instructions,
                told: None,
                allow: Vec::new(),
                reads: None,
                repo: None,
            };
            let workspace = Some(workspace.workspace_id);
            let ready = Ready {
                place,
                redactor,
                workspace,
            };
            (ready, Some(choice))
        }
    };
    if (task.inputs.iter()).any(|input| input.result.starts_with("fil_")) {
        crate::library::opener(&ready.place.choice.provider)?;
    }
    let Ready {
        place,
        redactor,
        workspace,
    } = ready;
    let hold = shared.begin(&place)?;
    let check = task.verify.unwrap_or_default();
    let check = json!({ "verify": check["command"], "repair_attempts": check["repair_attempts"] });
    let gate = match seat {
        Some(seat) => (seat.check).and_then(|check| Gate::of_race(check, seat.repairs, &redactor)),
        None => Gate::requested(&check, &place.cwd, &redactor).await?,
    };
    let fresh_context = match &params["fresh_context"] {
        Value::Null => None,
        why => Some(
            (why.as_str().map(|why| clean_prompt(why, &redactor)))
                .filter(|why| !why.is_empty())
                .ok_or_else(|| invalid("say why the model starts over"))?,
        ),
    };
    let reviewed = params["reviewed"] == true;
    let mut asked = json!({ "harness": params["harness"], "model": params["model"],
        "workspace_id": params["workspace_id"], "on": params["on"], "pass_env": place.requested, "run_id": retry,
        "fresh_context": fresh_context, "reviewed": reviewed });
    // Added only when asked for, so older receipts keep their digest.
    if !params["effort"].is_null() {
        asked["effort"] = params["effort"].clone();
    }
    if !params["pull"].is_null() {
        asked["pull"] = params["pull"].clone();
    }
    let request = RunRequest {
        idempotency_key: key,
        request: asked,
        task_id,
        revision: task.revision,
        workspace_id: workspace,
        choice,
        fresh_context,
        reviewed,
        retry,
        batch: None,
        for_lead,
        scheduled_at,
        launch: launch(&place, &gate),
    };
    let started = shared.store.run_task(&StoreCaller::Host, &request).await?;
    let session = started.session;
    let result = json!({ "run": { "run_id": started.run_id }, "work_item_id": task_id,
        "session": session, "workspace_id": workspace, "harness": place.choice.provider });
    let launch = session.fresh.then_some(Launch {
        session,
        prompt: started.prompt,
        hold,
        gate,
        place,
        joined: None,
    });
    Ok((result, launch))
}

/// The commit that the next run of a Task begins at which only looks into something.
async fn begins(shared: &Shared, repo: &str, id: WorkItemId) -> Result<String, SeiError> {
    use sei_types::store::StartsFrom;
    let given = match shared.store.starts_from(id).await? {
        Some(StartsFrom::Commit(commit)) => Some(commit),
        Some(StartsFrom::Work(by, of)) => Some(deliveries::as_left(shared, by, *of, repo).await?),
        None => None,
    };
    if let Some(commit) = given {
        return shared.store.begins_at(id, &commit).await;
    }
    let root = std::path::PathBuf::from(repo);
    let head = race::disk(move || {
        sei_worker::delivery::commit_at(&root, "HEAD")?
            .ok_or_else(|| std::io::Error::other("the project has no commit to look at yet"))
    });
    shared.store.begins_at(id, &head.await?).await
}

/// The empty folder `at`, for what has no files to begin with.
pub(super) async fn folder(
    shared: &Shared,
    project: ProjectId,
    at: std::path::PathBuf,
    once: String,
    title: &str,
) -> Result<sei_types::store::WorkspaceView, SeiError> {
    let asked = sei_types::store::WorkspaceCreate {
        idempotency_key: once,
        project_id: project,
        title: title.into(),
        kind: CheckoutKind::Directory,
        root_path: at.to_string_lossy().into_owned(),
        branch: None,
        base_ref: None,
        managed: false,
        repos: None,
    };
    use sei_store::WorkspaceStore;
    (shared.store.create_workspace(&StoreCaller::Host, &asked)).await
}

/// What a later step, or a later daemon, needs to go on with a run. Names of variables, never
/// their values.
#[derive(serde::Deserialize)]
struct Left {
    place: Place,
    gate: Option<Gate>,
}

fn launch(place: &Place, gate: &Option<Gate>) -> Value {
    let mut launch = json!({ "place": place, "gate": gate });
    // An approval is for the one turn that follows it.
    launch["place"]["allow"] = json!([]);
    launch
}

/// Go on once somebody approves what the turn asked for. That turn may do exactly this, once.
pub(super) fn hold(
    outcome: Option<&Value>,
    place: &Place,
    gate: &Option<Gate>,
) -> Option<NextStep> {
    let asked = outcome?["approvable"].clone();
    let asked: Vec<sei_types::store::Asked> = serde_json::from_value(asked).ok()?;
    if asked.is_empty() {
        return None;
    }
    let mut launch = launch(place, gate);
    if asked[0].tool == QUESTION {
        let what: Vec<_> = asked.iter().map(|a| a.what.as_str()).collect();
        return Some(NextStep {
            // The answer comes after it, as what the user adds. The thread may be a new one.
            prompt: format!(
                "You were stopped because you asked the user to {}. The user has answered. Go on \
                 with the task.",
                what.join("; ")
            ),
            launch,
            when: When::Approved(asked),
        });
    }
    launch["place"]["allow"] = json!(asked.iter().map(|a| &a.sha256).collect::<Vec<_>>());
    Some(NextStep {
        prompt: "The user has approved what you asked for when you were stopped: exactly that, \
                 once. Nothing of it was done yet. If it is still needed, do it in the same way \
                 as you asked, and go on with the task."
            .into(),
        launch,
        when: When::Approved(asked),
    })
}

pub(super) async fn gates(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let only = (!params["gate_id"].is_null()).then(|| gate_id(params));
    let open = params["pending"] == true;
    Ok(json!(shared.store.gates(only.transpose()?, open).await?))
}

fn gate_id(params: &Value) -> Result<sei_types::id::GateId, SeiError> {
    let id = params["gate_id"].as_str().and_then(|id| id.parse().ok());
    id.ok_or_else(|| invalid("a full gate ID is required"))
}

pub(super) async fn answer(
    shared: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let gate_id = gate_id(params)?;
    let (approve, choice) = match params["answer"].as_str() {
        Some("approve") => (true, None),
        Some("deny") => (false, None),
        // Between two Goals. The store knows whether the gate asks that.
        Some(goal) if goal == "both" || goal.parse::<WorkItemId>().is_ok() => {
            (true, Some(goal.to_owned()))
        }
        _ => return Err(invalid("answer is approve or deny")),
    };
    let mut answer = GateAnswer {
        // Without a key a second answer still finds the gate closed.
        idempotency_key: key.unwrap_or_else(|| ulid::Ulid::generate().to_string()),
        gate_id,
        approve,
        note: None,
        choice,
    };
    if let Some(note) = params["note"].as_str() {
        // Stored, and given to the model, as a prompt is: without the secrets known here.
        let found = shared.store.gates(Some(gate_id), false).await?;
        let session = found.first().and_then(|gate| gate.session_id);
        let session = session.ok_or_else(|| invalid("there is no such gate"))?;
        let summary = resolve(&shared.store, &session.to_string()).await?;
        let (_, redactor) = approved_env(shared, summary.project_id, &json!({})).await?;
        answer.note = Some(clean_prompt(note, &redactor)).filter(|note| !note.is_empty());
    }
    let caller = match shared.caller {
        Caller::Local(_) => StoreCaller::Host,
        Caller::Device(id) => {
            use sei_store::DeviceStore;
            let devices = shared.shared.store.devices().await?;
            let device = devices.into_iter().find(|device| device.id == id);
            let device = device
                .ok_or_else(|| error(ErrorCode::ScopeForbidden, "this device is not known here"))?;
            StoreCaller::Device {
                id,
                member_id: device.member_id,
            }
        }
    };
    // It checks by itself, in the same transaction, what a device may answer.
    let done = shared.shared.store.resolve_gate(&caller, &answer).await?;
    // Before this request is counted out, or nothing would keep the daemon up.
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    // Guidance or an input may have waited behind it.
    shared.queues.send_replace(());
    let mut told = json!(done);
    let mut running = Vec::new();
    for task in done.cancelled {
        running.extend(stop(shared, task).await?);
    }
    if !running.is_empty() {
        told["unconfirmed"] = json!(running);
    }
    Ok(told)
}

/// Go on when a limit of the account is over, or at once if another account can.
pub(super) fn rest(limit: AtLimit, place: &Place, gate: &Option<Gate>) -> Option<NextStep> {
    let when = match limit {
        AtLimit { other: true, .. } => When::Now,
        AtLimit { until, .. } => When::At(jiff::Timestamp::from_second(until?).ok()?.to_string()),
    };
    Some(NextStep {
        prompt: "The usage limit that stopped you is over. Go on where you left off.".into(),
        launch: launch(place, gate),
        when,
    })
}

/// Try once more what a machine did not get done before it was lost.
pub(super) fn again(place: &Place, gate: &Option<Gate>) -> NextStep {
    NextStep {
        prompt: "The machine you worked on was lost before your last turn ended, and what changed \
                 there since that began is not here. See what is there now, and go on with the task."
            .into(),
        launch: launch(place, gate),
        when: When::Now,
    }
}

/// Give the failed check's output back.
pub(super) fn repair(place: &Place, gate: &Option<Gate>) -> Option<NextStep> {
    let (_, prompt) = gate.as_ref()?.repair()?;
    Some(NextStep {
        prompt,
        launch: launch(place, gate),
        when: When::Now,
    })
}

/// Open the turn of the run's next step. The project's approvals are read again, so one withdrawn
/// since the last turn stops it.
pub(super) async fn next_step(
    shared: &Shared,
    session: &DelegatedSession,
    place: &Place,
) -> Result<(DelegatedSession, String), String> {
    let asked = json!({ "pass_env": place.requested });
    let approved = approved_env(shared, place.project, &asked).await;
    approved.map_err(|e| e.message)?;
    let opened = shared.store.open_step(session.session_id.agent()).await;
    opened.map_err(|e| e.message)
}

/// End the run at a step that is not carried out.
pub(super) async fn drop_step(
    shared: &Shared,
    session: &DelegatedSession,
    cancelled: bool,
    why: &str,
) -> Option<RunState> {
    let dropped = (shared
        .store
        .drop_step(session.session_id.agent(), cancelled, why))
    .await;
    // One that is still open is taken up by the next daemon.
    dropped.unwrap_or_else(|e| {
        crate::log!("sei: a run was not closed: {}", e.message);
        None
    })
}

/// The steps that an earlier daemon never got to or that came due since, and how many
/// milliseconds the next one still rests.
pub(super) async fn left(store: &StorePool) -> Result<(Vec<DueStep>, Option<i64>), SeiError> {
    Ok((store.due_steps(true).await?, store.next_wake().await?))
}

/// A clock that stands still while the machine sleeps. `Instant` does so too, except on Windows.
fn awake() -> Option<Duration> {
    #[cfg(windows)]
    return active_time::active_time().ok();
    #[cfg(not(windows))]
    {
        static SINCE: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        Some(SINCE.elapsed())
    }
}

/// How long a machine that slept has to be up before a Bot looks at anything by itself.
// shortcut: a guess; measure how long short wakes last before it is changed.
const SETTLE: Duration = Duration::from_secs(30);

/// Whether nobody is at a Mac that is only up for a moment, to fetch mail or keep a connection. It
/// sleeps again soon, whatever runs then.
async fn dozes() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let mut ask = tokio::process::Command::new("/usr/bin/pmset");
    ask.args(["-g", "systemstate"]).kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(2), ask.output()).await {
        Ok(Ok(said)) => without_screen(&String::from_utf8_lossy(&said.stdout)),
        // Unknown must not keep a Bot from its work for good.
        _ => false,
    }
}

/// A Mac that is fully up can draw, also while its screen is off.
fn without_screen(said: &str) -> bool {
    let can = said
        .lines()
        .find_map(|line| line.split_once("Current System Capabilities are:"));
    can.is_some_and(|(_, can)| !can.split_whitespace().any(|one| one == "Graphics"))
}

/// How long the machine slept in `wall`, of which it was `awake` for so long, or its clock was set
/// forward. A timer that is only late is no sleep, and without an answer nothing is taken for one.
fn asleep(wall: Duration, awake: Option<Duration>) -> Duration {
    let over = awake.map(|awake| wall.saturating_sub(awake));
    (over.filter(|over| *over > Duration::from_secs(4))).unwrap_or_default()
}

/// A moment on both clocks.
pub(super) fn moment() -> (SystemTime, Option<Duration>) {
    (SystemTime::now(), awake())
}

/// How long the machine slept since then.
pub(super) fn slept_since(from: (SystemTime, Option<Duration>)) -> Duration {
    let ran = awake()
        .zip(from.1)
        .and_then(|(now, then)| now.checked_sub(then));
    asleep(from.0.elapsed().unwrap_or_default(), ran)
}

/// Start what an earlier daemon `left`, then each step that rests when its time has come. However
/// many rest, there is one timer, and nothing about them is kept here.
pub(super) async fn wake(shared: Arc<Shared>, mut left: Vec<DueStep>) {
    let up = {
        let life = shared.life.lock().unwrap();
        life.resting || life.resident
    };
    if !up {
        shared.alarm.notified().await;
    }
    let mut slept = Duration::ZERO;
    // Until when it is not known whether the machine stays up.
    let mut up: Option<SystemTime> = None;
    loop {
        let serving = shared.held.is_none() && shared.life.lock().unwrap().phase == Phase::Serving;
        let (next, tidy) = match serving {
            // The end of a drain says so.
            false => (None, None),
            true => {
                // Cleared before it is read, so that a run that comes to rest meanwhile counts.
                // Until then this look keeps the daemon up.
                shared.update(|life| {
                    life.turns += 1;
                    life.resting = false;
                });
                let looked = async {
                    // Before anything is found overdue that nobody could follow up on.
                    if !slept.is_zero() {
                        shared.store.slept(slept).await?;
                        slept = Duration::ZERO;
                    }
                    if up.is_some_and(|up| up <= SystemTime::now()) && !dozes().await {
                        up = None;
                    }
                    due(&shared, std::mem::take(&mut left), up.is_none()).await
                };
                let (next, tidy) = match looked.await {
                    Ok(next) => next,
                    Err(e) => {
                        crate::log!("sei: what is due was not read: {}", e.message);
                        (Some(sei_worker::session::SWEEP), None)
                    }
                };
                shared.update(|life| {
                    life.turns -= 1;
                    life.resting |= next.is_some();
                });
                (next, tidy)
            }
        };
        let until = next.into_iter().chain(tidy).min();
        let until = until.map(|next| SystemTime::now() + next);
        // Timers stand still while the machine sleeps, so the clock is looked at now and then.
        loop {
            let rest = until.map(|until| until.duration_since(SystemTime::now()));
            let sleep = match rest {
                Some(Err(_)) => break,
                Some(Ok(rest)) => rest.min(sei_worker::session::SWEEP),
                None => Duration::MAX,
            };
            let from = moment();
            let alarmed = tokio::select! {
                () = tokio::time::sleep(sleep) => false,
                () = shared.alarm.notified() => true,
            };
            let rested = slept_since(from);
            if !rested.is_zero() {
                up = Some(SystemTime::now() + SETTLE);
            }
            slept += rested;
            if alarmed {
                break;
            }
        }
    }
}

/// Start what was `left` and what is due, and say how long the next one rests, and how long what a
/// daemon does not stay up for.
async fn due(
    shared: &Arc<Shared>,
    left: Vec<DueStep>,
    steady: bool,
) -> Result<(Option<Duration>, Option<Duration>), SeiError> {
    let due = shared.store.due_steps(false).await;
    for step in left.into_iter().chain(due.iter().flatten().cloned()) {
        shared.update(|life| life.turns += 1);
        let own = shared.clone();
        shared.turns.lock().unwrap().spawn(async move {
            let session = step.session_id;
            if let Err(e) = go_on(&own, step).await {
                match own
                    .store
                    .drop_step(session.agent(), false, &e.message)
                    .await
                {
                    Ok(_) => crate::log!("sei: the run of {session} did not go on: {}", e.message),
                    Err(e) => crate::log!("sei: a run was not closed: {}", e.message),
                }
            }
            own.update(|life| life.turns -= 1);
        });
    }
    due?;
    scheduled(shared).await?;
    leads(shared, steady).await?;
    if steady {
        checks::look(shared).await?;
    }
    race::look(shared).await?;
    review::look(shared).await?;
    super::pulls::look(shared).await?;
    flows::look(shared).await?;
    requests::look(shared).await?;
    attention::guess(shared).await?;
    if !steady {
        return Ok((Some(SETTLE), None));
    }
    let tidy = memory::look(shared).await?;
    let more = sei_types::store::OutcomeStore::say_outcomes(&shared.store).await?;
    let tidy = tidy.into_iter().chain(more).min();
    let next = shared.store.next_wake().await?;
    let next = next.map(|ms| Duration::from_millis(ms.max(0) as u64));
    Ok((next, tidy))
}

/// Start each Task whose time has come. One that cannot run now does not get it later: its next
/// time does.
async fn scheduled(shared: &Arc<Shared>) -> Result<(), SeiError> {
    let most = shared.feed.most();
    for next in shared.store.due_schedules(most).await? {
        if next.run["bot"] == true {
            match bots::try_start(shared, next.task_id, false).await {
                Ok(_) => {}
                Err(e) if put_off(&e) => {}
                Err(e) => shared.store.skip_schedule(&next, &e.message).await?,
            }
            continue;
        }
        let mut asked = next.run.clone();
        asked["background"] = json!(true);
        let key = Some(format!("schedule/{}/{}", next.task_id, next.at));
        let task = shared.store.work_items(Some(next.task_id)).await?.pop();
        let Some(task) = task else { continue };
        match accept(
            shared,
            &asked,
            key,
            task,
            None,
            Some(next.at.clone()),
            false,
        )
        .await
        {
            Ok((_, launch)) => bots::go(shared, launch),
            // The next daemon does it.
            Err(e) if put_off(&e) => {}
            Err(e) => shared.store.skip_schedule(&next, &e.message).await?,
        }
    }
    Ok(())
}

/// When a Task runs by itself, from what a client asked for.
pub(super) async fn schedule(
    shared: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    use sei_types::store::{Schedule, Timing};
    let key = key.ok_or_else(|| invalid("a change needs an idempotency key"))?;
    let id = item(params, "work_item_id")?.ok_or_else(|| invalid("a full Task ID is required"))?;
    let task = shared.store.work_items(Some(id)).await?.pop();
    let task = task.ok_or_else(|| invalid("no such Task"))?;
    let zone = params["zone"].as_str().unwrap_or(&shared.derived.zone);
    let given = |name: &str| params[name].as_str().map(str::trim);
    let when = match (given("cron"), given("every"), given("at")) {
        (None, None, None) if params["off"] == true => None,
        (None, None, None) if given("on").is_some() => {
            let list = |name: &str| serde_json::from_value(params[name].clone());
            let matches = serde_json::from_value(params["matches"].clone());
            Some(Timing::Event {
                channel: given("on").unwrap_or_default().into(),
                kinds: list("events").map_err(|_| invalid("events lists kinds of events"))?,
                matches: matches.map_err(|_| invalid("matches has a text for each path"))?,
            })
        }
        (Some(expr), None, None) => Some(Timing::Cron {
            expr: expr.into(),
            zone: zone.into(),
        }),
        (None, Some(every), None) => {
            let every: Option<jiff::SignedDuration> = every.parse().ok();
            let seconds = every.and_then(|every| u32::try_from(every.as_secs()).ok());
            Some(Timing::Every {
                seconds: seconds.ok_or_else(|| invalid("say how often as `30m` or `12h`"))?,
            })
        }
        (None, None, Some(at)) => {
            let local = || at.parse::<jiff::civil::DateTime>().ok()?.in_tz(zone).ok();
            let at = (at.parse::<jiff::Timestamp>().ok())
                .or_else(|| local().map(|at| at.timestamp()))
                .ok_or_else(|| invalid("say when as `2026-12-24T21:00`"))?;
            Some(Timing::Once { at: at.to_string() })
        }
        _ => return Err(invalid("say one of cron, every, at, on or off")),
    };
    let to = match when {
        None => None,
        Some(when) => {
            let run = json!({ "workspace_id": params["workspace_id"], "harness": params["harness"],
                "model": params["model"], "effort": params["effort"], "pass_env": params["pass_env"],
                "background": true });
            let project = task
                .project_id
                .ok_or_else(|| invalid("a Goal does not run itself"))?;
            // What would refuse every run is said now. It is all checked again for each of them.
            approved_env(shared, project, &run).await?;
            if task.session_id.is_none() && task.check.is_none() {
                let existing = match params["workspace_id"].as_str() {
                    Some(_) => Some(shared.store.workspace(workspace_id(params)?).await?),
                    None => None,
                };
                let sandboxed = existing.as_ref().is_some_and(sandboxed);
                let harness = params["harness"].as_str().unwrap_or("codex");
                model(params)?;
                prepare(shared, project, harness, sandboxed, &run).await?;
            }
            Some(Schedule { when, run })
        }
    };
    let change = WorkItemChange::Schedule(to);
    let stuck = (shared
        .store
        .change_work_item(&StoreCaller::Host, &key, id, &change))
    .await?;
    changed(shared, id, &change, false, stuck).await?;
    let task = shared.store.work_items(Some(id)).await?.pop();
    Ok(json!({ "work_item_id": id, "schedule": task.and_then(|task| task.schedule) }))
}

/// Start what a lead wants to go on, and wake each lead that something came back to.
async fn leads(shared: &Arc<Shared>, steady: bool) -> Result<(), SeiError> {
    for next in shared.store.to_go_on().await? {
        let asked = json!({ "work_item_id": next.work_item_id, "background": true });
        // After a crash in between, it is still the same run.
        let key = Some(format!("duty/{}", next.duty_id));
        let run = match accept_run(shared, &asked, key, true).await {
            Ok((accepted, launch)) => {
                bots::go(shared, launch);
                accepted["run"]["run_id"].as_str().map(str::to_owned)
            }
            // The next daemon does it.
            Err(e) if put_off(&e) => continue,
            Err(e) => {
                crate::log!("sei: {} did not go on: {}", next.work_item_id, e.message);
                None
            }
        };
        shared.store.went_on(&next.duty_id, run.as_deref()).await?;
    }
    if !steady {
        return Ok(());
    }
    beside::look(shared).await?;
    talk::look(shared).await?;
    upkeep::look(shared).await?;
    let mut woken: Vec<_> = (shared.store.wake_leads().await?.into_iter())
        .map(|wake| wake.lead)
        .collect();
    woken.sort();
    woken.dedup();
    for lead in woken {
        queue::pump(shared, lead);
    }
    Ok(())
}

/// Carry out a step without anybody waiting for it. All that a new turn is checked for is checked
/// again.
async fn go_on(shared: &Arc<Shared>, step: DueStep) -> Result<(), SeiError> {
    let Left { place, mut gate } = serde_json::from_value(step.launch).map_err(internal)?;
    let summary = resolve(&shared.store, &step.session_id.to_string()).await?;
    let asked = json!({ "pass_env": place.requested, "background": true });
    let mut ready = continuation(shared, summary, Some(place.choice), &asked).await?;
    ready.place.allow = place.allow;
    if let Some(gate) = &mut gate {
        gate.redactor = ready.redactor;
    }
    let hold = loop {
        match shared.begin(&ready.place) {
            Ok(hold) => break hold,
            // It stays due for the next daemon.
            Err(e) if put_off(&e) => return Ok(()),
            // A rollback is changing the code, which does not take long.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };
    let (session, prompt) = shared.store.open_step(step.session_id.agent()).await?;
    let turn = crate::live::Turn::new(
        session.session_id.agent(),
        session.physical_session_id,
        false,
    );
    let launch = Launch {
        session,
        prompt,
        hold,
        gate,
        place: ready.place,
        joined: None,
    };
    start_turn(shared, launch, turn);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{asleep, awake, without_screen};
    use std::time::Duration;

    #[test]
    fn a_mac_that_is_only_up_for_the_network_is_not_awake() {
        let said =
            |can: &str| format!("Current System Capabilities are: {can}\nCurrent Power State: 4\n");
        assert!(without_screen(&said("CPU Disk Network ")));
        assert!(!without_screen(&said("CPU Graphics Audio Network ")));
        // Another version of the tool says it differently.
        assert!(!without_screen("something else"));
    }

    #[test]
    fn a_timer_that_was_only_late_is_no_sleep() {
        let slept = |wall, awake: Option<u64>| {
            asleep(Duration::from_secs(wall), awake.map(Duration::from_secs)).as_secs()
        };
        // Late because the machine was busy, however long.
        for late in [62, 70, 600, 28_860] {
            assert_eq!(slept(late, Some(late)), 0, "{late}");
        }
        assert_eq!(slept(28_860, Some(60)), 28_800);
        // The clock was set back.
        assert_eq!(slept(0, Some(60)), 0);
        // This machine does not say how long it was awake.
        assert_eq!(slept(28_860, None), 0);
        // The real one goes on while the machine is awake.
        let from = awake().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let ran = awake().unwrap() - from;
        assert!((100..5000).contains(&ran.as_millis()), "{ran:?}");
    }
}
