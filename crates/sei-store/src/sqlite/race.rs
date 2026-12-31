//! One Task given to several at the same time. Each candidate is a part of it with a Session and a
//! checkout of its own, and all of them have the same start and the same check. The Task itself
//! keeps what was found out about them, and which one somebody picked.
use super::{
    Result, StoreError, StorePool, estop, feed, graph,
    project::NOW,
    review,
    runs::{self, Check},
    session, steps,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, CheckpointId, WorkItemId},
    sanitize::canonical_content_sha256,
    schema::WorkItemKind,
    store::{
        CandidateView, Choice, FailureNote, FeedCard, Judged, RaceNeeds, RaceStart, RaceStore,
        RaceView, Review, Seat, StoreCaller, StoreResult, Trial, Verdict, Whole, WorkItemDraft,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

const BEGIN: &str = "race.start";
const PICK: &str = "race.pick";
/// All repairs of a round together.
const REPAIRS: u64 = 3;

pub(super) const IS: (&str, &str) = (
    "json_type(w.plan_artifact_json,'$.race') IS 'object'",
    "this Task is a race; `sei tasks compare` shows it",
);
/// The item `w` is a candidate.
pub(super) const IN: &str = "EXISTS(SELECT 1 FROM work_items p WHERE p.id=w.parent_id AND json_type(p.plan_artifact_json,'$.race') IS 'object')";
/// It is one, and it is not the one that was picked.
pub(super) const UNPICKED: (&str, &str) = (
    "EXISTS(SELECT 1 FROM work_items p WHERE p.id=w.parent_id AND json_type(p.plan_artifact_json,'$.race') IS 'object'
       AND p.plan_artifact_json->>'$.race.picks[#-1].task' IS NOT w.id)",
    "it is a candidate of a race; pick it first, with `sei tasks pick`",
);
/// It is one, and nobody picked yet: none of them may know of another.
pub(super) const UNDECIDED: &str = "EXISTS(SELECT 1 FROM work_items p WHERE p.id=w.parent_id AND p.lifecycle='open' AND json_type(p.plan_artifact_json,'$.race') IS 'object'
   AND p.plan_artifact_json->>'$.race.picks[#-1].task' IS NULL)";
pub(super) const LOST: (&str, &str) = (
    "EXISTS(SELECT 1 FROM work_items p WHERE p.id=w.parent_id AND p.plan_artifact_json->>'$.race.picks[#-1].task'<>w.id)",
    "another candidate was picked; `sei tasks unpick` opens the race again",
);

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Kept {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    asked: Vec<Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    race: Option<Round>,
    /// Rounds that came to nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<Value>,
    /// It cannot be accepted before a model without a part in it says that it is done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review: bool,
    /// Where that comes from, if nobody can say that a person asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_from: Option<String>,
    /// What its lead wants reviewed, as [`Review::version`] has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<Review>,
    /// What its lead found about all of it together, the last time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole: Option<Whole>,
    /// Of a Goal: it goes on until a person ends it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ongoing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_from: Option<String>,
    /// What the user said about failures, by their IDs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub notes: BTreeMap<String, FailureNote>,
}

#[derive(Default, Serialize, Deserialize)]
struct Round {
    #[serde(flatten)]
    of: RaceStart,
    /// The Task of each candidate, in the same order.
    tasks: Vec<String>,
    #[serde(default)]
    not_started: BTreeMap<String, String>,
    #[serde(default)]
    repaired: BTreeMap<String, u64>,
    baseline: Option<Trial>,
    /// By Task and snapshot.
    #[serde(default)]
    judged: BTreeMap<String, BTreeMap<String, Judged>>,
    #[serde(default)]
    picks: Vec<Pick>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Pick {
    /// `None` takes the last one back.
    task: Option<String>,
    snapshot: Option<String>,
    tree: Option<String>,
    by: String,
    at: String,
    #[serde(default)]
    stopped: Vec<String>,
}

impl Round {
    fn picked(&self) -> Option<&str> {
        self.picks.last()?.task.as_deref()
    }

    /// How the check judged these files each time, whoever left them.
    fn trials<'a>(&'a self, tree: &'a str) -> impl Iterator<Item = &'a str> {
        (self.judged.values().flat_map(BTreeMap::values))
            .filter(move |judged| judged.tree == tree && judged.changed.is_empty())
            .flat_map(|judged| judged.trials.iter().map(|trial| trial.status.as_str()))
    }

    fn in_doubt(&self, tree: &str) -> bool {
        self.trials(tree).any(|status| status == "passed")
            && self.trials(tree).any(|status| status == "failed")
    }
}

pub(super) fn load(db: &Connection, task: &str) -> Result<Kept> {
    let kept: Option<Option<String>> = db
        .prepare_cached("SELECT plan_artifact_json FROM work_items WHERE id=?")?
        .query_row([task], |r| r.get(0))
        .optional()?;
    Ok(match kept.flatten() {
        Some(kept) => serde_json::from_str(&kept)?,
        None => Kept::default(),
    })
}

fn round(db: &Connection, task: &str) -> Result<Round> {
    (load(db, task)?.race).ok_or(StoreError::CannotRun("this Task is no race"))
}

pub(super) fn store(tx: &Transaction<'_>, task: &str, kept: &Kept) -> Result<()> {
    tx.execute(
        &format!("UPDATE work_items SET plan_artifact_json=?,updated_at={NOW} WHERE id=?"),
        (serde_json::to_string(kept)?, task),
    )?;
    Ok(())
}

/// Change the round of `task` that is on now.
fn change<T>(
    tx: &Transaction<'_>,
    task: &str,
    with: impl FnOnce(&mut Round) -> Result<T>,
) -> Result<T> {
    let mut kept = load(tx, task)?;
    let race = (kept.race.as_mut()).ok_or(StoreError::CannotRun("this Task is no race"))?;
    let done = with(race)?;
    store(tx, task, &kept)?;
    Ok(done)
}

pub(super) fn is(db: &Connection, task: &str) -> Result<bool> {
    Ok(load(db, task)?.race.is_some())
}

/// The race that this Task is a candidate of.
pub(super) fn of(db: &Connection, task: &str) -> Result<Option<String>> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT w.parent_id FROM work_items w WHERE w.id=? AND {IN}"
        ))?
        .query_row([task], |r| r.get(0))
        .optional()?)
}

