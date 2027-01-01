//! Tasks, and the runs that carry them out one at a time in the Task's own Session.
use super::{
    Result, StoreError, StorePool, bots, branch, budget, deliveries, dispatch, duties, effects,
    estop, failures, feed, followup, forest, graph, handed, handoff, inputs, origins, patrols,
    project::{NOW, new_id},
    race, reach, review, routes, schedule, seal, session, steps, ways,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, EventId, GateId, PhysicalSessionId, WorkItemId, WorkspaceId},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, WorkItemKind},
    store::{
        AttemptView, CancelProgress, Delegated, DelegatedSession, Delegation, DispatchTask, DueRun,
        DueStep, GateAnswer, GateAnswered, GateView, GoalView, GoesOn, HandOver, LedTo, Most,
        Moving, MutualWait, NextStep, RunRequest, RunStarted, RunState, RunView, StartsFrom,
        StepView, StoreCaller, StoreResult, TaskStore, TurnSettlement, Way, WorkItemChange,
        WorkItemDraft, WorkItemView,
    },
};
use serde_json::{Value, json};
use std::num::NonZeroU64;

const CREATE: &str = "work_item.create";
const RUN: &str = "work_item.run_again";
const RETRY: &str = "run.retry";
const SUBMIT: &str = "work_item.submit";
/// How many Tasks from other programs may wait for an answer at once, whatever they call themselves.
const WAITING: i64 = 50;
/// What stands before the name of the program that submitted a Task `w`.
const TOOL: &str = "mcp:";
/// What stands before the name of the plugin that made a Task. As long as the one above.
pub(super) const PLUGIN: &str = "plg:";
pub(super) const SUBMITTED: &str =
    "(w.event_match_key LIKE 'mcp:%' OR w.event_match_key LIKE 'plg:%')";

/// A draft that another program on this machine asks for. What it was told once holds for good, so
/// it can always ask again: it never makes a second Task.
fn submit(tx: &Transaction<'_>, from: &str, new: &WorkItemDraft) -> Result<WorkItemId> {
    let long = |text: &Option<String>| text.as_ref().is_some_and(|text| text.len() > bots::TEXT);
    let (from, key) = (from.trim(), new.idempotency_key.trim());
    if !(1..=200).contains(&from.len()) || !(1..=200).contains(&key.len()) {
        return Err(StoreError::CannotRun(
            "a program that submits a Task has a name, and a key for each request, of 200 bytes at most",
        ));
    }
    if new.title.len() > bots::TITLE || long(&new.objective) || long(&new.done_when) {
        return Err(StoreError::CannotRun(
            "a title has 300 bytes at most, and the objective and done_when 32 KB each",
        ));
    }
    let from = format!("{TOOL}{from}");
    let asked = json!([new.project_id, new.title, new.objective, new.done_when]);
    let digest = canonical_content_sha256(&asked)?;
    let before: Option<(String, String)> = tx
        .query_row(
            "SELECT payload_sha256,response_json FROM rpc_idempotency_receipts
             WHERE kind='task_submit' AND caller_key=? AND idempotency_key=?",
            (&from, key),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((same, made)) = before {
        return match same == digest {
            true => Ok(serde_json::from_str(&made)?),
            false => Err(StoreError::KeyConflict),
        };
    }
    estop::refuse_new(tx, None)?;
    let waiting: i64 = tx.query_row(
        &format!("SELECT count(*) FROM work_items w WHERE {SUBMITTED} AND plan_status='draft' AND lifecycle='open'"),
        [],
        |r| r.get(0),
    )?;
    if waiting >= WAITING {
        return Err(StoreError::CannotRun(
            "too many Tasks from other programs wait for the user's answer already",
        ));
    }
    // Two programs may use the same key.
    let new = &WorkItemDraft {
        idempotency_key: format!("{from}:{key}"),
        ..new.clone()
    };
    let id = create(tx, &StoreCaller::Host, new)?;
    tx.execute(
        "UPDATE work_items SET event_match_key=? WHERE id=?",
        (&from, id.to_string()),
    )?;
    origins::instead(tx, &id.to_string(), "program", &from[TOOL.len()..])?;
    tx.execute(
        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json)
         VALUES('task_submit',?,?,?,?,'completed',?)",
        (&from, key, SUBMIT, &digest, serde_json::to_string(&id)?),
    )?;
    Ok(id)
}

