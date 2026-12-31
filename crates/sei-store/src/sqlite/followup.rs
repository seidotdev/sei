//! What comes after work that is done: the same once more, or something new that goes on from it. Its
//! Session, with what that knows and its files, is used again only where nothing speaks against it.
//! What was done and accepted stays as it is on record.
use super::{
    Result, StoreError, bots, branch, deliveries, graph, project::NOW, queue, race, results,
    runs::against, session,
};
use graph::LEAD_NOW;
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::AgentId,
    store::{GoOnFrom, GoesOn, LedTo, StoreResult},
};

const OVER: &str = "what this Session was for is done, so it takes no more input. Ask about it with \
    `sei session send --btw`, run the same again with `sei tasks run`, or have something new done \
    with `sei session continue`";

/// A Task of the Session `a` that is not closed.
const OPEN: &str = "SELECT o.id FROM work_items o WHERE o.bound_agent_id=a.id AND o.lifecycle IN ('open','parked')";

/// Refuse what would be work that no Task is there for.
pub(super) fn takes_input(db: &Connection, session: &str) -> Result<()> {
    let over: bool = db
        .prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM work_items WHERE bound_agent_id=a.id) AND NOT EXISTS({OPEN}) FROM agents a WHERE a.id=?"
        ))?
        .query_row([session], |r| r.get(0))?;
    match over {
        true => Err(StoreError::CannotRun(OVER)),
        false => Ok(()),
    }
}

/// The Task is closed. What still waits for its Session is kept, but starts nothing.
pub(super) fn closed(tx: &Transaction<'_>, task: &str) -> Result<()> {
    let session: Option<String> = tx.query_row(
        "SELECT bound_agent_id FROM work_items WHERE id=?",
        [task],
        |r| r.get(0),
    )?;
    let Some(session) = session else {
        return Ok(());
    };
    match takes_input(tx, &session) {
        Err(StoreError::CannotRun(_)) => {
            queue::pause(tx, session.parse().map_err(|_| StoreError::Reconcile)?)
        }
        other => other,
    }
}

/// A person has a Task that is done run once more. It is open again until they accept what that
/// brings. One that cannot be opened stays closed, which refuses the run.
pub(super) fn again(tx: &Transaction<'_>, id: &str) -> Result<()> {
    type Row = (Option<String>, bool, bool);
    let (is, candidate) = (race::IS.0, race::IN);
    let row: Option<Row> = tx
        .prepare_cached(&format!(
            "SELECT w.goal_id,w.parent_id IS w.goal_id,EXISTS(SELECT 1 FROM agents a WHERE a.id=w.bound_agent_id AND EXISTS({OPEN}))
             FROM work_items w WHERE w.id=? AND w.kind='task' AND w.lifecycle='completed' AND w.execution_mode<>'wake_bot'
               AND NOT ({is}) AND NOT ({candidate}) AND NOT EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id)
               AND NOT EXISTS(SELECT 1 FROM work_items u WHERE u.id IN (w.parent_id,w.goal_id) AND u.lifecycle<>'open')"
        ))?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((goal, whole, busy)) = row else {
        return Ok(());
    };
    if busy {
        return Err(StoreError::CannotRun(
            "its Session goes on with another Task now; finish or cancel that one first",
        ));
    }
    if let (Some(goal), true) = (&goal, whole) {
        graph::has_place(tx, goal, false)?;
    }
    // Whoever leads all of that now has to work there. Else it stays with who led it.
    let (lead, project): (Option<String>, Option<String>) = tx.query_row(
        &format!("SELECT {LEAD_NOW},project_id FROM work_items w WHERE id=?"),
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if let (Some(lead), Some(project)) = (lead, project)
        && !bots::allows(tx, &lead, &project)?
    {
        tx.execute("UPDATE work_items SET lead_named=1 WHERE id=?", [id])?;
    }
    tx.execute(
        &format!("UPDATE work_items SET lifecycle='open',updated_at={NOW} WHERE id=?"),
        [id],
    )?;
    // How it ends this time is news again.
    tx.execute("DELETE FROM told_results WHERE work_item_id=?", [id])?;
    Ok(())
}