pub(super) fn ask(tx: &Transaction<'_>, task: &str, asked: &[Choice]) -> Result<()> {
    let asked = Kept {
        asked: asked.to_vec(),
        ..Kept::default()
    };
    store(tx, task, &asked)
}

fn begin(
    tx: &Transaction<'_>,
    key: &str,
    task: WorkItemId,
    start: &RaceStart,
) -> Result<Vec<WorkItemId>> {
    let id = task.to_string();
    let digest = canonical_content_sha256(&json!({ "task": id, "start": start }))?;
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    if let Some(json) = session::prior_receipt(tx, "host", key, BEGIN, &digest)? {
        return Ok(serde_json::from_str(&json)?);
    }
    if !(2..=3).contains(&start.candidates.len()) {
        return Err(StoreError::CannotRun(
            "a race has two candidates, or three if you name them",
        ));
    }
    if start.repairs.saturating_mul(start.candidates.len() as u64) > REPAIRS {
        return Err(StoreError::CannotRun(
            "all candidates together get three repairs at most",
        ));
    }
    let mut kept = load(tx, &id)?;
    match kept.race.take() {
        None => {
            runs::refused(tx, task, Check::Start)?;
            let own = [
                (
                    "w.bound_agent_id IS NOT NULL",
                    "this Task ran by itself already; create a new one for a race",
                ),
                (
                    "w.trigger_config_json IS NOT NULL",
                    "a Task that runs at set times cannot be a race",
                ),
                (UNPICKED.0, "a candidate cannot be a race itself"),
            ];
            if let Some(why) = runs::against(tx, &id, &own)? {
                return Err(StoreError::CannotRun(why));
            }
            if !super::ways::repositories(tx, &id)?.is_empty() {
                return Err(StoreError::CannotRun(
                    "a race is about the project's own repository, and this Task names where it works",
                ));
            }
        }
        Some(last) => {
            runs::refused(tx, task, Check::Act)?;
            kept.race = Some(last);
            store(tx, &id, &kept)?;
            let seen = view(tx, &id)?;
            if !seen.over || seen.picked.is_some() {
                return Err(StoreError::CannotRun(
                    "the last round is not over, or a candidate of it was picked",
                ));
            }
            let last = kept.race.take().unwrap_or_default();
            // What was found out, without what the checks printed.
            kept.earlier.push(json!({ "start": last.of.start, "picks": last.picks,
                "candidates": seen.candidates.iter().map(|c| json!({ "task": c.task_id,
                    "harness": c.harness, "model": c.model, "verdict": c.verdict })).collect::<Vec<_>>() }));
            store(tx, &id, &kept)?;
            for old in &last.tasks {
                shelve(tx, old)?;
            }
        }
    }
    let (project, title, objective, done_when, command): (String, String, Option<String>, Option<String>, Option<Value>) =
        tx.query_row(
            "SELECT project_id,title,objective_md,done_when_md,verifier_json->'$.command' FROM work_items WHERE id=?",
            [&id],
            |r| {
                let command: Option<String> = r.get(4)?;
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
                    command.and_then(|c| serde_json::from_str(&c).ok())))
            },
        )?;
    if command.is_some() != start.check.is_some() {
        return Err(StoreError::Conflict);
    }
    let mut tasks = Vec::new();
    for nth in 0..start.candidates.len() {
        let draft = WorkItemDraft {
            idempotency_key: format!("{key}/{nth}"),
            kind: WorkItemKind::Task,
            project_id: project.parse().map_err(|_| StoreError::Reconcile)?,
            parent_id: Some(task),
            goal_id: None,
            // All of them get the same prompt, word for word.
            title: title.clone(),
            objective: objective.clone(),
            done_when: done_when.clone(),
            verify: (command.as_ref())
                .map(|command| json!({ "command": command, "repair_attempts": start.repairs })),
            depends_on: Vec::new(),
            uses: Vec::new(),
            draft: false,
            from_task: None,
            budget: None,
            no_review: false,
            independent_review: kept.review,
            notify: false,
            check: None,
            ongoing: false,
            copied_from: None,
            how: Default::default(),
            goes_on: None,
        };
        let candidate = runs::create(tx, &StoreCaller::Host, &draft)?;
        // Whoever is in charge of the race is in charge of it, and it is as little to be trusted.
        tx.execute(
            "UPDATE work_items SET (origin_role,owner_agent_id)=(SELECT origin_role,owner_agent_id FROM work_items WHERE id=?1) WHERE id=?2",
            (&id, candidate.to_string()),
        )?;
        tasks.push(candidate);
    }
    kept.race = Some(Round {
        of: start.clone(),
        tasks: tasks.iter().map(ToString::to_string).collect(),
        ..Round::default()
    });
    kept.asked.clear();
    store(tx, &id, &kept)?;
    session::receipt(tx, "host", key, BEGIN, &digest, &tasks)?;
    Ok(tasks)
}