pub(super) fn create(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    new: &WorkItemDraft,
) -> Result<WorkItemId> {
    let caller = session::caller_key(tx, caller)?;
    let goal = matches!(new.kind, WorkItemKind::Goal);
    if new.idempotency_key.trim().is_empty()
        || new.title.trim().is_empty()
        || (goal
            && ((new.ongoing && (new.verify.is_some() || !new.depends_on.is_empty()))
                || new.how != Default::default()))
        || (!goal && (new.from_task.is_some() || new.ongoing))
        || (new.copied_from.is_some() && (goal || new.check.is_some() || new.parent_id.is_some()))
        || (new.goes_on.is_some()
            && (goal
                || new.check.is_some()
                || new.parent_id.is_some()
                || new.copied_from.is_some()
                || new.how.way.is_some()))
    {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&serde_json::to_value(new)?)?;
    if let Some(json) = session::prior_receipt(tx, &caller, &new.idempotency_key, CREATE, &digest)?
    {
        return Ok(serde_json::from_str(&json)?);
    }
    let project = new.project_id.to_string();
    let coordinator: String = tx
        .query_row(
            "SELECT a.id FROM projects p JOIN agents a ON a.project_id=p.id AND a.bot_role='project_coordinator'
             WHERE p.id=? AND p.deleted_at IS NULL",
            [&project],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    let whole = new.parent_id.map(|id| id.to_string());
    let mut goal_id = new.goal_id.map(|id| id.to_string());
    if let Some(whole) = &whole {
        let (of, fits): (Option<String>, bool) = tx
            .query_row(
                "SELECT iif(kind='goal',id,goal_id),kind='goal' OR project_id=? FROM work_items WHERE id=? AND execution_mode<>'wake_bot'",
                (&project, whole),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .filter(|(_, fits)| *fits)
            .ok_or(StoreError::CannotRun("the parent is not a Goal, nor a Task of this project"))?;
        debug_assert!(fits);
        if goal_id.is_some() && goal_id != of {
            return Err(StoreError::CannotRun("a Task has the Goal of its parent"));
        }
        goal_id = of;
    }
    // What stands directly in a Goal, or alone, takes a place there and is approved for itself.
    let stands = new.check.is_none() && (whole.is_none() || whole == goal_id);
    if new.draft && !stands {
        return Err(StoreError::InvalidEvent);
    }
    let whole = whole.or(goal_id.clone().filter(|_| new.check.is_none()));
    if let Some(whole) = &whole {
        let cancelling = graph::cancelling("w.id");
        let alone = "a race has only the candidates it began with, and these cannot be split up";
        let mut reasons = vec![
            ("w.lifecycle<>'open'", "the parent is closed"),
            (cancelling.as_str(), graph::CANCELLING),
            (
                ways::IS,
                "a Task that only looks into something is not split up; make another one",
            ),
            (race::IS.0, alone),
            (race::UNPICKED.0, alone),
        ];
        let running = (
            graph::RUNNING.0,
            "the parent has a run under way, so it cannot be split up now",
        );
        match stands {
            true => {
                graph::open_goal(tx, whole)?;
                reasons = vec![running];
            }
            false => reasons.insert(0, running),
        }
        if let Some(why) = against(tx, whole, &reasons)? {
            return Err(StoreError::CannotRun(why));
        }
    }
    if let Some(goal) = &goal_id {
        if new.check.is_some() {
            graph::open_goal(tx, goal)?;
        }
        if new.draft {
            graph::has_place(tx, goal, true)?;
        }
    }
    // It is led by whoever leads what it is a part of, as long as they work in its project. A check
    // is no part of its Goal, and still that one's Bot looks.
    let above: Option<String> = match whole.as_ref().or(goal_id.as_ref()) {
        Some(whole) => tx.query_row(
            "SELECT owner_agent_id FROM work_items WHERE id=?",
            [whole],
            |r| r.get(0),
        )?,
        None => None,
    };
    let follows = match &above {
        Some(lead) => bots::allows(tx, lead, &project)?,
        None => false,
    };
    if new.check.is_some() && goal_id.is_some() && !follows {
        return Err(StoreError::CannotRun(patrols::ELSEWHERE));
    }
    // What somebody outside wrote stays that in a copy, and waits for a person again.
    let role: Option<String> = match new.copied_from {
        Some(from) => Some(
            tx.query_row(
                "SELECT origin_role FROM work_items WHERE id=? AND project_id=? AND kind='task' AND execution_mode<>'wake_bot'",
                (from.to_string(), &project),
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::CannotRun("only a Task of this project can be copied"))?,
        ),
        None => None,
    };
    let draft = new.draft || role.as_ref().is_some_and(|role| role != "owner");
    let id: WorkItemId = new_id("wrk_");
    if new.check.is_some()
        && (goal
            || goal_id.is_none()
            || new.parent_id.is_some()
            || !new.depends_on.is_empty()
            || new.draft
            || new.verify.is_some()
            || new.notify
            || new.budget.is_some())
    {
        return Err(StoreError::CannotRun(
            "a check belongs to a Goal and stands alone: it is no part of a Task, waits for none and delivers nothing",
        ));
    }
    tx.execute(
        &format!("INSERT INTO work_items(id,kind,parent_id,goal_id,origin_role,owner_agent_id,lead_named,project_id,title,objective_md,done_when_md,verifier_json,plan_status,review,notify_on_done,execution_mode,created_at,updated_at)
         VALUES(?,?,?,?,coalesce(?,'owner'),?,?,?,?,?,?,?,?,?,?,?,{NOW},{NOW})"),
        rusqlite::params![
            id.to_string(),
            if goal { "goal" } else { "task" },
            whole,
            goal_id,
            role,
            above.filter(|_| follows).unwrap_or(coordinator),
            !follows || whole.is_none(),
            project,
            new.title.trim(),
            new.objective,
            new.done_when,
            new.verify.as_ref().map(Value::to_string),
            if stands { "draft" } else { "ready" },
            goal || !new.no_review,
            new.notify,
            new.check.as_ref().map_or("deliver", |_| "wake_bot"),
        ],
    )?;
    let own = id.to_string();
    super::results::begin(tx, &own)?;
    if let Some(on) = &new.goes_on {
        followup::begin(tx, &own, &on.task.to_string(), goal_id.as_deref(), on)?;
    }
    let after = new.goes_on.as_ref().map(|on| on.task);
    match (new.parent_id.or(new.copied_from).or(new.from_task)).or(after) {
        Some(from) => {
            let from = from.to_string();
            origins::made_for(tx, &own, "work", Some(&from))?;
            origins::inherit(tx, &own, &from)?;
        }
        None => origins::made_for(tx, &own, "person", None)?,
    }
    if let Some(whole) = new.parent_id {
        inputs::inherit(tx, &own, &whole.to_string())?;
    }
    inputs::choose(tx, &own, &new.uses, inputs::By::Person)?;
    if new.independent_review {
        review::require(tx, &own)?;
    }
    if let Some(read) = &new.check {
        patrols::create(tx, &own, read)?;
    }
    for on in &new.depends_on {
        graph::depend(tx, &own, &on.to_string())?;
    }
    ways::set(tx, &own, &new.how, &project, None)?;
    if new.ongoing || new.copied_from.is_some() {
        let mut kept = super::race::load(tx, &own)?;
        kept.ongoing = new.ongoing;
        kept.copied_from = new.copied_from.map(|id| id.to_string());
        super::race::store(tx, &own, &kept)?;
    }
    if new.goes_on.is_some() {
        tx.execute(
            "UPDATE work_items SET work_refs_json=json_set(coalesce(work_refs_json,'{}'),'$.goes_on',1) WHERE id=?",
            [&own],
        )?;
    }
    if !stands {
        super::duties::split_up(tx, &own)?;
    } else if !draft {
        graph::approve(tx, &own)?;
    }
    if let Some(task) = new.from_task {
        // Out of something, or into it, is for a person to look at first.
        let apart = "w.parent_id IS NOT NULL OR w.goal_id IS NOT NULL";
        let task = task.to_string();
        if whole.is_some() || against(tx, &task, &[(apart, "")])?.is_some() {
            return Err(StoreError::CannotRun(
                "only a Task that stands alone gets a new Goal above it, and only one that stands alone too; make the Goal \
                 first, and then look at what `sei tasks update <task> --goal <goal>` would bring",
            ));
        }
        graph::link(tx, &task, &own)?;
    }
    if let Some(asked) = &new.budget {
        budget::set(tx, &own, asked)?;
    }
    session::receipt(tx, &caller, &new.idempotency_key, CREATE, &digest, &id)?;
    Ok(id)
}

/// A Task that may run now.
struct Runnable {
    revision: i64,
    title: String,
    objective: Option<String>,
    done_when: Option<String>,
    workspace: Option<String>,
    goal: Option<String>,
    /// The Bot in charge.
    owner: Option<String>,
    bound: Option<String>,
    reset_seq: i64,
    definition: Value,
    /// What it works from, as it is told.
    material: Option<String>,
    /// What other Tasks handed in for it, and what is missing.
    handed: Option<String>,
}

impl Runnable {
    fn prompt(&self) -> String {
        let mut text = self.title.clone();
        for part in [
            self.objective.clone(),
            (self.done_when.as_ref()).map(|done| format!("It is done when:\n{done}")),
            self.material.clone(),
            self.handed.clone(),
            schedule::tell(&self.definition["events"]),
        ]
        .into_iter()
        .flatten()
        {
            text.push_str("\n\n");
            text.push_str(&part);
        }
        text
    }
}

/// What a Task is asked for. Each needs all that the ones before it need.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
pub(super) enum Check {
    /// Its run does something outside of this machine.
    Act,
    /// Its run goes on after it waited for somebody.
    GoOn,
    /// A new run starts.
    Start,
}

/// The first of the reasons that holds for the item `w` with its Goal `g`.
pub(super) fn against(
    db: &Connection,
    id: &str,
    reasons: &[(&str, &'static str)],
) -> Result<Option<&'static str>> {
    let mut first = String::new();
    for (i, (holds, _)) in reasons.iter().enumerate() {
        first.push_str(&format!(" WHEN {holds} THEN {i}"));
    }
    let found: Option<Option<u16>> = db
        .query_row(
            &format!("SELECT CASE WHEN 0 THEN 0{first} END FROM work_items w LEFT JOIN work_items g ON g.id=w.goal_id WHERE w.id=?"),
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let found = found.ok_or(StoreError::CannotRun("there is no such Task"))?;
    Ok(found.map(|i| reasons[usize::from(i)].1))
}

/// Why the Task may not do this, if so.
pub(super) fn refused(tx: &Transaction<'_>, task: WorkItemId, check: Check) -> Result<()> {
    match hinders(tx, &task.to_string(), check)? {
        Some(why) => Err(StoreError::CannotRun(why)),
        None => Ok(()),
    }
}

pub(super) fn hinders(db: &Connection, id: &str, check: Check) -> Result<Option<&'static str>> {
    use Check::*;
    // The first that holds is why.
    let (not_ready, given_up, unmet) = (
        graph::not_ready("w.id"),
        graph::given_up("w.id"),
        graph::unmet("w.id"),
    );
    let cancelling = graph::cancelling("w.id");
    let no_place = graph::no_place();
    let (wrong, fallen) = (inputs::wrong("w"), inputs::fallen("w"));
    let (closed, asked) = (
        graph::above_is("p.lifecycle NOT IN ('open','completing')"),
        format!(
            "EXISTS({} SELECT 1 FROM up JOIN work_items p ON p.id=up.id JOIN gates q ON q.work_item_id=p.id
               WHERE (p.id=w.id OR p.kind='goal') AND q.status='pending' AND q.payload_json->>'$.duty_id' IS NULL)
             OR EXISTS(SELECT 1 FROM gates q WHERE q.status='pending' AND q.payload_json->>'$.duty_id' IS NULL AND q.agent_id=w.bound_agent_id)",
            graph::UP
        ),
    );
    let all: [(Check, &str, &'static str); 29] = [
        (
            Start,
            "w.kind='goal'",
            "a Goal groups work and does not run itself; add a Task to it, and run that",
        ),
        (
            Start,
            "w.execution_mode='wake_bot'",
            "a check has no runs; `sei tasks run` lets somebody look now",
        ),
        (Start, race::IS.0, race::IS.1),
        (Start, duties::PROMISE.0, duties::PROMISE.1),
        (GoOn, race::LOST.0, race::LOST.1),
        (Start, graph::SPLIT, "this Task is split up; run its parts"),
        (
            Act,
            "w.lifecycle NOT IN ('open','completing')",
            "the Task or its Goal is closed",
        ),
        (Act, &closed, "the Task or its Goal is closed"),
        (
            Start,
            "w.lifecycle='completing'",
            "the Goal has ended, so nothing new is begun for it",
        ),
        (Act, &cancelling, graph::CANCELLING),
        (
            Act,
            "NOT EXISTS(SELECT 1 FROM projects p WHERE p.id=w.project_id AND p.deleted_at IS NULL)",
            "the Task's project was removed",
        ),
        (
            Act,
            "w.held_by_member_id IS NOT NULL",
            "somebody took this Task over; it runs again once it is given back",
        ),
        (Act, super::estop::OF_WORK, "an emergency stop is in force"),
        (Act, super::estop::PAUSED.0, super::estop::PAUSED.1),
        (Act, bots::PAUSED.0, bots::PAUSED.1),
        (Act, feed::HELD.0, feed::HELD.1),
        (Start, bots::UNBOUND.0, bots::UNBOUND.1),
        (Start, bots::ROLELESS.0, bots::ROLELESS.1),
        (Act, origins::GONE.0, origins::GONE.1),
        (Act, &not_ready, "the Task is not ready"),
        (Start, handed::TOO_EARLY.0, handed::TOO_EARLY.1),
        (
            Start,
            &asked,
            "the Task waits for an answer; see `sei gate list`",
        ),
        (Act, &given_up, graph::GIVEN_UP),
        (Act, &unmet, graph::UNMET),
        (Act, &wrong, inputs::WRONG),
        (Start, &fallen, inputs::FALLEN),
        (
            Start,
            "EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL)",
            "a run of this Task is under way",
        ),
        (
            Start,
            &no_place,
            "the Goal has as many open Tasks as it may",
        ),
        (GoOn, effects::UNSETTLED, effects::UNSETTLED_WHY),
    ];
    let asked: Vec<_> = (all.iter())
        .filter(|(from, _, _)| check >= *from)
        .map(|(_, holds, why)| (*holds, *why))
        .collect();
    against(db, id, &asked)
}

fn runnable(tx: &Transaction<'_>, task: WorkItemId) -> Result<Runnable> {
    refused(tx, task, Check::Start)?;
    let id = task.to_string();
    let json = |r: &rusqlite::Row<'_>, i: usize| -> rusqlite::Result<Value> {
        let text: Option<String> = r.get(i)?;
        Ok(text
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default())
    };
    let mut task = tx.query_row(
        "SELECT revision,title,objective_md,done_when_md,workspace_id,goal_id,bound_agent_id,context_reset_seq,
           verifier_json,budget_json,execution_mode,owner_agent_id FROM work_items WHERE id=?",
        [&id],
        |r| {
            let mut task = Runnable {
                revision: r.get(0)?,
                title: r.get(1)?,
                objective: r.get(2)?,
                done_when: r.get(3)?,
                workspace: r.get(4)?,
                goal: r.get(5)?,
                bound: r.get(6)?,
                reset_seq: r.get(7)?,
                owner: r.get(11)?,
                definition: Value::Null,
                material: None,
                handed: None,
            };
            task.definition = json!({
                "title": task.title, "objective": task.objective, "done_when": task.done_when,
                "goal_id": task.goal, "verify": json(r, 8)?, "budget": json(r, 9)?,
                "execution_mode": r.get::<_, String>(10)?,
            });
            Ok(task)
        },
    )?;
    let kept = inputs::kept(tx, &id)?;
    task.material = inputs::tell(tx, &id, &kept)?;
    if task.material.is_some() {
        task.definition["inputs"] = kept;
    }
    let project = project_of(tx, &id)?;
    let handed = ways::handed(tx, &id, &project)?;
    task.handed = ways::tell(tx, &project, &handed)?;
    if task.handed.is_some() {
        task.definition["handed"] = handed;
    }
    if let Some(base) = ways::base(tx, &id)? {
        task.definition["base"] = json!(base);
    }
    Ok(task)
}

fn project_of(db: &Connection, id: &str) -> Result<String> {
    let of = db.query_row("SELECT project_id FROM work_items WHERE id=?", [id], |r| {
        r.get(0)
    })?;
    Ok(of)
}

/// A bound Session that can take another turn now. A new run opens one that was archived again.
fn at_rest(tx: &Transaction<'_>, agent: &str, req: &RunRequest) -> Result<()> {
    if req.retry.is_some() && seal::not_archived(tx, agent).is_err() {
        return Err(StoreError::CannotRun(
            "the history of this run was archived; run the Task again instead",
        ));
    }
    tx.execute(
        "UPDATE agents SET status='idle' WHERE id=? AND kind='session' AND status='archived'",
        [agent],
    )?;
    let busy: bool = tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM agents WHERE id=?1 AND deleted_at IS NULL AND status IN ('idle','error'))
           OR EXISTS(SELECT 1 FROM physical_sessions WHERE agent_id=?1 AND status='delivering')
           OR EXISTS(SELECT 1 FROM work_items WHERE active_agent_id=?1)",
        [agent],
        |r| r.get(0),
    )?;
    if busy {
        return Err(StoreError::CannotRun("the Task's Session is at work"));
    }
    if dispatch::unresolved(tx, agent)? {
        return Err(StoreError::QueuePaused);
    }
    if !req.reviewed && branch::unseen(tx, agent)? {
        return Err(StoreError::CannotRun(
            "nobody saw how the Session's last turn ended; check what it left behind, then run \
             the Task again with `--reviewed`",
        ));
    }
    Ok(())
}

/// The Goal that a run of `w` is for. Without one, whether `w` is a part of something or stands alone.
const RUNS_FOR: &str = "iif(w.kind='goal',w.id,coalesce(w.goal_id,'a part of '||w.parent_id))";

/// The last that the Session of `w` ran was for another Goal than `w` is for now. A Task that stood alone
/// and joins its first one is still the same work.
fn elsewhere() -> String {
    format!(
        "coalesce((SELECT r.nearest_goal IS NOT {RUNS_FOR} AND (r.nearest_goal IS NOT NULL OR w.kind='goal') FROM runs r
           WHERE r.agent_id=w.bound_agent_id ORDER BY r.rowid DESC LIMIT 1),0)"
    )
}

