//! Work that one who works on a Task has others do. It waits for them without taking up anything, and
//! goes on with what they found or with why there is nothing. The Bot in charge stays that for all of
//! it. A right to do so is given for each case, or by a permission that no other one includes.
use super::{
    Result, StoreError, StorePool, bots, duties, estop, graph,
    project::NOW,
    race, results,
    runs::{self, against},
    schedule, session, ways,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    event::Outcome,
    id::{PhysicalSessionId, WorkItemId},
    policy::Budget,
    schema::WorkItemKind,
    store::{
        Delegated, DelegatedBy, Delegation, Deliverable, How, Named, StartsFrom, StoreCaller,
        StoreResult, Way, WorkItemDraft,
    },
};
use serde_json::{Value, json};

/// The scope of a permission for this.
pub(super) const SCOPE: &str = "delegate";
/// How much one Task may have others do at once.
const MOST: i64 = 5;
const TITLE: usize = 200;
const TEXT: usize = 20_000;
const HOURS: std::ops::RangeInclusive<u32> = 1..=168;

/// The Task `w` starts only once the turn that asked for it has ended.
pub(super) const TOO_EARLY: (&str, &str) = (
    "EXISTS(SELECT 1 FROM delegations d WHERE d.work_item_id=w.id AND d.wait='asked')",
    "the one who asked for this is still at work; it starts by itself once that turn has ended",
);
/// Another agent asked for the Task `w`.
pub(super) const IS: &str = "EXISTS(SELECT 1 FROM delegations d WHERE d.work_item_id=w.id)";
/// The work `?1`, its parts, and all that any of these had others do.
pub(super) const BELOW: &str = "WITH RECURSIVE below(id) AS (SELECT ?1
    UNION SELECT c.id FROM work_items c JOIN below ON c.parent_id=below.id
    UNION SELECT d.work_item_id FROM delegations d JOIN below ON d.by_work=below.id)";

pub(super) const GO_ON: &str = "You ended your turn to wait for work that you had others do. Go on \
    with your Task. Files may have changed since, so look again before you change them.";

fn ids(db: &Connection, sql: &str, id: &str) -> Result<Vec<String>> {
    let mut query = db.prepare_cached(sql)?;
    let found = query.query_map([id], |r| r.get(0))?;
    Ok(found.collect::<rusqlite::Result<_>>()?)
}

fn refuse<T>(why: &'static str) -> Result<T> {
    Err(StoreError::CannotRun(why))
}