/// Something new that goes on from `from`, a Task or a Session with one, towards `goal`: in which
/// Session, and why not in the one that there is. `apart`: somebody wants another one. `same`: they
/// want that one, also if its model has to read all of that anew.
pub(super) fn plan(
    db: &Connection,
    from: &str,
    goal: Option<&str>,
    apart: Option<&str>,
    same: bool,
) -> Result<GoesOn> {
    let task: String = db
        .prepare_cached(
            "SELECT w.id FROM work_items w WHERE w.kind='task' AND w.execution_mode<>'wake_bot' AND ?1 IN (w.id,w.bound_agent_id)
             ORDER BY w.lifecycle IN ('open','parked') DESC,(SELECT max(r.admitted_at) FROM runs r WHERE r.task_id=w.id) DESC,w.rowid DESC LIMIT 1",
        )?
        .query_row([from], |r| r.get(0))
        .optional()?
        .ok_or(StoreError::CannotRun(
            "no Task belongs to that; to go on in a Session of your own, just write to it",
        ))?;
    let children = "EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id)";
    let not = [
        (
            "w.lifecycle IN ('open','parked')",
            "that Task is still open, so say there what else you need: with `sei session send`, or `sei tasks edit` for \
             what it has to deliver",
        ),
        (children, "that Task is split up; name one of its parts"),
    ];
    if let Some(why) = against(db, &task, &not)? {
        return Err(StoreError::CannotRun(why));
    }
    type Row = (GoesOn, Option<String>, Option<String>);
    let (mut plan, session, lead): Row = db.query_row(
        &format!("SELECT w.id,iif(w.origin_role='owner',w.title,NULL),w.project_id,w.bound_agent_id,w.workspace_id,{LEAD_NOW},
           (SELECT g.id FROM work_items g WHERE g.id=coalesce(?2,w.goal_id) AND g.lifecycle='open'),
           w.way IS NULL AND w.lifecycle='completed' AND NOT EXISTS(SELECT 1 FROM effect_receipts f WHERE f.work_item_id=w.id
             AND f.action='{}' AND f.state='sent')
         FROM work_items w WHERE w.id=?1", deliveries::ACTION),
        (&task, goal),
        |r| {
            let id = |i: usize| r.get::<_, Option<String>>(i);
            let plan = GoesOn {
                from: r.get(0)?,
                title: r.get(1)?,
                project_id: id(2)?.and_then(|id| id.parse().ok()),
                goal_id: id(6)?.and_then(|id| id.parse().ok()),
                was_in: id(3)?.and_then(|id| session::named(&id)),
                session_id: None,
                workspace_id: id(4)?.and_then(|id| id.parse().ok()),
                lead: None,
                because: None,
                undelivered: r.get(7)?,
            };
            Ok((plan, id(3)?, id(5)?))
        },
    )?;
    if goal.is_some() && plan.goal_id.is_none() {
        graph::open_goal(db, goal.unwrap_or_default())?;
    }
    let project = plan.project_id.ok_or(StoreError::Conflict)?.to_string();
    // It stays with who led it, as long as that one can. Else it is for the project's coordinator.
    let lead = match lead {
        Some(lead) if bots::allows(db, &lead, &project)? && bots::listens(db, &lead).is_ok() => {
            Some(lead)
        }
        _ => db
            .query_row(
                "SELECT id FROM agents WHERE project_id=? AND bot_role='project_coordinator'",
                [&project],
                |r| r.get(0),
            )
            .optional()?,
    };
    plan.lead = lead.and_then(|id: String| id.parse().ok());
    let because = match (&session, apart) {
        (_, Some(why)) => Some(why.to_owned()),
        (None, _) => Some("it never ran".to_owned()),
        (Some(session), None) => match unfit(db, &task, session, &plan)? {
            None if !same => heavy(db, session)?,
            because => because,
        }
        .map(str::to_owned),
    };
    match because {
        None => plan.session_id = plan.was_in,
        because => (plan.because, plan.workspace_id) = (because, None),
    }
    Ok(plan)
}

/// Why something new for the Goal of `plan` cannot go on in this Session of the Task.
fn unfit(
    db: &Connection,
    task: &str,
    session: &str,
    plan: &GoesOn,
) -> Result<Option<&'static str>> {
    let (outside, heard) = (results::OUTSIDE, results::HEARD);
    let reasons = [
        (
            "w.goal_id IS NULL OR ?3 IS NULL OR w.goal_id<>?3 OR (SELECT r.nearest_goal FROM runs r WHERE r.agent_id=?2 ORDER BY r.rowid DESC LIMIT 1) IS NOT ?3",
            "the two do not work towards the same Goal",
        ),
        (
            "w.lifecycle<>'completed'",
            "what it did before was given up",
        ),
        (
            "w.way IS NOT NULL",
            "it only looked into something, and has no files of its own",
        ),
        (outside, "it holds what somebody outside wrote"),
        (
            heard,
            "it heard from one that holds what somebody outside wrote",
        ),
        (
            "a.deleted_at IS NOT NULL OR a.project_id IS NOT w.project_id",
            "it is gone",
        ),
        (
            "a.parent_agent_id IS NOT ?4 OR a.legacy_isolated=1",
            "the Bot that leads the new work did not make it",
        ),
        (
            &format!("EXISTS({OPEN})"),
            "it goes on with another Task now",
        ),
        (
            "a.status NOT IN ('idle','error','archived') OR EXISTS(SELECT 1 FROM work_items o WHERE o.active_agent_id=a.id)",
            "it is at work",
        ),
        (
            "NOT EXISTS(SELECT 1 FROM workspaces k WHERE k.id=a.workspace_id AND k.archived_at IS NULL AND k.deleted_at IS NULL)",
            "its files were put away",
        ),
    ];
    let mut cases = String::new();
    for (at, (holds, _)) in reasons.iter().enumerate() {
        cases.push_str(&format!(" WHEN {holds} THEN {at}"));
    }
    let goal = plan.goal_id.map(|id| id.to_string());
    let lead = plan.lead.map(|id| id.to_string());
    let found: Option<u8> = db
        .prepare_cached(&format!(
            "SELECT CASE{cases} END FROM work_items w JOIN agents a ON a.id=?2 WHERE w.id=?1"
        ))?
        .query_row((task, session, goal, lead), |r| r.get(0))?;
    Ok(match found {
        Some(at) => Some(reasons[usize::from(at)].1),
        None if branch::unseen(db, session)? => Some("nobody saw how its last turn ended"),
        None => None,
    })
}