/// Why a run is not simply tried again.
pub(super) const UNSEEN: &str = "nobody saw how this run ended; check what it left behind, then run the Task again with `--reviewed`";

/// Give the Task back the definition that `run` was admitted with, if that run can be retried.
fn retried(tx: &Transaction<'_>, id: &str, run: &str, task: &mut Runnable) -> Result<()> {
    type Row = (String, Option<String>, i64, String, String);
    let (last, outcome, revision, definition, input): Row = tx
        .query_row(
            "SELECT id,outcome,task_revision,definition_snapshot_json,input_sha256 FROM runs
             WHERE task_id=? ORDER BY rowid DESC LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
        .ok_or(StoreError::CannotRun("this Task had no run yet"))?;
    if last != run {
        return Err(StoreError::CannotRun(
            "a later run of the Task was started; only the last one can be retried",
        ));
    }
    match outcome.as_deref() {
        Some("failed") => {}
        Some("faulted") => {
            return Err(StoreError::CannotRun(UNSEEN));
        }
        _ => {
            return Err(StoreError::CannotRun(
                "only a run that failed can be retried; run the Task again instead",
            ));
        }
    }
    let frozen: Value = serde_json::from_str(&definition)?;
    let text = |key: &str| frozen[key].as_str().map(str::to_owned);
    task.revision = revision;
    task.title = text("title").unwrap_or_default();
    task.objective = text("objective");
    task.done_when = text("done_when");
    task.material = inputs::tell(tx, id, &frozen["inputs"])?;
    task.handed = ways::tell(tx, &project_of(tx, id)?, &frozen["handed"])?;
    if canonical_content_sha256(&json!(task.prompt()))? != input {
        return Err(StoreError::CannotRun(
            "what this run was given was purged, or is not for it to see any more; run the Task again instead",
        ));
    }
    Ok(())
}

fn run(tx: &Transaction<'_>, caller: &StoreCaller, req: &RunRequest) -> Result<RunStarted> {
    let method = if req.retry.is_some() { RETRY } else { RUN };
    let caller_key = session::caller_key(tx, caller)?;
    if req.idempotency_key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&json!({ "task": req.task_id, "asked": req.request }))?;
    // Kept as long as the run itself: asked again after days, it still starts nothing.
    let prior: Option<(String, String, String)> = tx
        .query_row(
            "SELECT method,payload_sha256,response_json FROM rpc_idempotency_receipts
             WHERE kind='run_lifetime' AND caller_key=? AND idempotency_key=?",
            (&caller_key, &req.idempotency_key),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((of, hash, json)) = prior {
        if of != method || hash != digest {
            return Err(StoreError::KeyConflict);
        }
        let mut original: RunStarted = serde_json::from_str(&json)?;
        original.session.fresh = false;
        original.session.status = tx.query_row(
            "SELECT status FROM agents WHERE id=?",
            [original.session.session_id.agent().to_string()],
            |r| r.get(0),
        )?;
        return Ok(original);
    }
    if req.retry.is_none() && req.scheduled_at.is_none() && !req.for_lead {
        followup::again(tx, &req.task_id.to_string())?;
    }
    let pull = req.request["pull"].as_str();
    if req.scheduled_at.is_none() && !req.for_lead && pull.is_none() {
        // A person has it run now, whatever let it start.
        super::routes::by(tx, &req.task_id.to_string(), None)?;
    }
    let mut task = runnable(tx, req.task_id)?;
    ways::is_for(tx, &req.task_id.to_string(), req.choice.as_ref())?;
    if req.retry.is_none() {
        let over = format!(
            "{} AND w.trigger_config_json IS NOT NULL",
            graph::above_is("p.lifecycle='completing'")
        );
        let why = "this Task ran at set times, and its Goal has ended, so it gets no other run";
        if let Some(why) = against(tx, &req.task_id.to_string(), &[(&over, why)])? {
            return Err(StoreError::CannotRun(why));
        }
    }
    let id = req.task_id.to_string();
    if let Some(run) = &req.retry {
        retried(tx, &id, run, &mut task)?;
    } else if task.revision != req.revision {
        return Err(StoreError::CannotRun(
            "the Task was changed just now; run it again",
        ));
    }
    if let Some(why) = budget::used_up(tx, &id)? {
        return Err(StoreError::OverBudget(why));
    }
    let run_id = (req.retry.clone()).unwrap_or_else(|| format!("run_{}", ulid::Ulid::generate()));
    let batch = match &req.batch {
        Some(batch) => {
            duties::expects(tx, batch, &id)?;
            Some(batch.clone())
        }
        // Whoever asked for it and waits is told, and settles what went wrong.
        None if handed::of(tx, &id)?.is_some_and(|by| by.waits) => None,
        None if req.for_lead && req.retry.is_none() => Some(duties::sent_out(tx, &id, &run_id)?),
        None => None,
    };
    let missed = match &req.scheduled_at {
        Some(at) => schedule::went(tx, &id, at)?,
        None => {
            schedule::overtaken(tx, &id)?;
            None
        }
    };
    if req.retry.is_none()
        && let Some(events) = schedule::take_events(tx, &id)?
    {
        task.definition["events"] = events;
    }
    let input = canonical_content_sha256(&json!(task.prompt()))?;
    let mut prompt = task.prompt();
    if let Some(places) = reach::places(tx, req.workspace_id)? {
        prompt.push_str("\n\n");
        prompt.push_str(&places);
    }
    let of = match (pull, &req.retry) {
        (Some(pull), None) => Some(super::pulls::take(tx, pull, &id, &run_id)?),
        (_, Some(run)) => super::pulls::again(tx, &id, run)?,
        _ => None,
    };
    if let Some(of) = of {
        prompt.push_str("\n\n");
        prompt.push_str(&of);
    }
    // One that begins anew is not told what was before.
    if task.bound.is_some()
        && req.fresh_context.is_none()
        && let Some(earlier) = failures::tell(tx, &id)?
    {
        prompt.push_str("\n\n");
        prompt.push_str(&earlier);
    }
    let member = match caller {
        StoreCaller::Host | StoreCaller::Local { .. } => handoff::LOCAL_OWNER,
        StoreCaller::Device { member_id, .. } => member_id,
    };
    let admit = |agent: &str| {
        if req.retry.is_some() {
            // It keeps its trigger, its input and what it spent.
            tx.execute(
                "UPDATE runs SET outcome=NULL,ended_at=NULL,attempt_no=attempt_no+1,generation=generation+1 WHERE id=?",
                [&run_id],
            )?;
            return Ok(());
        }
        let mut definition = task.definition.clone();
        definition["choice"] = json!(req.choice);
        // Names only. Their approval is checked again for each turn.
        definition["pass_env"] = req.request["pass_env"].clone();
        let trigger = match &req.scheduled_at {
            Some(at) => {
                if let Some(missed) = &missed {
                    definition["missed"] = json!(missed);
                }
                format!("schedule:{at}")
            }
            None if pull.is_some() => format!("event:{}", req.idempotency_key),
            None => format!("manual:{caller_key}:{}", req.idempotency_key),
        };
        tx.execute(
            &format!("INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,agent_id,initiator_member_id,input_sha256,dispatch_batch_id,budget_json,admitted_at,scheduled_at,nearest_goal)
             VALUES(?,?,?,?,?,?,?,?,?,(SELECT budget_json FROM work_items WHERE id=?2),{NOW},?,(SELECT {RUNS_FOR} FROM work_items w WHERE w.id=?2))"),
            (&run_id, &id, task.revision, definition.to_string(), trigger, agent, member,
             &input, &batch, &req.scheduled_at),
        )?;
        Ok::<_, StoreError>(())
    };
    let isolated = match &task.bound {
        Some(agent) => forest::isolated(tx, agent)?,
        None => false,
    };
    // The same run goes on where it was. Another one is for what the work is a part of now.
    let elsewhere = req.retry.is_none() && against(tx, &id, &[(&elsewhere(), "")])?.is_some();
    if isolated
        && (req.retry.is_some()
            || dispatch::unresolved(tx, task.bound.as_deref().unwrap_or_default())?)
    {
        forest::known(tx, task.bound.as_deref().unwrap_or_default())?;
    }
    // One that was put away stays there.
    let used = "SELECT 1 FROM agents WHERE id=? AND status<>'archived'";
    if elsewhere
        && let Some(agent) = &task.bound
        && tx.prepare_cached(used)?.exists([agent])?
    {
        at_rest(tx, agent, req)?;
    }
    let mut session = match task.bound.as_ref().filter(|_| !isolated && !elsewhere) {
        Some(agent) => {
            at_rest(tx, agent, req)?;
            admit(agent)?;
            let agent: AgentId = agent.parse().map_err(|_| StoreError::Reconcile)?;
            if let Some(reason) = &req.fresh_context {
                let first = DispatchTask {
                    task_id: req.task_id,
                    run_id: run_id.clone(),
                    generation: NonZeroU64::MIN,
                    attempt_no: NonZeroU64::MIN,
                };
                branch::restart(tx, agent, Some(&first), task.reset_seq, reason)?;
            }
            let opened = session::reopen(tx, agent, req.choice.as_ref(), None, None)?;
            if let Some(choice) = &req.choice {
                tx.execute(
                    "UPDATE agents SET model_config_json=? WHERE id=?",
                    (serde_json::to_string(choice)?, agent.to_string()),
                )?;
            }
            opened
        }
        None => {
            let own = |id: &String| id.parse::<WorkspaceId>().ok();
            let workspace = (req.workspace_id.or(task.workspace.as_ref().and_then(own)))
                .ok_or(StoreError::InvalidEvent)?;
            // After another Session, it runs on what that did.
            let before: Option<String> = tx
                .query_row(
                    "SELECT model_config_json FROM agents WHERE id=?",
                    [&task.bound],
                    |r| r.get(0),
                )
                .optional()?;
            let before = before.map(|kept| serde_json::from_str(&kept)).transpose()?;
            let choice =
                (req.choice.as_ref().or(before.as_ref())).ok_or(StoreError::InvalidEvent)?;
            let title: String = task.title.chars().take(60).collect();
            let session = session::create(
                tx,
                workspace,
                &title,
                choice,
                task.goal.as_deref(),
                task.owner.as_deref(),
                Some((&id, batch.as_deref())),
            )?;
            let agent = session.session_id.agent().to_string();
            // From here on this is the Task's Session, whatever becomes of the run.
            tx.execute(
                "UPDATE work_items SET bound_agent_id=?,workspace_id=? WHERE id=?",
                (&agent, workspace.to_string(), &id),
            )?;
            admit(&agent)?;
            session
        }
    };
    let (agent, physical) = (session.session_id.agent(), session.physical_session_id);
    tx.execute(
        &format!("INSERT INTO run_attempts(run_id,attempt_no,physical_session_id,execution_host_id,generation,reason,started_at)
         SELECT r.id,r.attempt_no,p.id,p.host_id,r.generation,CASE r.attempt_no WHEN 1 THEN 'first' ELSE 'retry' END,{NOW}
         FROM runs r,physical_sessions p WHERE r.id=?1 AND p.id=?2"),
        (&run_id, physical.to_string()),
    )?;
    tx.execute(
        &format!("UPDATE work_items SET active_agent_id=?,updated_at={NOW} WHERE id=?"),
        (agent.to_string(), &id),
    )?;
    let event = session::prompt(tx, agent, physical, &prompt, &[], ActorKind::User)?;
    session.prompt_event_id = Some(event);
    let agent = agent.to_string();
    steps::register(tx, &run_id, &agent, &prompt, &req.launch, Some(&session))?;
    let started = RunStarted {
        run_id,
        task_id: req.task_id,
        task_revision: task.revision,
        prompt,
        session,
    };
    tx.execute(
        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json)
         VALUES('run_lifetime',?,?,?,?,'completed',?)",
        (&caller_key, &req.idempotency_key, method, digest, serde_json::to_string(&started)?),
    )?;
    Ok(started)
}

/// Whether a run of the Session's Task is under way that nobody took over.
pub(super) fn open(tx: &Transaction<'_>, agent: AgentId) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM runs r JOIN work_items w ON w.id=r.task_id
           WHERE r.agent_id=? AND r.outcome IS NULL AND w.held_by_member_id IS NULL)",
        [agent.to_string()],
        |r| r.get(0),
    )?)
}