/// Have others do something for the Task of this turn.
fn delegate(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    key: &str,
    asked: &Delegation,
) -> Result<Delegated> {
    estop::refuse_new(tx, None)?;
    let physical = turn.to_string();
    let (task, project) = results::worker(tx, &physical)?.ok_or(StoreError::CannotRun(
        "only work on a Task of the user's own can have others do something",
    ))?;
    let long = |text: &Option<String>| text.as_ref().is_some_and(|text| text.len() > TEXT);
    let title = asked.title.trim();
    if key.trim().is_empty()
        || title.is_empty()
        || title.len() > TITLE
        || asked.objective.trim().is_empty()
        || asked.objective.len() > TEXT
        || long(&asked.done_when)
        || !HOURS.contains(&asked.hours)
    {
        return Err(StoreError::InvalidEvent);
    }
    let key = request(turn, key);
    let known: Option<String> = tx
        .query_row(
            "SELECT response_json FROM rpc_idempotency_receipts WHERE caller_key=? AND idempotency_key=?",
            (session::caller_key(tx, &StoreCaller::Host)?, &key),
            |r| r.get(0),
        )
        .optional()?;
    type Row = (Option<String>, Option<String>, String, String);
    let row: Option<Row> = tx
        .query_row(
            "SELECT w.goal_id,w.owner_agent_id,r.id,r.agent_id FROM runs r JOIN work_items w ON w.id=r.task_id
             JOIN agents a ON a.id=r.agent_id WHERE w.id=?1 AND r.outcome IS NULL AND a.active_physical_session_id=?2",
            (&task, &physical),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((goal, lead, run, agent)) = row else {
        return refuse(
            "only a run of a Task can wait for others; nothing of the kind is under way",
        );
    };
    let cancelling = graph::cancelling("w.id");
    let mine = format!(
        "(SELECT count(*) FROM delegations d JOIN work_items o ON o.id=d.work_item_id
           WHERE d.by_work=w.id AND {})>={MOST}",
        graph::UNDONE.replace("w.", "o.")
    );
    let not = [
        ("w.lifecycle<>'open'", "the Task is closed"),
        (cancelling.as_str(), graph::CANCELLING),
        (
            race::IN,
            "a candidate of a race does its work by itself; hand in what you have",
        ),
        (
            "w.apart IS NOT NULL",
            "others are asked the same as you, and each finds its answer by itself",
        ),
        (
            mine.as_str(),
            "5 others work for this Task already; wait for what they find",
        ),
    ];
    if known.is_none()
        && let Some(why) = against(tx, &task, &not)?
    {
        return Err(StoreError::CannotRun(why));
    }
    if known.is_none() {
        super::talk::refuse(tx, &agent, &key)?;
    }
    let repositories = ways::at_hand(tx, &task)?;
    if repositories.len() > 1 {
        return refuse(
            "you work in several repositories, and others can only be given a copy of one",
        );
    }
    if let (Some(goal), None) = (&goal, &known) {
        // It would wait for something that nobody can approve.
        graph::has_place(tx, goal, false)?;
    }
    let choice = bots::choice(tx, &agent)?.ok_or(StoreError::Reconcile)?;
    if !["codex", "claude"].contains(&choice.provider.as_str()) {
        return refuse(
            "work for others runs on what you run on, and that is only possible on codex or claude",
        );
    }
    let new = WorkItemDraft {
        idempotency_key: key,
        kind: WorkItemKind::Task,
        project_id: project.parse().map_err(|_| StoreError::Reconcile)?,
        parent_id: None,
        goal_id: (goal.map(|id| id.parse()).transpose()).map_err(|_| StoreError::Reconcile)?,
        title: title.into(),
        objective: Some(asked.objective.trim().into()),
        done_when: asked.done_when.clone(),
        verify: None,
        depends_on: Vec::new(),
        uses: Vec::new(),
        draft: true,
        from_task: None,
        budget: None,
        no_review: true,
        independent_review: false,
        notify: false,
        check: None,
        ongoing: false,
        copied_from: None,
        how: How {
            way: Some(if asked.tries { Way::Tries } else { Way::Reads }),
            worker: Some(Named {
                choice: choice.clone(),
                bot: None,
            }),
            repositories,
            ..How::default()
        },
        goes_on: None,
    };
    let id = runs::create(tx, &StoreCaller::Host, &new)?;
    let own = id.to_string();
    if known.is_none() {
        super::origins::instead(tx, &own, "work", &task)?;
        let grant = match &lead {
            Some(lead) => granted(tx, (lead, &project), &choice, &task, asked.tries)?,
            None => None,
        };
        let asked_in = super::forest::note(tx, &agent, json!({ "work_item_id": own }))?;
        tx.execute(
            &format!(
                "INSERT INTO delegations(work_item_id,by_work,by_agent,by_run,grant_id,until_at,asked_in,created_at)
                 VALUES(?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?||' hours'),?,{NOW})"
            ),
            (&own, &task, &agent, &run, grant.as_ref().map(|(id, _)| id), asked.hours, asked_in.to_string()),
        )?;
        tx.execute(
            "UPDATE work_items SET owner_agent_id=coalesce(?,owner_agent_id) WHERE id=?",
            (&lead, &own),
        )?;
        if let Some((by, budget)) = &grant {
            super::routes::by(tx, &own, Some(by))?;
            super::budget::set(tx, &own, budget)?;
            graph::approve(tx, &own)?;
        }
    }
    let approved = against(tx, &own, &[("w.plan_status='ready'", "")])?.is_some();
    Ok(Delegated {
        work_item_id: id,
        approved,
    })
}