/// Nobody goes on with this candidate, and it is idle. What it did stays.
fn shelve(tx: &Transaction<'_>, task: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE work_items AS w SET lifecycle='archived',updated_at={NOW} WHERE id=? AND lifecycle='open'
           AND held_by_member_id IS NULL AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL)"),
        [task],
    )?;
    Ok(())
}

/// A part of `parent` was closed. If that was the pick of a race, the race is done with it.
/// Returns whether `parent` is a race at all, which never closes in another way.
pub(super) fn closed(tx: &Transaction<'_>, parent: &str, part: &str) -> Result<bool> {
    let Some(race) = load(tx, parent)?.race else {
        return Ok(false);
    };
    let done: bool = tx.query_row(
        "SELECT lifecycle='completed' FROM work_items WHERE id=?",
        [part],
        |r| r.get(0),
    )?;
    if done && race.picked() == Some(part) {
        graph::close(tx, parent, "lifecycle='completed'")?;
        for other in race.tasks.iter().filter(|other| *other != part) {
            shelve(tx, other)?;
        }
    }
    Ok(true)
}

/// A run ended. One whose race was decided without it is of no more use.
pub(super) fn ended(tx: &Transaction<'_>, task: &str) -> Result<()> {
    let late: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_items w JOIN work_items p ON p.id=w.parent_id
           WHERE w.id=? AND json_type(p.plan_artifact_json,'$.race')='object' AND p.lifecycle<>'open')",
        [task],
        |r| r.get(0),
    )?;
    if late { shelve(tx, task) } else { Ok(()) }
}

/// What the database says of a candidate now.
pub(super) struct Row {
    lifecycle: String,
    cancelled: bool,
    held: bool,
    pub session: Option<String>,
    pub busy: bool,
    pub workspace: Option<String>,
    pub checkout: Option<String>,
    pub run: Option<String>,
    pub outcome: Option<String>,
    resting: bool,
    attempts: i64,
    /// How the last turn itself ended, apart from any check, and which that was.
    turn: Option<String>,
    reason: Option<String>,
    turn_id: Option<String>,
    pub snapshot: Option<(String, Option<String>)>,
    duration_ms: i64,
    cost: i64,
    without_cost: bool,
    tokens: i64,
}