/// The open run's attempt goes on in this vendor session. On another machine that is the next
/// attempt, whose number is returned.
pub(super) fn moved_to(
    tx: &Transaction<'_>,
    agent: AgentId,
    to: PhysicalSessionId,
) -> Result<Option<i64>> {
    let replaced: Option<(String, i64)> = tx
        .query_row(
            "SELECT r.id,r.attempt_no+1 FROM runs r JOIN run_attempts t ON t.run_id=r.id AND t.attempt_no=r.attempt_no
             JOIN physical_sessions p ON p.id=?1
             WHERE r.agent_id=?2 AND r.outcome IS NULL AND t.ended_at IS NULL AND t.execution_host_id<>p.host_id",
            (to.to_string(), agent.to_string()),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((run, _)) = &replaced {
        tx.execute(
            &format!("UPDATE run_attempts SET ended_at={NOW} WHERE run_id=? AND ended_at IS NULL"),
            [run],
        )?;
        tx.execute(
            "UPDATE runs SET generation=generation+1,attempt_no=attempt_no+1 WHERE id=?",
            [run],
        )?;
        tx.execute(
            &format!(
                "INSERT INTO run_attempts(run_id,attempt_no,execution_host_id,generation,reason,started_at)
                 SELECT r.id,r.attempt_no,p.host_id,r.generation,'worker_replaced',{NOW}
                 FROM runs r,physical_sessions p WHERE r.id=? AND p.id=?"
            ),
            (run, to.to_string()),
        )?;
    }
    tx.execute(
        "UPDATE run_attempts SET physical_session_id=?1 WHERE ended_at IS NULL AND (run_id,attempt_no)=
           (SELECT id,attempt_no FROM runs WHERE agent_id=?2 AND outcome IS NULL)",
        (to.to_string(), agent.to_string()),
    )?;
    Ok(replaced.map(|(_, attempt)| attempt))
}

pub(super) fn end(tx: &Transaction<'_>, run: &str, outcome: &str) -> Result<RunState> {
    tx.execute(
        &format!("UPDATE run_attempts SET ended_at={NOW} WHERE run_id=? AND ended_at IS NULL"),
        [run],
    )?;
    let (task, agent): (String, Option<String>) = tx.query_row(
        &format!("UPDATE runs SET outcome=?,ended_at={NOW} WHERE id=? RETURNING task_id,agent_id"),
        (outcome, run),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    tx.execute(
        &format!("UPDATE work_items SET active_agent_id=CASE WHEN held_by_member_id IS NOT NULL THEN active_agent_id END,
           last_progress_at={NOW},updated_at={NOW} WHERE id=? AND active_agent_id=?"),
        (&task, &agent),
    )?;
    // Guidance the run never took was meant for it alone. Its sender decides what becomes of it.
    tx.execute(
        &format!(
            "UPDATE agent_queue_items SET target_task_id=NULL,status='paused',updated_at={NOW}
         WHERE agent_id=? AND target_task_id=? AND status IN ('pending','paused')"
        ),
        (&agent, &task),
    )?;
    handed::ending(tx, run, &task)?;
    duties::ended(tx, run, outcome)?;
    race::ended(tx, &task)?;
    if outcome == "failed" && failures::confirmed(tx, &task)? {
        patrols::fared(tx, &task, patrols::Fate::Wrong)?;
    }
    graph::settle(tx, &task)?;
    handed::ended(tx, run, &task, outcome)?;
    Ok(RunState {
        run_id: run.to_owned(),
        outcome: Some(outcome.to_owned()),
        wakes_at: None,
        gate_id: None,
    })
}

fn runs(db: &rusqlite::Connection, task: &str) -> Result<Vec<RunView>> {
    let mut all: Vec<RunView> = db
        .prepare(
            "SELECT id,task_revision,outcome,admitted_at,ended_at,definition_snapshot_json,scheduled_at FROM runs
             WHERE task_id=? ORDER BY admitted_at DESC,id DESC",
        )?
        .query_map([task], |r| {
            Ok(RunView {
                run_id: r.get(0)?,
                task_revision: r.get(1)?,
                outcome: r.get(2)?,
                admitted_at: r.get(3)?,
                ended_at: r.get(4)?,
                definition: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                attempts: Vec::new(),
                steps: Vec::new(),
                effects: Vec::new(),
                scheduled_at: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut attempts = db.prepare(
        "SELECT t.attempt_no,t.reason,t.physical_session_id,t.started_at,t.ended_at,h.name FROM run_attempts t
         LEFT JOIN hosts h ON h.id=t.execution_host_id AND h.kind='remote_daemon' WHERE t.run_id=? ORDER BY t.attempt_no",
    )?;
    let mut steps = db.prepare(
        "SELECT step_name,phase,restart_count,next_wake_at,json_extract(result_json,'$.reason') FROM run_steps
         WHERE run_id=? ORDER BY rowid",
    )?;
    for run in &mut all {
        run.attempts = attempts
            .query_map([&run.run_id], |r| {
                Ok(AttemptView {
                    attempt_no: r.get(0)?,
                    reason: r.get(1)?,
                    physical_session_id: r.get(2)?,
                    started_at: r.get(3)?,
                    ended_at: r.get(4)?,
                    worker: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        run.steps = steps
            .query_map([&run.run_id], |r| {
                Ok(StepView {
                    step: r.get(0)?,
                    phase: r.get(1)?,
                    restarts: r.get(2)?,
                    wakes_at: r.get(3)?,
                    reason: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        run.effects = effects::of_run(db, &run.run_id)?;
    }
    Ok(all)
}

fn views(db: &rusqlite::Connection, only: Option<WorkItemId>) -> Result<Vec<WorkItemView>> {
    let mut query = db.prepare(
        "SELECT id,kind,project_id,parent_id,goal_id,revision,lifecycle,title,objective_md,done_when_md,verifier_json,
           workspace_id,bound_agent_id,plan_status,owner_agent_id,proposed_in IS NOT NULL,trigger_config_json,next_run_at,origin_role<>'owner',execution_mode='wake_bot' FROM work_items WHERE ?1 IS NULL OR id=?1 ORDER BY created_at DESC,id DESC",
    )?;
    let rows = query.query_map([only.map(|id| id.to_string())], |r| {
        let text = |i: usize| r.get::<_, Option<String>>(i);
        let verify = text(10)?.and_then(|v| serde_json::from_str(&v).ok());
        let view = WorkItemView {
            id: r.get(0)?,
            kind: r.get(1)?,
            project_id: text(2)?.and_then(|v| v.parse().ok()),
            parent_id: r.get(3)?,
            goal_id: r.get(4)?,
            revision: r.get(5)?,
            lifecycle: r.get(6)?,
            plan_status: r.get(13)?,
            depends_on: Vec::new(),
            held_back: None,
            title: r.get(7)?,
            objective: r.get(8)?,
            done_when: r.get(9)?,
            verify,
            workspace_id: text(11)?.and_then(|v| v.parse().ok()),
            session_id: text(12)?.and_then(|v| session::named(&v)),
            runs: Vec::new(),
            budget: None,
            bot_id: text(14)?.and_then(|v| v.parse().ok()),
            proposed: r.get(15)?,
            schedule: schedule::view(r.get(16)?, r.get(17)?),
            outside: r.get(18)?,
            check: None,
            noticed: None,
            deliveries: Vec::new(),
            ongoing: false,
            copied_from: None,
            origins: Vec::new(),
            inputs: Vec::new(),
            way: None,
            worker: None,
            apart: false,
            repositories: Vec::new(),
            needs: Vec::new(),
            led_to: Vec::new(),
            delegated: None,
            waits: Vec::new(),
            pulls: Vec::new(),
            scope: None,
        };
        Ok((view, r.get::<_, bool>(19)?))
    })?;
    let mut needs = db.prepare(
        "SELECT depends_on_id FROM work_item_edges WHERE task_id=? ORDER BY depends_on_id",
    )?;
    rows.map(|row| {
        let (mut view, check) = row?;
        if check {
            view.check = Some(patrols::view(db, &view.id)?);
        }
        let kept = super::race::load(db, &view.id)?;
        (view.ongoing, view.copied_from) = (kept.ongoing, kept.copied_from);
        view.scope = routes::scope_of(db, &view.id)?.filter(|_| view.kind == "goal");
        view.origins = origins::of(db, &view.id)?;
        view.inputs = inputs::of(db, &view.id)?;
        (view.way, view.worker, view.apart) = ways::of(db, &view.id)?;
        view.repositories = ways::repositories(db, &view.id)?;
        view.needs = ways::needs(db, &view.id)?;
        view.led_to = followup::led_to(db, &view.id)?;
        view.delegated = handed::of(db, &view.id)?;
        view.waits = duties::waits(db, &view.id)?;
        view.pulls = super::pulls::of(db, &view.id)?;
        view.runs = runs(db, &view.id)?;
        view.budget = budget::of(db, &view.id)?;
        view.depends_on = needs
            .query_map([&view.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if view.lifecycle == "open" {
            view.held_back = graph::held_back(db, &view.id)?.map(str::to_owned);
            if view.proposed
                && let Some(lacks) = routes::lacks(db, &view.id)?
            {
                let why = view.held_back.unwrap_or_default();
                view.held_back = Some(format!("{why}; it did not begin by itself: {lacks}"));
            }
        }
        view.deliveries = deliveries::last(db, Some(&view.id))?;
        if view.goal_id.is_some() {
            view.noticed = patrols::noticed(db, &view.id)?;
        }
        Ok(view)
    })
    .collect()
}

impl TaskStore for StorePool {
    async fn begins_at(&self, task: WorkItemId, head: &str) -> StoreResult<String> {
        self.way_begins(task, head).await
    }

    async fn way(
        &self,
        session: AgentId,
    ) -> StoreResult<Option<(Way, Option<String>, Option<String>)>> {
        self.way_of(session).await
    }

    async fn goes_on_from(
        &self,
        from: String,
        goal: Option<String>,
        apart: Option<String>,
        same: bool,
    ) -> StoreResult<GoesOn> {
        self.planned(from, goal, apart, same).await
    }

    async fn delegate(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        asked: &Delegation,
    ) -> StoreResult<Delegated> {
        self.delegated(turn, key, asked).await
    }

    async fn starts_from(&self, task: WorkItemId) -> StoreResult<Option<StartsFrom>> {
        self.starts_at(task).await
    }

    async fn led_to(&self, session: AgentId) -> StoreResult<Vec<LedTo>> {
        self.went_on_in(session).await
    }

    async fn create_work_item(
        &self,
        caller: &StoreCaller,
        draft: &WorkItemDraft,
    ) -> StoreResult<WorkItemId> {
        let (caller, draft) = (caller.clone(), draft.clone());
        self.queued(move |tx| create(tx, &caller, &draft)).await
    }

    async fn submit_work_item(&self, from: &str, draft: &WorkItemDraft) -> StoreResult<WorkItemId> {
        let (from, draft) = (from.to_owned(), draft.clone());
        self.queued(move |tx| submit(tx, &from, &draft)).await
    }

    async fn submitted(&self, from: &str, id: WorkItemId) -> StoreResult<bool> {
        let (pool, from) = (self.clone(), format!("{TOOL}{}", from.trim()));
        let made = serde_json::to_string(&id).map_err(StoreError::from)?;
        blocking::unblock(move || {
            pool.read(|db| {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM rpc_idempotency_receipts
                     WHERE kind='task_submit' AND caller_key=? AND response_json=?)",
                    (from, made),
                    |r| r.get(0),
                )?)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn work_from(&self, message: EventId) -> StoreResult<Vec<String>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| origins::from_message(db, message)))
            .await
            .map_err(Into::into)
    }

    async fn work_items(&self, only: Option<WorkItemId>) -> StoreResult<Vec<WorkItemView>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| views(db, only)))
            .await
            .map_err(Into::into)
    }

    async fn change_work_item(
        &self,
        caller: &StoreCaller,
        key: &str,
        id: WorkItemId,
        change: &WorkItemChange,
    ) -> StoreResult<Vec<MutualWait>> {
        self.work_item_changed(caller, key, id, change).await
    }

    async fn would_bring(&self, id: WorkItemId, change: WorkItemChange) -> StoreResult<Moving> {
        self.would_move(id, change).await
    }

    async fn led_by(
        &self,
        id: WorkItemId,
        to: AgentId,
        also: Vec<WorkItemId>,
    ) -> StoreResult<HandOver> {
        self.handing_over(id, to, also).await
    }

    async fn cancel_task(&self, id: WorkItemId) -> StoreResult<CancelProgress> {
        self.task_cancelled(id).await
    }

    async fn goals(&self) -> StoreResult<Vec<GoalView>> {
        self.goal_views().await
    }

    async fn run_task(
        &self,
        caller: &StoreCaller,
        request: &RunRequest,
    ) -> StoreResult<RunStarted> {
        let (caller, request) = (caller.clone(), request.clone());
        self.queued(move |tx| run(tx, &caller, &request)).await
    }

    async fn due_schedules(&self, most: Most) -> StoreResult<Vec<DueRun>> {
        self.schedules_due(most).await
    }

    async fn skip_schedule(&self, due: &DueRun, why: &str) -> StoreResult<()> {
        self.schedule_skipped(due, why).await
    }

    async fn claim_step(&self, turn: &DelegatedSession, owner: &str) -> StoreResult<()> {
        self.step_claimed(turn, owner).await
    }

    async fn finish_step(
        &self,
        turn: &DelegatedSession,
        settlement: TurnSettlement,
        next: Option<NextStep>,
    ) -> StoreResult<Option<RunState>> {
        self.step_finished(turn, settlement, next).await
    }

    async fn open_step(&self, session: AgentId) -> StoreResult<(DelegatedSession, String)> {
        self.step_opened(session).await
    }

    async fn drop_step(
        &self,
        session: AgentId,
        cancelled: bool,
        reason: &str,
    ) -> StoreResult<Option<RunState>> {
        self.step_dropped(session, cancelled, reason).await
    }

    async fn park_step(&self, turn: &DelegatedSession) -> StoreResult<()> {
        self.step_parked(turn).await
    }

    async fn recover_steps(
        &self,
        owner: &str,
        adopted: &[PhysicalSessionId],
    ) -> StoreResult<Vec<PhysicalSessionId>> {
        self.steps_recovered(owner, adopted).await
    }

    async fn due_steps(&self, left: bool) -> StoreResult<Vec<DueStep>> {
        self.steps_due(left).await
    }

    async fn next_wake(&self) -> StoreResult<Option<i64>> {
        self.step_wakes().await
    }

    async fn gates(&self, only: Option<GateId>, open: bool) -> StoreResult<Vec<GateView>> {
        self.gate_views(only, open).await
    }

    async fn resolve_gate(
        &self,
        caller: &StoreCaller,
        answer: &GateAnswer,
    ) -> StoreResult<GateAnswered> {
        self.gate_answered(caller, answer).await
    }
}