/// The permission by which this Bot's work may have others do this for `task` without a person, and
/// what each may use. One that somebody else asked for itself has none: that one would go on and on.
fn granted(
    tx: &Transaction<'_>,
    of: (&str, &str),
    choice: &sei_types::store::Choice,
    task: &str,
    tries: bool,
) -> Result<Option<(String, Budget)>> {
    let and = format!(
        "(g.policy_json->>'$.tries'=1 OR NOT {tries}) AND NOT EXISTS(SELECT 1 FROM delegations d WHERE d.work_item_id='{}')
         AND (SELECT count(*) FROM delegations d JOIN work_items o ON o.id=d.work_item_id JOIN standing_grants b ON b.id=d.grant_id
             WHERE b.bot_id=g.bot_id AND b.project_id=g.project_id AND b.scope=g.scope AND {})
           <g.policy_json->>'$.max_open'",
        task.replace('\'', "''"),
        graph::UNDONE.replace("w.", "o.")
    );
    let Some((id, policy)) = super::routes::granted(tx, of, SCOPE, choice, &and)? else {
        return Ok(None);
    };
    let policy: Value = serde_json::from_str(&policy)?;
    Ok(Some((
        id,
        serde_json::from_value(policy["budget"].clone())?,
    )))
}

/// The turn of `run` ended. Returns whether the run goes on, once all that it had others do is over.
/// `rests`: it goes on in any case, but waits for these as well.
pub(super) fn turn_ended(
    tx: &Transaction<'_>,
    run: &str,
    turn: Option<&str>,
    (outcome, rests): (Outcome, bool),
) -> Result<bool> {
    let new = ids(
        tx,
        "SELECT work_item_id FROM delegations WHERE by_run=? AND told=0",
        run,
    )?;
    if new.is_empty() {
        return Ok(false);
    }
    let waits = outcome == Outcome::Succeeded || rests;
    if waits {
        let asked = "SELECT work_item_id FROM delegations WHERE by_run=? AND wait='asked'";
        for other in ids(tx, asked, run)? {
            let task: String = tx.query_row(
                "UPDATE delegations SET wait='open' WHERE work_item_id=? RETURNING by_work",
                [&other],
                |r| r.get(0),
            )?;
            graph::depend(tx, &task, &other)?;
            release(tx, &other, turn)?;
        }
    }
    Ok(waits)
}

/// A person agreed to it. It starts at once if the turn that asked for it has ended.
pub(super) fn approved(tx: &Transaction<'_>, other: &str) -> Result<()> {
    let ended = (IS, "");
    match against(tx, other, &[ended])?.is_some()
        && against(tx, other, &[(TOO_EARLY.0, "")])?.is_none()
    {
        true => start(tx, other),
        false => Ok(()),
    }
}

/// It may start now, from the files as they are.
fn release(tx: &Transaction<'_>, other: &str, turn: Option<&str>) -> Result<()> {
    tx.execute(
        "UPDATE delegations SET files=(SELECT c.id FROM checkpoints c JOIN agents a ON a.id=c.agent_id AND a.workspace_id=c.workspace_id
           WHERE c.agent_id=delegations.by_agent AND c.turn_id=?2 AND c.kind='turn_end' AND c.status='ready' ORDER BY c.ordinal DESC LIMIT 1)
         WHERE work_item_id=?1",
        (other, turn),
    )?;
    start(tx, other)
}

fn start(tx: &Transaction<'_>, other: &str) -> Result<()> {
    let ready = "w.plan_status='ready' AND w.lifecycle='open' AND w.cancel_at IS NULL";
    if against(tx, other, &[(ready, "")])?.is_none() {
        return Ok(());
    }
    let (_, worker, _) = ways::of(tx, other)?;
    let choice = worker.map(|worker| worker.choice);
    let run = choice.map_or(
        Value::Null,
        |c| json!({ "harness": c.provider, "model": c.model }),
    );
    schedule::wait(tx, other, &run)
}

/// Nobody waits for `other` any more, if somebody did. Without a result it is no longer needed.
fn over(tx: &Transaction<'_>, other: &str, why: &str) -> Result<()> {
    let task: Option<String> = tx
        .query_row(
            "UPDATE delegations SET wait='over',why=? WHERE work_item_id=? AND wait<>'over' RETURNING by_work",
            (why, other),
            |r| r.get(0),
        )
        .optional()?;
    let Some(task) = task.filter(|_| why != "done") else {
        return Ok(());
    };
    tx.execute(
        "DELETE FROM work_item_edges WHERE task_id=? AND depends_on_id=?",
        (&task, other),
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO work_refs(work_item_id,refers_to) VALUES(?,?)",
        (&task, other),
    )?;
    Ok(())
}