/// Why a new Session takes less of what the user pays for than this one, which could go on. A model
/// reads all of its context at every turn, and at a small part of the price only while its provider
/// still keeps that.
// shortcut: how long that is was measured for these two on one machine; measure again when a
// provider changes it, and for others once somebody runs them a lot.
fn heavy(db: &Connection, session: &str) -> Result<Option<&'static str>> {
    let reasons = [
        "it has been idle for so long that its model would read all it holds anew",
        "it holds a lot already, which its model would read again at every step",
    ];
    let found: Option<u8> = db
        .prepare_cached(
            "SELECT CASE WHEN (julianday('now')-julianday(p.updated_at))*86400>CASE p.provider WHEN 'codex' THEN 3600 ELSE 300 END THEN 0
               WHEN u.context_tokens>100000 THEN 1 END
             FROM physical_sessions p LEFT JOIN usage_attempts u ON u.attempt_id=p.id WHERE p.agent_id=? ORDER BY p.ordinal DESC LIMIT 1",
        )?
        .query_row([session], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(found.map(|at| reasons[usize::from(at)]))
}

/// `own` was just made to go on from `on`.
pub(super) fn begin(
    tx: &Transaction<'_>,
    own: &str,
    from: &str,
    goal: Option<&str>,
    on: &GoOnFrom,
) -> Result<()> {
    let apart = on.apart.then_some("another one was asked for");
    let plan = plan(tx, from, goal, apart, on.same)?;
    if let Some(lead) = plan.lead {
        tx.execute(
            // Named only where that is another one than whoever leads what this is a part of.
            "UPDATE work_items SET owner_agent_id=?1,
               lead_named=parent_id IS NULL OR (SELECT p.owner_agent_id FROM work_items p WHERE p.id=work_items.parent_id) IS NOT ?1 WHERE id=?2",
            (lead.to_string(), own),
        )?;
    }
    if let (Some(session), Some(workspace)) = (plan.session_id, plan.workspace_id) {
        tx.execute(
            "UPDATE work_items SET bound_agent_id=?,workspace_id=? WHERE id=?",
            (session.agent().to_string(), workspace.to_string(), own),
        )?;
    }
    Ok(())
}

/// What goes on from this Task, or from any that this Session did.
pub(super) fn led_to(db: &Connection, from: &str) -> Result<Vec<LedTo>> {
    let mut query = db.prepare_cached(
        "SELECT n.id,iif(n.origin_role='owner',n.title,NULL),n.bound_agent_id FROM work_items w
         JOIN work_origins x ON x.kind='work' AND x.began=1 AND x.ref=w.id JOIN work_items n ON n.id=x.work_item_id
         WHERE ?1 IN (w.id,w.bound_agent_id) AND n.kind='task' AND n.parent_id IS NOT w.id AND json_extract(n.work_refs_json,'$.goes_on')=1
         ORDER BY n.created_at,n.id",
    )?;
    let rows = query.query_map([from], |r| {
        Ok(LedTo {
            work_item_id: r.get(0)?,
            title: r.get(1)?,
            session_id: r
                .get::<_, Option<String>>(2)?
                .and_then(|id| session::named(&id)),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl super::StorePool {
    pub(super) async fn planned(
        &self,
        from: String,
        goal: Option<String>,
        apart: Option<String>,
        same: bool,
    ) -> StoreResult<GoesOn> {
        self.reading(move |db| plan(db, &from, goal.as_deref(), apart.as_deref(), same))
            .await
    }

    pub(super) async fn went_on_in(&self, session: AgentId) -> StoreResult<Vec<LedTo>> {
        self.reading(move |db| led_to(db, &session.to_string()))
            .await
    }
}