pub(super) fn row(db: &Connection, task: &str) -> Result<Row> {
    let mut row = db.prepare_cached(
        "SELECT w.lifecycle,w.cancel_at IS NOT NULL,w.held_by_member_id IS NOT NULL,w.bound_agent_id,
           coalesce(a.status NOT IN ('idle','error','archived'),0),w.workspace_id,o.root_path,r.id,r.outcome,coalesce(r.attempt_no,0),
           EXISTS(SELECT 1 FROM run_steps s WHERE s.run_id=r.id AND s.ended_at IS NULL AND s.phase<>'running')
         FROM work_items w LEFT JOIN agents a ON a.id=w.bound_agent_id
         LEFT JOIN workspaces k ON k.id=w.workspace_id LEFT JOIN checkouts o ON o.id=k.checkout_id
         LEFT JOIN runs r ON r.id=(SELECT id FROM runs l WHERE l.task_id=w.id ORDER BY l.admitted_at DESC,l.id DESC LIMIT 1)
         WHERE w.id=?",
    )?
    .query_row([task], |r| {
        Ok(Row {
            lifecycle: r.get(0)?,
            cancelled: r.get(1)?,
            held: r.get(2)?,
            session: r.get(3)?,
            busy: r.get(4)?,
            workspace: r.get(5)?,
            checkout: r.get(6)?,
            run: r.get(7)?,
            outcome: r.get(8)?,
            attempts: r.get(9)?,
            resting: r.get(10)?,
            turn: None,
            reason: None,
            turn_id: None,
            snapshot: None,
            duration_ms: 0,
            cost: 0,
            without_cost: false,
            tokens: 0,
        })
    })?;
    let last: Option<(Option<String>, Option<String>, Option<String>)> = db
        .prepare_cached(
            "SELECT result_json->>'$.outcome',result_json->>'$.reason',result_json->>'$.turn_id'
             FROM run_steps WHERE run_id=? AND ended_at IS NOT NULL ORDER BY rowid DESC LIMIT 1",
        )?
        .query_row([&row.run], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    if let Some((turn, reason, id)) = last {
        (row.turn, row.reason, row.turn_id) = (turn, reason, id);
    }
    // Not that of a turn which the user took in the Session since: that is no part of the run.
    row.snapshot = db
        .prepare_cached(
            "SELECT id,turn_id FROM checkpoints WHERE workspace_id=?1 AND agent_id=?2 AND kind='turn_end' AND status='ready'
               AND captured_at<=(SELECT max(s.ended_at) FROM run_steps s WHERE s.run_id=?3 AND s.kind='agent_turn')
             ORDER BY ordinal DESC LIMIT 1",
        )?
        .query_row((&row.workspace, &row.session, &row.run), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    row.duration_ms = db
        .prepare_cached(
            "SELECT CAST(coalesce(sum((julianday(coalesce(t.ended_at,'now'))-julianday(t.started_at))*86400000),0) AS INTEGER)
             FROM run_attempts t JOIN runs r ON r.id=t.run_id WHERE r.task_id=?",
        )?
        .query_row([task], |r| r.get(0))?;
    (row.cost, row.without_cost, row.tokens) = db
        .prepare_cached(
            "SELECT coalesce(sum(cost_microusd),0),coalesce(max(cost_microusd IS NULL),0),
               coalesce(sum(coalesce(input_tokens,0)+coalesce(output_tokens,0)),0) FROM usage_attempts WHERE work_item_id=?",
        )?
        .query_row([task], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(row)
}

fn verdict(race: &Round, task: &str, row: &Row) -> (&'static str, Option<String>) {
    let because = |verdict, why: &str| (verdict, Some(why.to_owned()));
    let judged = || {
        let (snapshot, _) = row.snapshot.as_ref()?;
        race.judged.get(task)?.get(snapshot)
    };
    if let (None, Some(why)) = (&row.run, race.not_started.get(task)) {
        return because("not_started", why);
    }
    if row.lifecycle == "archived" || row.cancelled && row.outcome.is_some() {
        return ("cancelled", None);
    }
    match (&row.run, &row.outcome) {
        (None, _) => return ("waiting", None),
        (_, None) if row.resting => return ("waiting", None),
        (_, None) => return ("running", None),
        _ if row.busy => return ("running", None),
        (_, Some(outcome)) if outcome == "cancelled" => return ("cancelled", row.reason.clone()),
        (_, Some(outcome)) if outcome == "faulted" => {
            return because("unverified", "nobody saw how its last turn ended");
        }
        _ => {}
    }
    // The model or its service gave up, which says nothing about the code.
    if row.turn.as_deref() != Some("succeeded") {
        return ("unverified", row.reason.clone());
    }
    if row.snapshot.is_none() {
        return because("unverified", "there is no snapshot of what it left");
    }
    if race.of.check.is_none() {
        return ("unchecked", None);
    }
    let Some(judged) = judged() else {
        return match race.picked() {
            // Nobody needs to know any more.
            Some(_) => because("unverified", "another one was picked before it was checked"),
            None => ("checking", None),
        };
    };
    if again(race, row, judged) && race.picked().is_none() {
        return ("checking", None);
    }
    let Some(last) = judged.trials.last() else {
        return ("checking", None);
    };
    if !judged.changed.is_empty() {
        let how = format!(
            "it changed files of the check; with these as they were, the check {}",
            match last.status.as_str() {
                "passed" => "passes",
                _ => "does not pass",
            }
        );
        return because("changed_check", &how);
    }
    if race.in_doubt(&judged.tree) {
        return because(
            "conflict",
            "the same check on the same files passed once and failed once",
        );
    }
    match (last.status.as_str(), &race.baseline) {
        ("passed", _) => ("passed", None),
        ("timed_out", _) => because("timed_out", &last.reason),
        ("failed", _) if race.of.fails_now => because("failed", &last.reason),
        ("failed", None) if race.picked().is_none() => ("checking", None),
        ("failed", Some(start)) if start.status == "passed" => because("failed", &last.reason),
        ("failed", Some(start)) if start.status == "failed" => because(
            "failed_at_start",
            "the check fails at the start as well, before anybody changed anything",
        ),
        ("failed", _) => because(
            "unverified",
            "the check fails, and nobody knows whether it did at the start",
        ),
        _ => because("unverified", &last.reason),
    }
}

/// Whether the check has to run once more on the same files: another time it ended differently, in
/// the candidate's own checkout or on what another one left. This is done once.
fn again(race: &Round, row: &Row, judged: &Judged) -> bool {
    let [only] = judged.trials.as_slice() else {
        return false;
    };
    if !judged.changed.is_empty() || !matches!(only.status.as_str(), "passed" | "failed") {
        return false;
    }
    let same = (row.snapshot.as_ref()).is_some_and(|(_, turn)| *turn == row.turn_id);
    let there = match row.outcome.as_deref() {
        Some("completed") if same => "passed",
        Some("failed") if same => "failed",
        _ => only.status.as_str(),
    };
    there != only.status
        || race
            .trials(&judged.tree)
            .any(|status| status != only.status)
}

const MOVING: [&str; 3] = ["waiting", "running", "checking"];

pub(super) fn view(db: &Connection, task: &str) -> Result<RaceView> {
    let kept = load(db, task)?;
    let race = kept
        .race
        .as_ref()
        .ok_or(StoreError::CannotRun("this Task is no race"))?;
    let (title, project, root): (String, Option<String>, Option<String>) = db.query_row(
        "SELECT w.title,w.project_id,h.root_path FROM work_items w LEFT JOIN project_hosts h ON h.project_id=w.project_id WHERE w.id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut candidates = Vec::new();
    for (task, choice) in race.tasks.iter().zip(&race.of.candidates) {
        let row = row(db, task)?;
        let (verdict, reason) = verdict(race, task, &row);
        let snapshot = row.snapshot.map(|(id, _)| id);
        let judged = (snapshot.as_ref())
            .and_then(|snapshot| race.judged.get(task)?.get(snapshot))
            .cloned();
        let stopping = match race.picks.last() {
            Some(pick) if pick.task.is_some() && pick.task.as_ref() != Some(task) => {
                match row.outcome.is_none() && row.run.is_some() {
                    _ if row.held => Some("held"),
                    true if row.cancelled => Some("asked"),
                    false if pick.stopped.contains(task) => Some("stopped"),
                    _ => None,
                }
            }
            _ => None,
        };
        candidates.push(CandidateView {
            task_id: task.clone(),
            harness: choice.provider.clone(),
            model: choice.model.clone(),
            session_id: row.session.as_deref().and_then(session::named),
            workspace_id: row.workspace.and_then(|id| id.parse().ok()),
            verdict: verdict.into(),
            reason,
            snapshot,
            judged,
            repairs: race.repaired.get(task).copied().unwrap_or(0),
            attempts: row.attempts,
            duration_ms: row.duration_ms,
            cost_microusd: row.cost,
            without_cost: row.without_cost,
            tokens: row.tokens,
            stopping: stopping.map(str::to_owned),
            review: review::current(db, task)?,
        });
    }
    let decides = json!([
        task,
        kept.earlier.len(),
        race.picks,
        candidates
            .iter()
            .map(|c| json!([
                c.task_id,
                c.verdict,
                c.snapshot,
                c.review.as_ref().map(|r| r.verdict)
            ]))
            .collect::<Vec<_>>()
    ]);
    Ok(RaceView {
        task_id: task.to_owned(),
        title,
        project_id: project.and_then(|id| id.parse().ok()),
        root_path: root.unwrap_or_default(),
        round: kept.earlier.len() + 1,
        version: canonical_content_sha256(&decides)?,
        start: race.of.start.clone(),
        sandbox: race.of.sandbox,
        left_out: race.of.left_out.clone(),
        included: race.of.included.clone(),
        fails_now: race.of.fails_now,
        auto_pick: race.of.auto_pick,
        review: kept.review,
        baseline: race.baseline.clone(),
        over: !(candidates.iter()).any(|c| MOVING.contains(&c.verdict.as_str())),
        candidates,
        picked: race.picked().map(str::to_owned),
        picks: race.picks.iter().map(|pick| json!(pick)).collect(),
    })
}

/// The Task that was picked in each race, with the others of that round that were tried.
pub(super) fn decided(db: &Connection) -> Result<Vec<(String, Vec<String>)>> {
    let races: Vec<String> = db
        .prepare(&format!(
            "SELECT w.id FROM work_items w WHERE w.plan_artifact_json IS NOT NULL AND {} ORDER BY w.id",
            IS.0
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all = Vec::new();
    for race in races {
        let round = round(db, &race)?;
        if let Some(picked) = round.picked() {
            let others = round.tasks.iter().filter(|task| *task != picked);
            all.push((picked.to_owned(), others.cloned().collect()));
        }
    }
    Ok(all)
}

fn open_races(db: &Connection) -> Result<Vec<String>> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT w.id FROM work_items w WHERE w.plan_artifact_json IS NOT NULL AND w.lifecycle='open' AND {} ORDER BY w.id",
            IS.0
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn needs(db: &Connection, task: &str) -> Result<Option<RaceNeeds>> {
    let race = round(db, task)?;
    if race.picked().is_some() || race.of.check.is_none() {
        return Ok(None);
    }
    for candidate in &race.tasks {
        let row = row(db, candidate)?;
        if verdict(&race, candidate, &row).0 != "checking" {
            continue;
        }
        let (Some((snapshot, _)), Some(checkout)) = (&row.snapshot, &row.checkout) else {
            continue;
        };
        let judged = race.judged.get(candidate).and_then(|j| j.get(snapshot));
        return Ok(Some(match judged {
            Some(judged) if !again(&race, &row, judged) => RaceNeeds::Start,
            _ => RaceNeeds::Candidate {
                task: candidate.parse().map_err(|_| StoreError::Reconcile)?,
                snapshot: snapshot.parse().map_err(|_| StoreError::Reconcile)?,
                checkout: checkout.clone(),
            },
        }));
    }
    Ok(None)
}

/// Why this candidate cannot be picked, if so.
fn unfit(candidate: &CandidateView, race: &RaceView, stop_others: bool) -> Option<&'static str> {
    match candidate.verdict.as_str() {
        "running" | "waiting" => Some("it is not done yet"),
        "checking" => Some("its check is not done yet"),
        "not_started" => Some("it never started"),
        "cancelled" => Some("it was stopped"),
        "failed" => Some("the check fails; `sei tasks run` goes on with it"),
        "passed" if stop_others && race.review && !vouched(candidate) => {
            Some("a model that had no part in it has to say first that it is done")
        }
        "passed" => None,
        _ if stop_others => Some("only one that passed without a doubt lets you stop the others"),
        _ if !race.over => Some("wait for the others, since nothing shows that it is good"),
        _ => None,
    }
}

fn vouched(candidate: &CandidateView) -> bool {
    (candidate.review.as_ref()).is_some_and(|review| review.verdict == Verdict::Done)
}

/// The one that a review is about: it was picked, or all others clearly failed.
pub(super) fn ahead(db: &Connection, race: &str) -> Result<Option<String>> {
    let race = view(db, race)?;
    let only = only(&race).map(|only| only.task_id.clone());
    Ok(race.picked.or(only))
}

fn only(race: &RaceView) -> Option<&CandidateView> {
    let mut passed = race.candidates.iter().filter(|c| c.verdict == "passed");
    let only = passed.next().filter(|_| passed.next().is_none())?;
    let rest = race.candidates.iter().filter(|c| c.task_id != only.task_id);
    let mut rest = rest.map(|c| c.verdict.as_str());
    (race.over && rest.all(|v| v == "failed")).then_some(only)
}

/// The candidate that wins without anybody looking, if there is no doubt at all.
fn clear(race: &RaceView) -> Option<&CandidateView> {
    // Whoever took a choice back wants to make it.
    let may = race.auto_pick && race.picks.is_empty();
    // What a review found does not go away because nobody had to have one.
    let good = |only: &&CandidateView| match only.review {
        Some(_) => vouched(only),
        None => !race.review,
    };
    only(race).filter(|only| may && good(only))
}

fn choose(
    tx: &Transaction<'_>,
    by: &str,
    seen: &RaceView,
    candidate: &str,
    stop_others: bool,
) -> Result<Vec<WorkItemId>> {
    let race = seen.task_id.as_str();
    let mut stop = Vec::new();
    for other in seen.candidates.iter().filter(|c| c.task_id != candidate) {
        let row = row(tx, &other.task_id)?;
        if row.lifecycle != "open" || row.held {
            continue;
        }
        if stop_others {
            graph::cancel(tx, &other.task_id)?;
            stop.push(other.task_id.clone());
        } else if let (Some(session), true) = (&row.session, row.resting && row.outcome.is_none()) {
            // It would only go on for nothing. What runs is not stopped unless somebody asks.
            steps::drop_step(tx, session, true, "another candidate was picked")?;
        }
    }
    let of = seen.candidates.iter().find(|c| c.task_id == candidate);
    let pick = Pick {
        task: Some(candidate.to_owned()),
        snapshot: of.and_then(|c| c.snapshot.clone()),
        tree: of.and_then(|c| Some(c.judged.as_ref()?.tree.clone())),
        by: by.to_owned(),
        at: tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?,
        stopped: stop.clone(),
    };
    change(tx, race, |race| {
        race.picks.push(pick);
        Ok(())
    })?;
    // Nobody asked to look at what this Task delivers.
    let looked_at: bool =
        tx.query_row("SELECT review FROM work_items WHERE id=?", [race], |r| {
            r.get(0)
        })?;
    if !looked_at {
        tx.execute("UPDATE work_items SET review=0 WHERE id=?", [candidate])?;
        graph::settle(tx, candidate)?;
    }
    let ids = stop.iter().map(|id| id.parse());
    ids.collect::<std::result::Result<_, _>>()
        .map_err(|_| StoreError::Reconcile)
}

fn pick(
    tx: &Transaction<'_>,
    by: &str,
    key: &str,
    candidate: WorkItemId,
    seen: &str,
    stop_others: bool,
) -> Result<Vec<WorkItemId>> {
    let candidate = candidate.to_string();
    let digest = canonical_content_sha256(&json!([candidate, stop_others]))?;
    if let Some(json) = session::prior_receipt(tx, by, key, PICK, &digest)? {
        return Ok(serde_json::from_str(&json)?);
    }
    let race = of(tx, &candidate)?.ok_or(StoreError::CannotRun("it is no candidate of a race"))?;
    undecided(tx, &race)?;
    let now = view(tx, &race)?;
    if seen.is_empty() || !now.version.starts_with(seen) {
        return Err(StoreError::CannotRun(
            "this has changed since you looked at it; look at the race again",
        ));
    }
    let of = now.candidates.iter().find(|c| c.task_id == candidate);
    let of = of.ok_or(StoreError::CannotRun("it is of an earlier round"))?;
    if let Some(why) = unfit(of, &now, stop_others) {
        return Err(StoreError::CannotRun(why));
    }
    let stop = choose(tx, by, &now, &candidate, stop_others)?;
    session::receipt(tx, by, key, PICK, &digest, &stop)?;
    Ok(stop)
}

/// Go on with the candidate that wins without a doubt, if the user wanted that.
pub(super) fn decide(tx: &Transaction<'_>, race: &str) -> Result<()> {
    if undecided(tx, race).is_err() {
        return Ok(());
    }
    if estop::of_work(tx, race)? {
        return Ok(());
    }
    let race = view(tx, race)?;
    match clear(&race) {
        Some(only) => choose(tx, "sei", &race, &only.task_id, false).map(drop),
        None => Ok(()),
    }
}

/// A race that was completed or given up takes no other decision.
fn undecided(tx: &Transaction<'_>, race: &str) -> Result<()> {
    let over = [
        ("w.lifecycle<>'open'", "the race is closed"),
        ("w.cancel_at IS NOT NULL", graph::CANCELLING),
    ];
    match runs::against(tx, race, &over)? {
        Some(why) => Err(StoreError::CannotRun(why)),
        None => Ok(()),
    }
}

fn seat(db: &Connection, task: &str) -> Result<Option<Seat>> {
    let Some(parent) = of(db, task)? else {
        return Ok(None);
    };
    let race = round(db, &parent)?;
    let Some(nth) = race.tasks.iter().position(|of| of == task) else {
        return Ok(None);
    };
    let alone = race.of.sandbox && race.picked().is_none();
    Ok(Some(Seat {
        race: parent.parse().map_err(|_| StoreError::Reconcile)?,
        repairs: (race.of.repairs).saturating_sub(race.repaired.get(task).copied().unwrap_or(0)),
        start: race.of.start,
        sandbox: race.of.sandbox,
        alone,
        choice: race.of.candidates[nth].clone(),
        check: race.of.check,
    }))
}

/// Why a failed check of this candidate says nothing about its work, if so.
pub(super) fn doubt(db: &Connection, task: &str) -> Result<Option<&'static str>> {
    let Some(race) = of(db, task)? else {
        return Ok(None);
    };
    let race = view(db, &race)?;
    let of = race.candidates.iter().find(|c| c.task_id == task);
    Ok(match of.map(|c| c.verdict.as_str()) {
        Some("conflict") => Some("the same check on the same files passed once and failed once"),
        _ if race.fails_now => None,
        _ => (race.baseline)
            .filter(|start| start.status != "passed")
            .map(|_| "nobody knows that the check passed before anybody began"),
    })
}

/// If it is a candidate: what was found out about it.
pub(super) fn found(db: &Connection, task: &str) -> Result<Option<Value>> {
    let Some(race) = of(db, task)? else {
        return Ok(None);
    };
    let race = view(db, &race)?;
    let of = race.candidates.iter().find(|c| c.task_id == task);
    let found = of.map(|c| json!({ "verdict": c.verdict, "reason": c.reason, "judged": c.judged, "start": race.baseline }));
    Ok(found)
}

/// Forget what the checks printed about this Task's work.
pub(super) fn forget(tx: &Transaction<'_>, session: &str) -> Result<()> {
    let of: Vec<(String, String)> = tx
        .prepare(&format!(
            "SELECT w.id,w.parent_id FROM work_items w WHERE w.bound_agent_id=? AND {IN}"
        ))?
        .query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (task, race) in of {
        change(tx, &race, |race| {
            race.judged.remove(&task);
            race.not_started.remove(&task);
            Ok(())
        })?;
    }
    Ok(())
}

/// One card for each race that somebody may decide now, or that is still being cleared up.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut cards = Vec::new();
    for task in open_races(db)? {
        let race = view(db, &task)?;
        let moving = |c: &&CandidateView| MOVING.contains(&c.verdict.as_str());
        let left = race.candidates.iter().filter(moving).count();
        let fit = |c: &CandidateView| unfit(c, &race, false).is_none();
        let shown = match race.picked {
            Some(_) => left > 0,
            None => race.over || race.candidates.iter().any(fit),
        };
        let held: bool = db.query_row(
            &format!("SELECT w.cancel_at IS NOT NULL OR EXISTS(SELECT 1 FROM gates q WHERE q.status='pending' AND q.work_item_id=w.id) OR {} FROM work_items w WHERE w.id=?", feed::HELD.0),
            [&task],
            |r| r.get(0),
        )?;
        if !shown || held {
            continue;
        }
        let mut options = Vec::new();
        for (nth, candidate) in race.candidates.iter().enumerate() {
            let (n, name) = (nth + 1, name(candidate));
            if race.picked.is_some() || !fit(candidate) {
                continue;
            }
            options.push(feed::option(
                &n.to_string(),
                &format!("Go on with {name}"),
                None,
            ));
            if left > 0 && unfit(candidate, &race, true).is_none() {
                let label = format!("Go on with {name}, and stop the others");
                options.push(feed::option(&format!("{n}-stop"), &label, None));
            }
        }
        if race.picked.is_none() {
            options.push(feed::option("cancel", "End it without a choice", None));
        }
        let none = race.over && !race.candidates.iter().any(fit);
        let reason = none.then_some("no candidate did what was asked; `sei tasks run` goes on with one of them, and `sei tasks race` starts another round");
        let (created_at, lead) = db.query_row(
            "SELECT updated_at,owner_agent_id FROM work_items WHERE id=?",
            [&task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // Two that left the same files are one thing to look at.
        let mut first: HashMap<&str, usize> = HashMap::new();
        let candidates: Vec<Value> = (race.candidates.iter().enumerate())
            .map(|(nth, c)| {
                let tree = c.judged.as_ref().map(|j| j.tree.as_str());
                let tree = tree.filter(|tree| !tree.is_empty());
                let same = tree.map(|tree| *first.entry(tree).or_insert(nth));
                json!({ "task_id": c.task_id, "name": name(c), "verdict": c.verdict, "reason": c.reason, "review": c.review,
                    "stopping": c.stopping, "same_as": same.filter(|same| *same != nth).map(|n| n + 1) })
            })
            .collect();
        cards.push(FeedCard {
            card_id: task.clone(),
            kind: "race".into(),
            version: race.version.clone(),
            needs_you: race.over && race.picked.is_none(),
            title: race.title.clone(),
            project_id: race.project_id.map(|id| id.to_string()),
            work_item_id: Some(task),
            session_id: None,
            lead,
            options,
            details: json!({ "candidates": candidates, "picked": race.picked, "reason": reason }),
            blocks: 0,
            created_at,
        });
    }
    Ok(cards)
}

fn name(candidate: &CandidateView) -> String {
    match &candidate.model {
        Some(model) => format!("{} on {model}", candidate.harness),
        None => candidate.harness.clone(),
    }
}

impl RaceStore for StorePool {
    async fn begin_race(
        &self,
        key: &str,
        task: WorkItemId,
        start: &RaceStart,
    ) -> StoreResult<Vec<WorkItemId>> {
        let (key, start) = (key.to_owned(), start.clone());
        self.queued(move |tx| begin(tx, &key, task, &start)).await
    }

    async fn seat(&self, task: WorkItemId) -> StoreResult<Option<Seat>> {
        self.reading(move |db| seat(db, &task.to_string())).await
    }

    async fn seat_of(&self, session: AgentId) -> StoreResult<Option<(WorkItemId, Seat)>> {
        self.reading(move |db| {
            let task: Option<String> = db
                .prepare_cached(&format!(
                    "SELECT w.id FROM work_items w WHERE w.bound_agent_id=? AND {IN}"
                ))?
                .query_row([session.to_string()], |r| r.get(0))
                .optional()?;
            let Some(task) = task else { return Ok(None) };
            let id = task.parse().map_err(|_| StoreError::Reconcile)?;
            Ok(seat(db, &task)?.map(|seat| (id, seat)))
        })
        .await
    }

    async fn not_started(&self, task: WorkItemId, why: &str) -> StoreResult<()> {
        let why = why.to_owned();
        self.queued(move |tx| {
            let task = task.to_string();
            match of(tx, &task)? {
                Some(race) => change(tx, &race, |race| {
                    race.not_started.insert(task, why);
                    Ok(())
                }),
                None => Ok(()),
            }
        })
        .await
    }

    async fn race(&self, task: WorkItemId) -> StoreResult<Option<RaceView>> {
        self.reading(move |db| {
            let task = task.to_string();
            match load(db, &task)?.race {
                Some(_) => view(db, &task).map(Some),
                None => Ok(None),
            }
        })
        .await
    }

    async fn race_check(&self, task: WorkItemId) -> StoreResult<Option<Value>> {
        self.reading(move |db| Ok(round(db, &task.to_string())?.of.check))
            .await
    }

    async fn race_asked(&self, task: WorkItemId) -> StoreResult<Vec<Choice>> {
        self.reading(move |db| Ok(load(db, &task.to_string())?.asked))
            .await
    }

    async fn races_due(&self) -> StoreResult<Vec<WorkItemId>> {
        self.reading(|db| {
            let mut due = Vec::new();
            for task in open_races(db)? {
                if estop::of_work(db, &task)? {
                    continue;
                }
                let race = view(db, &task)?;
                if needs(db, &task)?.is_some() || clear(&race).is_some() {
                    due.push(task.parse().map_err(|_| StoreError::Reconcile)?);
                }
            }
            Ok(due)
        })
        .await
    }

    async fn race_needs(&self, task: WorkItemId) -> StoreResult<Option<RaceNeeds>> {
        self.reading(move |db| needs(db, &task.to_string())).await
    }

    async fn race_start_is(&self, task: WorkItemId, found: &Trial) -> StoreResult<()> {
        let found = found.clone();
        self.queued(move |tx| {
            change(tx, &task.to_string(), |race| {
                race.baseline.get_or_insert(found);
                Ok(())
            })
        })
        .await
    }

    async fn race_judged(
        &self,
        task: WorkItemId,
        snapshot: CheckpointId,
        judged: &Judged,
    ) -> StoreResult<()> {
        let judged = judged.clone();
        self.queued(move |tx| {
            let task = task.to_string();
            let Some(race) = of(tx, &task)? else {
                return Ok(());
            };
            change(tx, &race, |race| {
                let all = race.judged.entry(task).or_default();
                let before = all.remove(&snapshot.to_string());
                let mut judged = judged;
                let new = std::mem::take(&mut judged.trials);
                judged.trials = before.map(|b| b.trials).unwrap_or_default();
                judged.trials.extend(new);
                all.insert(snapshot.to_string(), judged);
                Ok(())
            })
        })
        .await
    }

    async fn race_repair(&self, task: WorkItemId) -> StoreResult<bool> {
        self.queued(move |tx| {
            let task = task.to_string();
            let Some(race) = of(tx, &task)? else {
                return Ok(true);
            };
            let reviewed: bool = tx.query_row(
                &format!("SELECT {} FROM work_items w WHERE w.id=?", review::REQUIRED),
                [&task],
                |r| r.get(0),
            )?;
            // Work that nobody can pay the review of any more is of no use.
            let review = match reviewed {
                true => super::budget::of_a_review(tx, &task)?,
                false => (0, 0),
            };
            if super::budget::leaves(tx, &task, review)?.is_some() {
                return Ok(false);
            }
            change(tx, &race, |race| {
                let done = race.repaired.entry(task).or_default();
                let may = *done < race.of.repairs && race.picks.is_empty();
                *done += u64::from(may);
                Ok(may)
            })
        })
        .await
    }

    async fn race_settle(&self, task: WorkItemId) -> StoreResult<()> {
        self.queued(move |tx| decide(tx, &task.to_string())).await
    }

    async fn race_auto_pick(&self, task: WorkItemId, on: bool) -> StoreResult<()> {
        self.queued(move |tx| {
            let task = task.to_string();
            undecided(tx, &task)?;
            change(tx, &task, |race| {
                race.of.auto_pick = on;
                Ok(())
            })
        })
        .await
    }

    async fn race_pick(
        &self,
        by: &str,
        key: &str,
        candidate: WorkItemId,
        seen: &str,
        stop_others: bool,
    ) -> StoreResult<Vec<WorkItemId>> {
        let (by, key, seen) = (by.to_owned(), key.to_owned(), seen.to_owned());
        self.queued(move |tx| pick(tx, &by, &key, candidate, &seen, stop_others))
            .await
    }

    async fn race_unpick(&self, by: &str, key: &str, task: WorkItemId) -> StoreResult<()> {
        let (by, key) = (by.to_owned(), key.to_owned());
        self.queued(move |tx| {
            let task = task.to_string();
            let digest = canonical_content_sha256(&json!([task, null]))?;
            if session::prior_receipt(tx, &by, &key, PICK, &digest)?.is_some() {
                return Ok(());
            }
            undecided(tx, &task)?;
            let at: String = tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?;
            change(tx, &task, |race| {
                if race.picked().is_none() {
                    return Err(StoreError::CannotRun("nothing is picked"));
                }
                race.picks.push(Pick {
                    task: None,
                    snapshot: None,
                    tree: None,
                    by: by.clone(),
                    at,
                    stopped: Vec::new(),
                });
                Ok(())
            })?;
            session::receipt(tx, &by, &key, PICK, &digest, &json!([]))
        })
        .await
    }
}