/// The Task is delivered or given up.
pub(super) fn closed(tx: &Transaction<'_>, task: &str) -> Result<()> {
    let why: String = tx.query_row(
        "SELECT CASE WHEN lifecycle='completed' THEN 'done' WHEN plan_status='rejected' THEN 'refused' ELSE 'cancelled' END
         FROM work_items WHERE id=?",
        [task],
        |r| r.get(0),
    )?;
    over(tx, task, &why)
}

/// A person has the Task go on without it.
pub(super) fn dropped(tx: &Transaction<'_>, task: &str, other: &str) -> Result<()> {
    let is = tx
        .prepare_cached(
            "SELECT 1 FROM delegations WHERE work_item_id=? AND by_work=? AND wait='open'",
        )?
        .exists([other, task])?;
    if is {
        over(tx, other, "dropped")?;
    }
    Ok(())
}

/// Before anybody is told how `run` of `task` ended: if nobody waits for it, its Bot has to know.
pub(super) fn ending(tx: &Transaction<'_>, run: &str, task: &str) -> Result<()> {
    tx.execute(
        "UPDATE runs SET dispatch_batch_id=coalesce(dispatch_batch_id,id) WHERE id=?1
           AND EXISTS(SELECT 1 FROM delegations d WHERE d.work_item_id=?2 AND d.wait='over')",
        (run, task),
    )?;
    Ok(())
}

/// `run` of `task` is over, and so is all waiting by it and for it. What it had others do goes on,
/// unless somebody called the run off.
pub(super) fn ended(tx: &Transaction<'_>, run: &str, task: &str, outcome: &str) -> Result<()> {
    over(
        tx,
        task,
        match outcome {
            "completed" => "not_accepted",
            "cancelled" => "cancelled",
            _ => "failed",
        },
    )?;
    let by = "SELECT work_item_id FROM delegations WHERE by_run=? AND wait<>'over'";
    for other in ids(tx, by, run)? {
        let early = against(tx, &other, &[(TOO_EARLY.0, "")])?.is_some();
        over(tx, &other, "left")?;
        if early && outcome != "cancelled" {
            release(tx, &other, last_turn(tx, run)?.as_deref())?;
        }
    }
    tx.execute("UPDATE delegations SET told=1 WHERE by_run=?", [run])?;
    if outcome == "cancelled" {
        cancel(tx, "by_run", run)?;
    }
    Ok(())
}

fn last_turn(tx: &Transaction<'_>, run: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT result_json->>'$.turn_id' FROM run_steps WHERE run_id=? AND ended_at IS NOT NULL ORDER BY rowid DESC LIMIT 1",
            [run],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// Call off all that this run, or this Session, had others do and that is not done.
pub(super) fn cancel(tx: &Transaction<'_>, column: &str, id: &str) -> Result<()> {
    let open = format!(
        "SELECT w.id FROM delegations d JOIN work_items w ON w.id=d.work_item_id WHERE d.{column}=? AND {}",
        graph::UNDONE
    );
    for other in ids(tx, &open, id)? {
        graph::cancel(tx, &other)?;
    }
    Ok(())
}

/// The Task is being cancelled, and with it all that it had others do.
pub(super) fn cancelled(tx: &Transaction<'_>, task: &str) -> Result<()> {
    let undone = graph::UNDONE;
    let below = ids(
        tx,
        &format!(
            "{BELOW} SELECT w.id FROM below JOIN work_items w ON w.id=below.id WHERE w.id<>?1 AND {IS} AND {undone}"
        ),
        task,
    )?;
    for other in below {
        tx.execute(
            &format!("UPDATE work_items SET cancel_at=coalesce(cancel_at,{NOW}) WHERE id=?"),
            [&other],
        )?;
        duties::given_up(tx, &other)?;
    }
    Ok(())
}

/// Whose time is up is waited for no longer, and what was only waiting for its turn to end is closed.
pub(super) fn look(tx: &Transaction<'_>) -> Result<()> {
    let late: Vec<(String, bool)> = tx
        .prepare_cached(&format!(
            "SELECT work_item_id,EXISTS(SELECT 1 FROM runs r WHERE r.task_id=work_item_id) FROM delegations
             WHERE wait='open' AND until_at<={NOW}"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (other, began) in late {
        over(tx, &other, "late")?;
        if !began {
            graph::cancel(tx, &other)?;
        }
    }
    graph::finish_cancelled(tx)
}

pub(super) fn next(db: &Connection) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT min(until_at) FROM delegations WHERE wait='open'",
        [],
        |r| r.get(0),
    )?)
}

/// What the run is told when it goes on: what came of all that it had others do. Once.
pub(super) fn tell(tx: &Transaction<'_>, run: &str) -> Result<Option<String>> {
    let rows: Vec<(String, String)> = tx
        .prepare_cached(
            "SELECT work_item_id,coalesce(why,'') FROM delegations WHERE by_run=? AND wait='over' AND told=0 ORDER BY rowid",
        )?
        .query_map([run], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(None);
    }
    tx.execute(
        "UPDATE delegations SET told=1 WHERE by_run=? AND wait='over'",
        [run],
    )?;
    let (task, project): (String, String) = tx.query_row(
        "SELECT w.id,w.project_id FROM runs r JOIN work_items w ON w.id=r.task_id WHERE r.id=?",
        [run],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut text = String::from("What came of the work that you had others do:");
    for (other, why) in &rows {
        let title: String =
            tx.query_row("SELECT title FROM work_items WHERE id=?", [other], |r| {
                r.get(0)
            })?;
        let how = match why.as_str() {
            "done" => "is done",
            "refused" => "did not start: the user turned it down",
            "cancelled" => "was called off",
            "late" => "took longer than you gave it, so you go on without it",
            "dropped" => "is not waited for any more: the user has you go on without it",
            "not_accepted" => "has ended, but nobody accepted what it did yet",
            _ => "failed, so you have nothing of it",
        };
        text.push_str(&format!("\n- {other} {}: {how}", title.replace('\n', " ")));
    }
    let mut all = ways::handed(tx, &task, &project)?;
    if let Some(all) = all.as_array_mut() {
        all.retain(|one| rows.iter().any(|(other, _)| one["task"] == **other));
    }
    for one in all.as_array().into_iter().flatten() {
        tx.execute(
            "UPDATE delegations SET result=? WHERE work_item_id=?",
            (one["result"].as_str(), one["task"].as_str()),
        )?;
    }
    if let Some(found) = ways::tell(tx, &project, &all)? {
        text.push_str(&format!("\n\n{found}"));
    }
    Ok(Some(text))
}

/// That is in this message now. Whoever erases what it is from finds it by this.
pub(super) fn told_in(tx: &Transaction<'_>, run: &str, message: &str) -> Result<()> {
    tx.execute(
        "UPDATE delegations SET told_in=? WHERE by_run=? AND told=1 AND told_in IS NULL AND result IS NOT NULL",
        (message, run),
    )?;
    Ok(())
}

/// Money and tokens that went into what `task`, or a part of it, had others do.
pub(super) fn spent(db: &Connection, task: &str) -> Result<(i64, i64)> {
    Ok(db
        .prepare_cached(&format!(
            "{BELOW} SELECT coalesce(sum(u.cost_microusd),0),coalesce(sum(coalesce(u.input_tokens,0)+coalesce(u.output_tokens,0)),0)
             FROM below JOIN usage_attempts u ON u.work_item_id=below.id
             JOIN work_items w ON w.id=below.id WHERE w.id<>?1 AND w.parent_id IS NOT ?1"
        ))?
        .query_row([task], |r| Ok((r.get(0)?, r.get(1)?)))?)
}

/// Who asked for `task`, who asked for that, and so on.
pub(super) fn above(db: &Connection, task: &str) -> Result<Vec<String>> {
    ids(
        db,
        "WITH RECURSIVE up(id) AS (SELECT by_work FROM delegations WHERE work_item_id=?1
           UNION SELECT d.by_work FROM delegations d JOIN up ON d.work_item_id=up.id) SELECT id FROM up",
        task,
    )
}

/// Whether nobody knows yet what the same action towards the same place did, in another run of this
/// Task or of work that belongs together with it. What it says there may be another text this time.
pub(super) fn unsettled(
    db: &Connection,
    (task, run): (&str, &str),
    action: &str,
    destination: &str,
) -> Result<bool> {
    let root = above(db, task)?.pop().unwrap_or_else(|| task.to_owned());
    Ok(db
        .prepare_cached(&format!(
            "{BELOW} SELECT 1 FROM below JOIN effect_receipts f ON f.work_item_id=below.id
             WHERE f.action=?2 AND f.destination=?3 AND f.run_id IS NOT ?4
               AND f.state IN ('pending','sending','unknown')"
        ))?
        .exists((root, action, destination, run))?)
}

pub(super) fn of(db: &Connection, task: &str) -> Result<Option<DelegatedBy>> {
    Ok(db
        .prepare_cached(
            "SELECT d.by_work,d.by_agent,d.until_at,d.wait<>'over',d.why,d.grant_id FROM delegations d WHERE d.work_item_id=?",
        )?
        .query_row([task], |r| {
            Ok(DelegatedBy {
                work_item_id: r.get(0)?,
                session_id: session::named(&r.get::<_, String>(1)?)
                    .ok_or(rusqlite::Error::InvalidQuery)?,
                until: r.get(2)?,
                waits: r.get(3)?,
                why: r.get(4)?,
                grant_id: r.get(5)?,
            })
        })
        .optional()?)
}

/// The code that `task` starts from, if somebody who had files of its own asked for it.
fn starts_from(db: &Connection, task: &str) -> Result<Option<StartsFrom>> {
    type Row = (
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
        Option<String>,
    );
    let row: Option<Row> = db
        .query_row(
            "SELECT d.by_work,d.files,o.root_path,h.root_path,w.project_id,w.title,o.repos_json FROM delegations d JOIN work_items w ON w.id=d.by_work
             JOIN project_hosts h ON h.project_id=w.project_id
             LEFT JOIN checkpoints c ON c.id=d.files LEFT JOIN workspaces k ON k.id=c.workspace_id LEFT JOIN checkouts o ON o.id=k.checkout_id
             WHERE d.work_item_id=?",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()?;
    let Some((by, files, checkout, root, project, title, repositories)) = row else {
        return Ok(None);
    };
    if let (Some(Way::Reads), Some(base)) = (ways::of(db, &by)?.0, ways::base(db, &by)?) {
        return Ok(Some(StartsFrom::Commit(base)));
    }
    let (Some(files), Some(checkout)) = (files, checkout) else {
        return refuse(
            "there is no snapshot of the files that this is about, so it does not start; ask for it again",
        );
    };
    let bad = |_| StoreError::Reconcile;
    Ok(Some(StartsFrom::Work(
        by.parse().map_err(bad)?,
        Box::new(Deliverable {
            title,
            project: (project.parse().map_err(|_| StoreError::Reconcile)?, root),
            checkout,
            repositories: (repositories.map(|all| serde_json::from_str(&all))).transpose()?,
            snapshot: files.parse().map_err(|_| StoreError::Reconcile)?,
            check: None,
            checked: false,
            passed: None,
        }),
    )))
}

fn request(turn: PhysicalSessionId, key: &str) -> String {
    format!("delegate/{turn}/{key}")
}

impl StorePool {
    pub(super) async fn delegated(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        asked: &Delegation,
    ) -> StoreResult<Delegated> {
        let (key, asked) = (key.to_owned(), asked.clone());
        let request = request(turn, &key);
        self.queued(move |tx| {
            let agent = "SELECT agent_id FROM physical_sessions WHERE id=?";
            let agent: String = tx.query_row(agent, [turn.to_string()], |r| r.get(0))?;
            super::talk::holds_up(tx, &agent, &request)
        })
        .await?;
        self.queued(move |tx| delegate(tx, turn, &key, &asked))
            .await
    }

    pub(super) async fn starts_at(&self, task: WorkItemId) -> StoreResult<Option<StartsFrom>> {
        self.reading(move |db| starts_from(db, &task.to_string()))
            .await
    }
}
