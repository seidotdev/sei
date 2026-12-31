//! Who has to follow up on what came back, and by when. A duty hangs on a Goal or on the Task that
//! was split up, never on a run of its own. Its row is also what wakes the lead, so neither a
//! restart nor a late result can lose it or do it twice.
mod wait;

use super::{
    Result, StoreError, StorePool, authorization, bots, feed, graph, handoff, limits, origins,
    patrols,
    pool::Accounts,
    project::{NOW, new_id},
    queue,
    runs::{self, Check},
    scope, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    event::Outcome,
    id::{AgentId, GateId, PhysicalSessionId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{
        Beside, BesideEnd, DutyStore, DutyWait, DutyWake, GoOn, Heard, LookLater, Looking,
        StoreCaller, StoreResult, WaitOrigin, Within, Woken,
    },
};
use serde_json::json;
use std::{sync::LazyLock, time::Duration};

pub(super) use wait::{PROMISE, given_up, waits};

const BLIND: &str = "its Bot may not see any more what this was about; let another Bot lead the work, or deny it, and nobody waits for it any longer";

/// How long a lead has.
// shortcut: a guess; measure how long they take in real use before it is changed.
const TIME: i64 = 30 * 60 * 1000;
const AFTER: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now',(30<<deliveries)||' seconds')";
/// Woken as often as it gets, and still not taken.
pub(super) const IN_VAIN: &str = "(d.deliveries>=5 AND d.admitted_ref IS NULL)";
pub(super) const HELD: &str = "(d.id IN (SELECT id FROM held_duties))";

fn watch(tx: &Transaction<'_>, key: &str, item: &str, tasks: &[WorkItemId]) -> Result<String> {
    const METHOD: &str = "duty.watch";
    if key.trim().is_empty() || tasks.is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let caller = session::caller_key(tx, &StoreCaller::Host)?;
    let digest = canonical_content_sha256(&json!({ "item": item, "tasks": tasks }))?;
    if let Some(prior) = session::prior_receipt(tx, &caller, key, METHOD, &digest)? {
        return Ok(serde_json::from_str(&prior)?);
    }
    let lead: Option<Option<String>> = tx
        .query_row(
            "SELECT owner_agent_id FROM work_items WHERE id=? AND lifecycle='open' AND execution_mode<>'wake_bot'",
            [item],
            |r| r.get(0),
        )
        .optional()?;
    let lead =
        (lead.flatten()).ok_or(StoreError::CannotRun("no Bot leads this, or it is closed"))?;
    let members = json!(tasks).to_string();
    let strangers: bool = tx.query_row(
        "WITH RECURSIVE down(id) AS (
           SELECT id FROM work_items WHERE parent_id=?1
           UNION SELECT c.id FROM work_items c JOIN down ON c.parent_id=down.id)
         SELECT EXISTS(SELECT 1 FROM json_each(?2) WHERE value NOT IN (SELECT id FROM down))",
        (item, &members),
        |r| r.get(0),
    )?;
    if strangers {
        return Err(StoreError::CannotRun(
            "a batch is of parts of the Task, or of Tasks of the Goal",
        ));
    }
    let batch = batch_of(tx, item, &lead, &members)?;
    session::receipt(tx, &caller, key, METHOD, &digest, &batch)?;
    Ok(batch)
}

/// Refuse a run in a batch that does not wait for the Task.
pub(super) fn expects(tx: &Transaction<'_>, batch: &str, task: &str) -> Result<()> {
    let waits = tx
        .prepare(
            "SELECT 1 FROM coordination_duties d JOIN json_each(d.members_json) m ON m.value=?2
             WHERE d.batch_id=?1 AND d.status='watching_batch' AND d.duty_kind='batch_fanin'",
        )?
        .exists((batch, task))?;
    match waits {
        true => Ok(()),
        false => Err(StoreError::CannotRun(
            "the batch does not wait for this Task",
        )),
    }
}

/// The batch of a run that a lead has started. All that it has under way for the same Task or Goal
/// is one batch. A Task that is part of nothing, or of what another Bot leads, is waited for by
/// nobody: its run is a batch of its own, of which its lead only hears when it fails.
pub(super) fn sent_out(tx: &Transaction<'_>, task: &str, run: &str) -> Result<String> {
    let whole: Option<(String, String)> = tx
        .query_row(
            "SELECT g.id,g.owner_agent_id FROM work_items w JOIN work_items g ON g.id=w.parent_id
             WHERE w.id=? AND g.lifecycle='open' AND g.execution_mode<>'wake_bot' AND g.owner_agent_id=w.owner_agent_id",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((whole, lead)) = whole else {
        return Ok(run.to_owned());
    };
    let under_way = tx
        .query_row(
            &format!("UPDATE coordination_duties SET updated_at={NOW},members_json=iif(
               EXISTS(SELECT 1 FROM json_each(members_json) WHERE value=?2),members_json,json_insert(members_json,'$[#]',?2))
             WHERE id=(SELECT id FROM coordination_duties WHERE work_item_id=?1 AND lead_agent_id=?3 AND duty_kind='batch_fanin'
               AND status='watching_batch' ORDER BY created_at DESC,id DESC LIMIT 1) RETURNING batch_id"),
            (&whole, task, &lead),
            |r| r.get(0),
        )
        .optional()?;
    match under_way {
        Some(batch) => Ok(batch),
        None => batch_of(tx, &whole, &lead, &json!([task]).to_string()),
    }
}

fn batch_of(tx: &Transaction<'_>, item: &str, lead: &str, members: &str) -> Result<String> {
    let batch = format!("bat_{}", ulid::Ulid::generate());
    tx.execute(
        &format!("INSERT INTO coordination_duties(id,work_item_id,batch_id,lead_agent_id,status,members_json,created_at,updated_at)
         VALUES(?,?,?,?,'watching_batch',?,{NOW},{NOW})"),
        (format!("dty_{}", ulid::Ulid::generate()), item, &batch, lead, members),
    )?;
    Ok(batch)
}

/// Wake the lead, whose time starts now unless its clock stands still.
pub(super) fn wake(tx: &Transaction<'_>, duty: &str, why: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE coordination_duties SET status='awaiting_fulfillment',wake_reason=?,deliveries=0,woken_at={NOW},next_delivery_at={NOW},
           admitted_ref=NULL,read_at=NULL,go_at=NULL,light_at=NULL,fulfillment_kind=NULL,fulfillment_ref=NULL,deadline_at=NULL,left_ms=?,updated_at={NOW} WHERE id=?"),
        (why, TIME, duty),
    )?;
    Ok(())
}

/// A run ended. Only one that was sent out in a batch concerns anybody but the Task itself.
pub(super) fn ended(tx: &Transaction<'_>, run: &str, outcome: &str) -> Result<()> {
    let of: Option<(String, String)> = tx
        .query_row(
            "SELECT task_id,dispatch_batch_id FROM runs WHERE id=? AND dispatch_batch_id IS NOT NULL",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((task, batch)) = of else {
        return Ok(());
    };
    if matches!(outcome, "failed" | "faulted") {
        let id = format!("dty_{}", ulid::Ulid::generate());
        let new = tx.execute(
            &format!("INSERT OR IGNORE INTO coordination_duties(id,work_item_id,batch_id,duty_kind,trigger_item_id,trigger_key,lead_agent_id,status,created_at,updated_at)
             SELECT ?1,w.id,r.dispatch_batch_id,'exception',?2,r.id||'/'||r.attempt_no,w.owner_agent_id,'watching_batch',{NOW},{NOW}
             FROM runs r LEFT JOIN coordination_duties d ON d.batch_id=r.dispatch_batch_id AND d.duty_kind='batch_fanin'
             JOIN work_items w ON w.id=coalesce(d.work_item_id,r.task_id) AND w.lifecycle IN ('open','parked') AND w.owner_agent_id IS NOT NULL
             WHERE r.id=?3"),
            (&id, &task, run),
        )?;
        if new > 0 {
            wake(tx, &id, &format!("a run of the Task {task} failed"))?;
        }
    }
    settle(tx, "d.batch_id=?1", &batch)
}

/// A Task was delivered or given up, so nobody waits for a run of it any more.
pub(super) fn closed(tx: &Transaction<'_>, task: &str) -> Result<()> {
    let member = "d.id IN (SELECT o.id FROM coordination_duties o,json_each(o.members_json) m
        WHERE o.status='watching_batch' AND o.duty_kind='batch_fanin' AND m.value=?1)";
    settle(tx, member, task)
}

/// Wake the leads of the batches `which` that nothing is missing from. What is only held, or tried
/// again, is still missing. This happens once: a batch that was settled is not watched any more.
fn settle(tx: &Transaction<'_>, which: &str, id: &str) -> Result<()> {
    // By the Task: with `+`, SQLite does not go through all runs of the batch for each of them.
    const RUNS: &str = "runs r WHERE r.task_id=w.id AND +r.dispatch_batch_id=d.batch_id";
    let back: Vec<String> = tx
        .prepare(&format!(
            "SELECT d.id FROM coordination_duties d WHERE d.status='watching_batch' AND d.duty_kind='batch_fanin' AND {which}
             AND NOT EXISTS(SELECT 1 FROM json_each(d.members_json) m JOIN work_items w ON w.id=m.value
               WHERE EXISTS(SELECT 1 FROM {RUNS} AND r.outcome IS NULL)
                 OR (NOT EXISTS(SELECT 1 FROM {RUNS}) AND {}))",
            graph::UNDONE
        ))?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for duty in back {
        wake(tx, &duty, "all of the batch came back")?;
    }
    Ok(())
}

/// A person took the Task over again. What its lead did not follow up on by now is part of what it
/// reads after the next hand-back: returns where that starts.
pub(super) fn taken_over(tx: &Transaction<'_>, task: &str) -> Result<Option<i64>> {
    let open = "work_item_id=? AND trigger_key LIKE 'handback/%' AND status IN ('awaiting_fulfillment','escalated')";
    let since = tx.query_row(
        &format!("SELECT min(since_seq) FROM coordination_duties WHERE {open}"),
        [task],
        |r| r.get(0),
    )?;
    tx.execute(
        &format!("UPDATE coordination_duties SET status='cancelled',updated_at={NOW} WHERE {open}"),
        [task],
    )?;
    Ok(since)
}

/// A person gave the Task back. Its lead looks at what happened since `since` before it goes on. A
/// lead that has no harness cannot, and then the Task is simply free again.
pub(super) fn given_back(tx: &Transaction<'_>, task: &str, held: &str, since: i64) -> Result<()> {
    let lead: Option<String> = tx.query_row(
        "SELECT owner_agent_id FROM work_items WHERE id=?",
        [task],
        |r| r.get(0),
    )?;
    match lead.map(|lead| handoff::choice(tx, &lead)) {
        None | Some(Err(StoreError::Conflict)) => return Ok(()),
        Some(choice) => choice?,
    };
    let id = format!("dty_{}", ulid::Ulid::generate());
    let new = tx.execute(
        &format!("INSERT INTO coordination_duties(id,work_item_id,batch_id,duty_kind,trigger_item_id,trigger_key,since_seq,lead_agent_id,status,created_at,updated_at)
         SELECT ?1,w.id,?2,'exception',w.id,'handback/'||?2,?3,w.owner_agent_id,'watching_batch',{NOW},{NOW}
         FROM work_items w WHERE w.id=?4 AND w.owner_agent_id IS NOT NULL"),
        (&id, held, since, task),
    )?;
    if new > 0 {
        wake(tx, &id, "a person gave the Task back")?;
    }
    Ok(())
}

/// A person changed what holds for `item`. Whoever leads it, waits for it or works towards it is
/// told once, through an item of its own. All others see it when they look at the board.
pub(super) fn changed(tx: &Transaction<'_>, item: &str, what: &str) -> Result<()> {
    let (kind, project): (String, Option<String>) = tx.query_row(
        "SELECT kind,project_id FROM work_items WHERE id=?",
        [item],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let affected: Vec<(String, String)> = tx
        .prepare_cached(
            "SELECT w.owner_agent_id,CASE WHEN max(w.id=?1) THEN ?1 ELSE min(w.id) END
             FROM work_items w JOIN agents a ON a.id=w.owner_agent_id AND a.deleted_at IS NULL AND a.model_config_json<>'{}'
             WHERE w.lifecycle='open' AND w.cancel_at IS NULL AND w.plan_status='ready' AND w.execution_mode<>'wake_bot'
               AND (w.id=?1 OR w.goal_id=?1 OR w.parent_id=?1 OR w.id IN (SELECT goal_id FROM work_items WHERE id=?1)
                 OR w.id IN (SELECT task_id FROM work_item_edges WHERE depends_on_id=?1))
             GROUP BY w.owner_agent_id",
        )?
        .query_map([item], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (lead, own) in affected {
        // It learns nothing of a project it does not work in, except that this concerns it.
        let named = match &project {
            Some(project) if !bots::allows(tx, &lead, project)? => "work it depends on".into(),
            _ => format!("the {kind} {item}"),
        };
        look_once(
            tx,
            item,
            &own,
            &lead,
            &format!("a person changed {named}: {what}"),
        )?;
    }
    Ok(())
}

/// `part` is the first that its whole was split up into. What waits for the whole now waits for all of
/// its parts, so whoever leads that looks at it again.
pub(super) fn split_up(tx: &Transaction<'_>, part: &str) -> Result<()> {
    let after: Vec<(String, String, String)> = tx
        .prepare_cached(
            "SELECT p.id,min(w.id),w.owner_agent_id FROM work_items c JOIN work_items p ON p.id=c.parent_id
             JOIN work_item_edges e ON e.depends_on_id=p.id JOIN work_items w ON w.id=e.task_id
             JOIN agents a ON a.id=w.owner_agent_id AND a.deleted_at IS NULL AND a.model_config_json<>'{}'
             WHERE c.id=?1 AND w.lifecycle='open' AND w.cancel_at IS NULL AND w.plan_status='ready'
               AND (p.kind='task' OR EXISTS(SELECT 1 FROM runs r WHERE r.task_id=p.id))
               AND NOT EXISTS(SELECT 1 FROM work_items o WHERE o.parent_id=p.id AND o.id<>c.id AND o.plan_status NOT IN ('draft','rejected'))
             GROUP BY w.owner_agent_id",
        )?
        .query_map([part], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (whole, own, lead) in after {
        let why =
            "what it waits for was split up, and is finished only when all the parts of that are";
        look_once(tx, &whole, &own, &lead, why)?;
    }
    Ok(())
}

/// Its lead wanted it reviewed, and there is an answer.
pub(super) fn reviewed(tx: &Transaction<'_>, item: &str) -> Result<()> {
    let lead: Option<String> = tx
        .query_row(
            "SELECT owner_agent_id FROM work_items WHERE id=? AND lifecycle='open' AND cancel_at IS NULL AND origin_role='owner'",
            [item],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    match lead {
        Some(lead) => look_once(
            tx,
            item,
            item,
            &lead,
            "the review that you asked for is there",
        ),
        None => Ok(()),
    }
}

/// Nothing in it is open any more, and nobody held all of it together against what was wanted.
pub(super) fn over(tx: &Transaction<'_>, item: &str, lead: &str) -> Result<()> {
    look_once(tx, item, item, lead, "all of its parts are over")
}

/// Have `lead` look at `own` once because of `item`.
fn look_once(tx: &Transaction<'_>, item: &str, own: &str, lead: &str, why: &str) -> Result<()> {
    let id = format!("dty_{}", ulid::Ulid::generate());
    let new = tx.execute(
            &format!("INSERT INTO coordination_duties(id,work_item_id,batch_id,duty_kind,trigger_item_id,trigger_key,lead_agent_id,status,created_at,updated_at)
             SELECT ?1,?2,?1,'exception',?3,'changed/'||?1,?4,'watching_batch',{NOW},{NOW}
             -- It has not even been told of the last one.
             WHERE NOT EXISTS(SELECT 1 FROM coordination_duties d WHERE d.work_item_id=?2 AND d.lead_agent_id=?4 AND d.wake_reason=?5
               AND d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL)"),
            (&id, own, item, lead, why),
        )?;
    if new > 0 {
        wake(tx, &id, why)?;
    }
    Ok(())
}

/// What nobody waits for an answer to, and was not found to need the lead's own conversation.
static LIGHT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "(d.light_at IS NULL AND (d.duty_kind='patrol' OR (d.duty_kind='follow_up' AND d.origin_kind='bot' AND {FAILED} IS NULL)))"
    )
});
/// Most that one such look is for.
const TOGETHER: usize = 8;
/// How long it waits, in seconds, if nobody knows until when it has to.
const LATER: i64 = 15 * 60;

/// It is looked at in so many seconds, and until then its lead is not late.
fn put_off(tx: &Transaction<'_>, duty: &str, seconds: i64) -> Result<()> {
    tx.execute(
        "UPDATE coordination_duties SET read_at=NULL,next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now',?2||' seconds'),
           deadline_at=iif(deadline_at IS NULL,NULL,strftime('%Y-%m-%dT%H:%M:%fZ','now',?3||' seconds')) WHERE id=?1",
        (duty, seconds, seconds + TIME / 1000),
    )?;
    Ok(())
}

fn beside(tx: &Transaction<'_>, busy: &[AgentId], accounts: &Accounts) -> Result<Vec<Beside>> {
    wait::due(tx)?;
    let due = format!(
        "d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL AND NOT {IN_VAIN} AND d.next_delivery_at<={NOW} AND NOT {HELD} AND {}",
        *LIGHT
    );
    let leads: Vec<String> = tx
        .prepare(&format!(
            "SELECT DISTINCT d.lead_agent_id FROM coordination_duties d WHERE {due} AND d.lead_agent_id NOT IN (SELECT value FROM json_each(?)) LIMIT 64"
        ))?
        .query_map([serde_json::to_string(busy)?], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut looks = Vec::new();
    for lead in leads {
        let choice = match handoff::choice(tx, &lead) {
            // It keeps its deadline, and a person is asked after that.
            Err(StoreError::Conflict) => continue,
            choice => choice?,
        };
        // The others are looked at next.
        let Some((within, duties)) = apart(tx, &lead, &due, TOGETHER)?.into_iter().next() else {
            continue;
        };
        if !matches!(choice.provider.as_str(), "codex" | "claude") {
            // It cannot be asked without its tools.
            for duty in &duties {
                itself(tx, duty)?;
            }
            continue;
        }
        let (harness, model) = (&choice.provider, choice.model.as_deref());
        let until = limits::waits(tx, &accounts.lanes, None, harness, model, accounts.keeps)?;
        if let Some(until) = until {
            let rest = until - limits::now(tx)?;
            for duty in &duties {
                put_off(tx, duty, rest.max(1))?;
            }
            continue;
        }
        let at: String = tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?;
        let ids = serde_json::to_string(&duties)?;
        tx.execute(
            "UPDATE coordination_duties SET read_at=? WHERE id IN (SELECT value FROM json_each(?))",
            (&at, &ids),
        )?;
        let within = scope::read(within.as_deref())?;
        looks.push(Beside {
            duties: told_of(
                tx,
                "d.lead_agent_id=?1 AND d.id IN (SELECT value FROM json_each(?2))",
                (&lead, &ids),
                &within,
            )?,
            lead: lead.parse().map_err(|_| StoreError::Reconcile)?,
            at,
            within,
        });
    }
    Ok(looks)
}

/// What is `due` for `lead`, by what it may know of together, and the longest due first. What it may not
/// know of now is not there: it keeps its deadline, and a person is asked after that.
fn apart(
    tx: &Transaction<'_>,
    lead: &str,
    due: &str,
    most: usize,
) -> Result<Vec<(Option<String>, Vec<String>)>> {
    let rows: Vec<(String, String)> = tx
        .prepare(&format!(
            "SELECT d.id,d.work_item_id FROM coordination_duties d WHERE {due} AND d.lead_agent_id=? ORDER BY d.next_delivery_at,d.id"
        ))?
        .query_map([lead], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all: Vec<(Option<String>, Vec<String>)> = Vec::new();
    for (duty, item) in rows {
        let within = match scope::to_wake(tx, lead, &item)? {
            None => None,
            Some(None) => continue,
            Some(within) => within,
        };
        match all.iter_mut().find(|(of, _)| *of == within) {
            Some((_, duties)) if duties.len() < most => duties.push(duty),
            Some(_) => {}
            None => all.push((within, vec![duty])),
        }
    }
    Ok(all)
}

/// The lead's own conversation looks at it now.
fn itself(tx: &Transaction<'_>, duty: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE coordination_duties SET light_at={NOW},read_at=NULL,next_delivery_at={NOW} WHERE id=?"),
        [duty],
    )?;
    Ok(())
}

fn beside_over(tx: &Transaction<'_>, look: &Beside, end: &BesideEnd) -> Result<()> {
    for duty in &look.duties {
        let duty = duty.duty_id.as_str();
        let found: Option<(bool, String, bool)> = tx
            .query_row(
                &format!(
                    "SELECT d.duty_kind='patrol',d.work_item_id,{HELD} FROM coordination_duties d
                     WHERE d.id=? AND d.lead_agent_id=? AND d.read_at=? AND d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL AND {}",
                    *LIGHT
                ),
                (duty, look.lead.to_string(), &look.at),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        // It was given up, or passed on to another lead, meanwhile.
        let Some((check, item, held)) = found else {
            continue;
        };
        match end {
            // Whatever holds it also ended the look.
            BesideEnd::Failed(_) | BesideEnd::NotNow if held => put_off(tx, duty, 0)?,
            BesideEnd::NotNow => put_off(tx, duty, LATER)?,
            BesideEnd::Failed(why) if check => patrols::failed(tx, duty, &item, why)?,
            BesideEnd::Failed(_) => {
                tx.execute(
                    &format!("UPDATE coordination_duties SET read_at=NULL,deliveries=deliveries+1,next_delivery_at={AFTER} WHERE id=?"),
                    [duty],
                )?;
            }
            BesideEnd::Looked { needs } => {
                if check {
                    patrols::works(tx, &item)?;
                }
                let nothing = match needs.iter().any(|id| id == duty) {
                    true => None,
                    false if check => nothing_new(tx, duty, "beside")?,
                    false => wait::nothing_new(tx, duty, "beside")?,
                };
                match nothing {
                    Some(seen) => follow(tx, duty, "summary", &seen)?,
                    None => itself(tx, duty)?,
                }
            }
        }
    }
    Ok(())
}

fn wake_leads(tx: &Transaction<'_>) -> Result<Vec<DutyWake>> {
    wait::due(tx)?;
    left_behind(tx)?;
    shown(tx, None)?;
    let due = format!(
        "d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL AND NOT {IN_VAIN} AND d.next_delivery_at<={NOW} AND NOT {HELD} AND NOT {}",
        *LIGHT
    );
    let leads: Vec<String> = tx
        .prepare(&format!(
            "SELECT DISTINCT d.lead_agent_id FROM coordination_duties d WHERE {due} LIMIT 64"
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut woken = Vec::new();
    for lead in leads {
        for (within, duties) in apart(tx, &lead, &due, 16)? {
            // One that cannot take it now keeps its deadline, and a person is asked after that.
            if let Some(item) = queue::wake(tx, &lead, within.as_deref())? {
                woken.extend(tell(tx, &item, &duties)?);
            }
        }
    }
    Ok(woken)
}

/// These go with the one input `item`.
fn tell(tx: &Transaction<'_>, item: &str, duties: &[String]) -> Result<Vec<DutyWake>> {
    type Row = (String, String, String, String, Option<String>);
    let rows: Vec<Row> = tx
        .prepare(&format!(
            "UPDATE coordination_duties SET admitted_ref=?1,read_at=NULL,go_at=NULL,fulfillment_kind=NULL,fulfillment_ref=NULL,deliveries=deliveries+1,next_delivery_at={AFTER}
             WHERE id IN (SELECT value FROM json_each(?2)) RETURNING id,lead_agent_id,work_item_id,batch_id,trigger_key"
        ))?
        .query_map((item, serde_json::to_string(duties)?), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    (rows.into_iter())
        .map(|(duty_id, lead, work_item_id, batch_id, trigger)| {
            Ok(DutyWake {
                duty_id,
                lead: lead.parse().map_err(|_| StoreError::Reconcile)?,
                work_item_id,
                batch_id,
                run_id: (trigger.as_deref())
                    .and_then(|t| t.split('/').next().filter(|id| id.starts_with("run_")))
                    .map(str::to_owned),
            })
        })
        .collect()
}

/// Bind a delivery to its physical turn. A different lead or a revoked source fences it.
macro_rules! taken {
    ($status:literal) => {
        concat!(
            $status,
            " AND d.suspended_reason IS NULL AND d.lead_agent_id=?1
        AND (d.duty_kind<>'follow_up' OR EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=d.id))
        AND d.admitted_ref IN (
          SELECT q.id FROM agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id
          WHERE q.agent_id=?1 AND q.origin_host=1 AND e.physical_session_id=?2)"
        )
    };
}

pub(super) const OF_TURN: &str = taken!("d.status='awaiting_fulfillment'");
/// The Task whose run failed, also after its duty was handed over to wait for something.
const FAILED: &str =
    "coalesce(iif(d.trigger_key LIKE 'run_%',d.trigger_item_id,NULL),d.watch_json->>'$.failed')";
const INCLUDING_WAITS: &str =
    taken!("(d.status='awaiting_fulfillment' OR d.fulfillment_kind='wait')");

/// What the lead read in the turn `?2` and named as dealt with by what it says, unless its Task goes
/// on instead.
const NAMED: &str = "d.read_at IS NOT NULL AND d.go_at IS NULL AND d.fulfillment_kind='summary' AND d.fulfillment_ref IS NULL";

/// What the lead `d.lead_agent_id` suggested or asked, `?3`, if it did so in the turn `?2`, after it had read
/// about the duty `d`, or for this very check, about the same work, and somebody can still answer it or it
/// may start.
const ABOUT: &str = "(EXISTS(SELECT 1 FROM work_items s JOIN work_items w ON w.id=d.work_item_id
      WHERE s.id=?3 AND s.lifecycle='open' AND s.cancel_at IS NULL AND s.plan_status IN ('draft','ready')
        AND ((s.proposed_in=?2 AND EXISTS(SELECT 1 FROM json_each(s.work_refs_json,'$.after') WHERE value=d.id)) OR (d.duty_kind='patrol' AND s.plan_status='draft' AND EXISTS(SELECT 1 FROM json_each(d.members_json) WHERE value=s.id)))
        AND CASE WHEN s.goal_id IS NULL THEN s.project_id IN (SELECT o.project_id FROM work_items o WHERE w.id IN (o.id,o.goal_id,o.parent_id))
          ELSE s.goal_id IN (w.id,w.goal_id) END)
    OR EXISTS(SELECT 1 FROM gates q JOIN work_items w ON w.id=d.work_item_id
      WHERE q.id=?3 AND q.agent_id=d.lead_agent_id AND q.status='pending' AND q.payload_json->>'$.duty_id' IS NULL
        AND EXISTS(SELECT 1 FROM rpc_idempotency_receipts c WHERE c.caller_key=?1 AND c.method='feed.report_conflict'
          AND substr(c.idempotency_key,1,length(?2)+1)=?2||':' AND c.response_json=json_quote(q.id))
        AND (q.work_item_id IN (w.id,w.goal_id) OR EXISTS(SELECT 1 FROM json_tree(q.payload_json,'$.conflict') WHERE atom IN (w.id,w.goal_id)))))";

/// What the duty `d` was named with waits until there is room for it to start.
const STARTS: &str = "(d.admitted_ref IS NOT NULL AND EXISTS(SELECT 1 FROM work_items s WHERE s.id=d.fulfillment_ref AND s.lifecycle='open' AND s.plan_status='ready'))";

/// A turn of `agent` ended. What it named as dealt with is followed up on, and a Task that it said
/// goes on starts next. All else that it was woken for is given to it again.
pub(super) fn turn_ended(
    tx: &Transaction<'_>,
    agent: AgentId,
    turn: PhysicalSessionId,
    outcome: Outcome,
) -> Result<()> {
    let of = (agent.to_string(), turn.to_string());
    let succeeded = outcome == Outcome::Succeeded;
    // What stands for itself counts also after a turn that failed. A check was then not made.
    let shows = "d.fulfillment_ref IS NOT NULL AND (?3 OR d.duty_kind<>'patrol')";
    if succeeded {
        let named: Vec<(String, String, Option<String>)> = tx
            .prepare_cached(&format!(
                "SELECT d.id,d.duty_kind,{FAILED} FROM coordination_duties d
                 WHERE {OF_TURN} AND {NAMED} ORDER BY d.duty_kind='patrol'"
            ))?
            .query_map((&of.0, &of.1), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let said: Option<String> = tx
            .query_row(
                "SELECT id FROM timeline_events WHERE agent_id=? AND physical_session_id=? AND kind='message.assistant'
                 AND subagent_key IS NULL ORDER BY seq DESC LIMIT 1",
                (&of.0, &of.1),
                |r| r.get(0),
            )
            .optional()?;
        let mut dealt: bool = tx.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM coordination_duties d WHERE {INCLUDING_WAITS} AND (d.go_at IS NOT NULL OR ({shows})))"),
            (&of.0, &of.1, true),
            |r| r.get(0),
        )?;
        for (duty, kind, failed) in named {
            let how = match (&said, failed) {
                // It still needs somebody, whatever was said about it.
                (Some(_), Some(task)) if still_fails(tx, &task)? => {
                    feed::answerable(tx, &task)?.then_some(("escalation", task))
                }
                (Some(said), _) => Some(("summary", said.clone())),
                (None, _) if kind == "patrol" => {
                    nothing_new(tx, &duty, &of.1)?.map(|seen| ("summary", seen))
                }
                (None, _) => wait::nothing_new(tx, &duty, &of.1)?.map(|seen| ("summary", seen)),
            };
            if let Some((kind, by)) = how {
                follow(tx, &duty, kind, &by)?;
                wait::too_late(tx, &duty)?;
                dealt = true;
            }
        }
        // What did not fit into one look is no failed delivery, and comes at once after a turn that
        // dealt with some of what it was shown.
        if dealt {
            tx.execute(
                &format!(
                    "UPDATE coordination_duties SET deliveries=deliveries-1,next_delivery_at={NOW} WHERE id IN (
                       SELECT d.id FROM coordination_duties d WHERE {OF_TURN} AND d.read_at IS NULL AND d.go_at IS NULL)"
                ),
                (&of.0, &of.1),
            )?;
        }
    }
    if outcome == Outcome::Unknown {
        // Nobody saw whether it still looks, so nobody looks again before a person says so.
        let looks: Vec<(String, String, String)> = tx
            .prepare_cached(&format!("SELECT d.id,d.work_item_id,d.lead_agent_id FROM coordination_duties d WHERE {OF_TURN} AND d.duty_kind='patrol'"))?
            .query_map((&of.0, &of.1), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        escalate(tx, looks, "Nobody saw how a check ended")?;
    }
    tx.execute(
        &format!(
            "UPDATE coordination_duties SET admitted_ref=NULL,go_at=NULL,fulfillment_kind=NULL,fulfillment_ref=NULL WHERE id IN (
           SELECT d.id FROM coordination_duties d WHERE {OF_TURN} AND (d.go_at IS NULL OR NOT ?3) AND NOT ({shows}))"
        ),
        (&of.0, &of.1, succeeded),
    )?;
    // The check was given up while this turn looked.
    tx.execute(
        &format!(
            "UPDATE coordination_duties SET status='cancelled',updated_at={NOW} WHERE lead_agent_id=? AND duty_kind='patrol'
             AND status='awaiting_fulfillment' AND admitted_ref IS NULL
             AND work_item_id IN (SELECT id FROM work_items WHERE lifecycle='archived')"
        ),
        [&of.0],
    )?;
    Ok(())
}

/// Whether a run of the Task failed and none went well since. One that still runs, was cancelled or
/// never began shows nothing.
fn still_fails(db: &Connection, task: &str) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT 1 FROM work_items w WHERE w.id=? AND w.lifecycle NOT IN ('completed','archived')
               AND (SELECT r.outcome FROM runs r WHERE r.task_id=w.id ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1) IS NOT 'completed'",
        )?
        .exists([task])?)
}

/// Nothing came up in the Goal of the duty `d` since it was read, or is left to be done there.
const QUIET: &str = "NOT EXISTS(SELECT 1 FROM work_items w JOIN work_items t ON t.goal_id=coalesce(w.goal_id,w.id) JOIN runs r ON r.task_id=t.id
      WHERE w.id=d.work_item_id AND r.ended_at>=d.read_at)
    AND NOT EXISTS(SELECT 1 FROM work_items w JOIN work_items t ON coalesce(w.goal_id,w.id) IN (t.id,t.goal_id) JOIN coordination_duties o ON o.work_item_id=t.id
      WHERE w.id=d.work_item_id AND o.duty_kind='exception' AND o.status IN ('awaiting_fulfillment','escalated'))";

/// What shows that a check found nothing to do, though its turn said nothing: that it looked, and
/// that nothing came up after that or is left to be done.
fn nothing_new(tx: &Transaction<'_>, duty: &str, turn: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            &format!("SELECT json_object('looked_at',d.read_at,'turn',?2) FROM coordination_duties d WHERE d.id=?1 AND d.pending_recheck=0 AND {QUIET}"),
            (duty, turn),
            |r| r.get(0),
        )
        .optional()?)
}

/// Settle what was named with a suggestion or a question, once that is with a person or runs. What
/// became of a suggestion of the turn `decided` is clear now.
pub(super) fn shown(tx: &Transaction<'_>, decided: Option<&str>) -> Result<()> {
    type Row = (String, String, Option<String>, bool, bool, bool);
    let named: Vec<Row> = tx
        .prepare_cached(
            // If Sei died before it was decided, a suggestion waits for a person.
            "SELECT d.id,d.fulfillment_ref,(SELECT r.id FROM runs r WHERE r.task_id=s.id ORDER BY r.admitted_at,r.id LIMIT 1),
               ifnull(q.status IN ('approved','denied'),0) OR ifnull(s.plan_status='rejected',0),
               ifnull(q.status='pending',0) OR ifnull(s.plan_status='draft' AND s.lifecycle='open' AND s.cancel_at IS NULL,0),
               ifnull(s.lifecycle='open' AND s.cancel_at IS NULL AND (
                 (s.plan_status='draft' AND p.id IS NOT ?1 AND p.updated_at>=strftime('%Y-%m-%dT%H:%M:%fZ','now','-60 seconds'))
                 OR (s.plan_status='ready' AND s.trigger_config_json->'$.missed' IS NULL)),0)
             FROM coordination_duties d JOIN agent_queue_items i ON i.id=d.admitted_ref
             JOIN timeline_events e ON e.id=i.input_event_id JOIN physical_sessions p ON p.id=e.physical_session_id
             LEFT JOIN gates q ON q.id=d.fulfillment_ref
             LEFT JOIN work_items s ON s.id=d.fulfillment_ref
             WHERE d.status IN ('awaiting_fulfillment','escalated') AND d.fulfillment_ref IS NOT NULL AND p.status<>'delivering'",
        )?
        .query_map([decided], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (duty, by, run, answered, open, waits) in named {
        // What nobody is shown, such as a suggestion for a closed Goal, nobody can answer.
        let answerable = answered || (open && feed::offered(tx, &by)?);
        match (run, answerable, waits) {
            (Some(run), ..) => follow(tx, &duty, "dispatch", &run)?,
            (None, _, true) => {}
            (None, true, false) => follow(tx, &duty, "escalation", &by)?,
            // It came to nothing, so its lead has to do something else, and gets the time for it.
            (None, false, false) => {
                tx.execute(
                    &format!("UPDATE coordination_duties SET admitted_ref=NULL,fulfillment_kind=NULL,fulfillment_ref=NULL,next_delivery_at={NOW},
                       deadline_at=iif(deadline_at IS NULL,NULL,max(deadline_at,strftime('%Y-%m-%dT%H:%M:%fZ','now','+{} seconds'))),updated_at={NOW} WHERE id=?", TIME / 1000),
                    [&duty],
                )?;
            }
        }
    }
    Ok(())
}

/// Newest first until it is this much, and of each no more than that, in bytes.
const TOLD: usize = 6 * 1024;
const TOLD_EACH: usize = 1500;

/// What the lead's running turn was woken for.
fn woken_for(tx: &Transaction<'_>, turn: &str) -> Result<Vec<Woken>> {
    let lead = bots::speaking(tx, turn)?;
    let within = scope::of_turn(tx, turn)?;
    let mut its = Vec::new();
    for one in told_of(tx, OF_TURN, (&lead, turn), &scope::read(within.as_deref())?)? {
        // Its Goal can have got another project since. The Bot is woken for it again, with that.
        if scope::shows(tx, within.as_deref(), &one.work_item_id)? {
            its.push(one);
        }
    }
    Ok(its)
}

/// A context of `within` gets no more of the parts than that holds.
fn told_of(
    tx: &Transaction<'_>,
    which: &str,
    of: (&str, &str),
    within: &Within,
) -> Result<Vec<Woken>> {
    let mut all: Vec<(Woken, Option<String>, Option<i64>)> = tx
        .prepare_cached(&format!(
            "SELECT w.id,{},CASE WHEN d.duty_kind='follow_up' THEN json_object('reason',d.wake_reason,'watch',json(d.watch_json),'matched_at',d.matched_at,
                 'asked',json(iif(d.origin_kind IN ('owner','device'),'true','false')),'told_already',json(iif({} IS NULL,'false','true')),'last_heard',(SELECT max(c.response_json->>'$.at')
                   FROM rpc_idempotency_receipts c WHERE c.kind='webhook_replay' AND c.caller_key=d.watch_json->>'$.condition.channel' AND json_type(c.response_json)='object')) ELSE d.wake_reason END,iif(d.duty_kind='patrol',NULL,d.members_json),iif(w.origin_role<>'owner',NULL,w.bound_agent_id),max(d.since_seq,w.context_reset_seq),
               iif(d.duty_kind='patrol',w.objective_md,NULL),d.id,d.read_at IS NOT NULL
             FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id WHERE {which} ORDER BY d.read_at IS NOT NULL,d.woken_at,d.id",
            bots::TITLE_FOR_BOT,
            wait::TOLD
        ))?
        .query_map(of, |r| {
            let parts: Option<String> = r.get(3)?;
            let woken = Woken {
                work_item_id: r.get(0)?,
                title: r.get(1)?,
                look_for: r.get(6)?,
                why: r.get(2)?,
                parts: parts.and_then(|p| serde_json::from_str(&p).ok()).unwrap_or_default(),
                since: Vec::new(),
                more: false,
                duty_id: r.get(7)?,
                read: r.get(8)?,
            };
            Ok((woken, r.get(4)?, r.get(5)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (woken, session, since) in &mut all {
        let mut parts = Vec::new();
        for part in std::mem::take(&mut woken.parts) {
            if scope::sees_work(tx, of.0, within, &part.to_string())? {
                parts.push(part);
            }
        }
        woken.parts = parts;
        if let (Some(session), Some(since)) = (session, since) {
            (woken.since, woken.more) = said_since(tx, session, *since)?;
        }
    }
    Ok(all.into_iter().map(|(woken, ..)| woken).collect())
}

fn looked(tx: &Transaction<'_>, turn: &str, duties: &[String]) -> Result<()> {
    let lead = bots::speaking(tx, turn)?;
    tx.execute(
        &format!(
            "UPDATE coordination_duties SET read_at={NOW} WHERE id IN (SELECT value FROM json_each(?3))
             AND id IN (SELECT d.id FROM coordination_duties d WHERE {OF_TURN})"
        ),
        (&lead, turn, serde_json::to_string(duties)?),
    )?;
    Ok(())
}

/// The work that came back to the lead, as far as it read of it in this turn.
pub(super) fn read_in(tx: &Transaction<'_>, lead: &str, turn: &str) -> Result<Vec<String>> {
    let mut query = tx.prepare_cached(&format!(
        "SELECT DISTINCT d.work_item_id FROM coordination_duties d WHERE {OF_TURN} AND d.read_at IS NOT NULL ORDER BY 1"
    ))?;
    let ids = query.query_map([lead, turn], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// What the lead was woken for about `work` or a part of it, as far as it read of it in this turn.
pub(super) fn read_about(
    tx: &Transaction<'_>,
    lead: &str,
    turn: &str,
    work: &str,
) -> Result<Vec<String>> {
    let mut query = tx.prepare_cached(&format!(
        "SELECT d.id FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id
         WHERE {OF_TURN} AND d.read_at IS NOT NULL AND ?3 IN (w.id,w.parent_id,w.goal_id) ORDER BY d.id"
    ))?;
    let ids = query.query_map([lead, turn, work], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// The lead still has to deal with `work` or a part of it.
pub(super) fn with_lead(db: &Connection, work: &str) -> Result<bool> {
    let mut query = db.prepare_cached(&format!(
        "SELECT 1 FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id WHERE ?1 IN (w.id,w.parent_id,w.goal_id)
           AND d.duty_kind IN ('batch_fanin','exception') AND d.status IN ('watching_batch','awaiting_fulfillment') AND NOT {IN_VAIN}"
    ))?;
    Ok(query.exists([work])?)
}

/// The turn suggests `task`, and what it has read by now is what that can be an answer to.
pub(super) fn suggested(tx: &Transaction<'_>, lead: &str, turn: &str, task: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE work_items SET work_refs_json=json_set(coalesce(work_refs_json,'{{}}'),'$.after',json((
               SELECT json_group_array(d.id) FROM coordination_duties d WHERE {OF_TURN} AND d.read_at IS NOT NULL))) WHERE id=?3 AND proposed_in=?2"
        ),
        (lead, turn, task),
    )?;
    Ok(())
}

fn dealt_with(
    tx: &Transaction<'_>,
    turn: &str,
    mut duties: Vec<String>,
    through: Option<&str>,
) -> Result<()> {
    let lead = bots::speaking(tx, turn)?;
    duties.sort_unstable();
    duties.dedup();
    let marked = tx.execute(
        &format!(
            "UPDATE coordination_duties SET fulfillment_kind='summary',fulfillment_ref=coalesce(?3,fulfillment_ref) WHERE id IN (SELECT value FROM json_each(?4))
             AND id IN (SELECT d.id FROM coordination_duties d WHERE {OF_TURN} AND d.read_at IS NOT NULL AND d.go_at IS NULL AND (?3 IS NULL OR {ABOUT}))"
        ),
        (&lead, turn, through, serde_json::to_string(&duties)?),
    )?;
    match !duties.is_empty() && marked == duties.len() {
        true => {
            // Whoever decides about it sees what it is said to be the answer to.
            if let Some(by) = through {
                tx.execute(
                    "UPDATE work_items SET work_refs_json=json_set(coalesce(work_refs_json,'{}'),'$.follows',json((
                       SELECT json_group_array(id) FROM (SELECT work_item_id AS id FROM coordination_duties WHERE fulfillment_ref=?1
                         UNION SELECT value FROM json_each(work_refs_json,'$.follows') ORDER BY 1)))) WHERE id=?1",
                    [by],
                )?;
            }
            Ok(())
        }
        false if through.is_some() => Err(StoreError::CannotRun(
            "name in `through` only what you suggested or asked in this turn and what still waits or may start, and in `duties` \
             only what it is about, as `waiting` in sei_board showed it to you in this turn; none of these was noted",
        )),
        // All of it is undone.
        false => Err(StoreError::CannotRun(
            "name only what `waiting` in sei_board showed you in this turn, each by its `duty_id`, and no Task that goes on; \
             none of these was noted",
        )),
    }
}

/// What was said in a Session after `since` and is still a part of it, oldest first, and whether
/// there was more. What was erased or rewound is not, but that the person went back is.
fn said_since(db: &Connection, session: &str, since: i64) -> Result<(Vec<Heard>, bool)> {
    let mut query = db.prepare_cached(
        "SELECT e.occurred_at,e.actor_kind,CASE e.kind
           WHEN 'branch.created' THEN 'The Session went back to its event '||(e.payload_json->>'$.at_seq')||'. What was said after that is no part of it any more.'
             ||iif(e.payload_json->>'$.code' IS NULL,' The files stayed as they were.',' So did the files.')
           WHEN 'checkpoint' THEN 'The files went back to how they were at an earlier time.'
           ELSE e.payload_json->>'$.text' END FROM agents a
         JOIN segment_paths p ON p.segment_id=a.head_segment_id
         JOIN timeline_events e ON e.segment_id=p.member_id AND e.stream_seq<=coalesce(p.end_seq,e.stream_seq)
         WHERE a.id=? AND e.agent_id=a.id AND e.seq>? AND e.codec=0 AND e.subagent_key IS NULL
           AND (e.kind IN ('message.user','message.assistant') OR (e.kind='branch.created' AND e.payload_json->>'$.action'='rewind')
             OR (e.kind='checkpoint' AND e.payload_json->>'$.action'='rollback')) ORDER BY e.seq DESC",
    )?;
    let mut rows = query.query((session, since))?;
    let (mut said, mut size) = (Vec::new(), 0);
    while let Some(row) = rows.next()? {
        let Some(mut text) = row.get::<_, Option<String>>(2)? else {
            continue;
        };
        text.truncate(text.floor_char_boundary(TOLD_EACH));
        size += text.len();
        if size > TOLD {
            said.reverse();
            return Ok((said, true));
        }
        said.push(Heard {
            at: row.get(0)?,
            by: row.get(1)?,
            text,
        });
    }
    said.reverse();
    Ok((said, false))
}

/// Whether a Task was given back for this turn whose lead has not looked yet at what happened to it.
pub(super) fn unread(tx: &Transaction<'_>, lead: &str, turn: &str) -> Result<bool> {
    Ok(tx
        .prepare_cached(&format!(
            "SELECT 1 FROM coordination_duties d WHERE {OF_TURN} AND d.read_at IS NULL AND d.trigger_key LIKE 'handback/%'"
        ))?
        .exists((lead, turn))?)
}

/// The lead read what a person did to the Task and wants its run to go on. It starts after the
/// turn, when all of this is checked again.
fn goes_on(tx: &Transaction<'_>, turn: &str, task: WorkItemId) -> Result<()> {
    let lead = bots::speaking(tx, turn)?;
    let id = task.to_string();
    let duty: Option<(String, String, bool)> = tx
        .query_row(
            &format!(
                "SELECT d.id,w.bound_agent_id,d.read_at IS NOT NULL FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id
                 WHERE {OF_TURN} AND w.id=?3 AND d.trigger_key LIKE 'handback/%'"
            ),
            (&lead, turn, &id),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (duty, session, read) = duty.ok_or(StoreError::CannotRun(
        "nobody just gave this Task back to you",
    ))?;
    if !read {
        return Err(StoreError::CannotRun(
            "look at sei_board first: it says what happened to this Task meanwhile",
        ));
    }
    runs::refused(tx, task, Check::Start)?;
    if !authorization::confined(tx, &session)? {
        return Err(StoreError::CannotRun(
            "this Task's Session is not in a sandbox, so only a person can run it",
        ));
    }
    tx.execute(
        &format!("UPDATE coordination_duties SET go_at={NOW} WHERE id=?"),
        [duty],
    )?;
    origins::also(tx, &lead, turn, &id)
}

/// The Tasks that a lead wants to go on, once its turn is over.
fn to_go_on(db: &Connection) -> Result<Vec<GoOn>> {
    let mut query = db.prepare_cached(
        "SELECT d.id,d.work_item_id FROM coordination_duties d JOIN agent_queue_items q ON q.id=d.admitted_ref
         JOIN timeline_events e ON e.id=q.input_event_id JOIN physical_sessions p ON p.id=e.physical_session_id
         WHERE d.status='awaiting_fulfillment' AND d.go_at IS NOT NULL AND p.status<>'delivering' ORDER BY d.go_at,d.id",
    )?;
    let rows = query.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
    rows.map(|row| {
        let (duty_id, task) = row?;
        Ok(GoOn {
            duty_id,
            work_item_id: task.parse().map_err(|_| StoreError::Reconcile)?,
        })
    })
    .collect()
}

/// The run that the lead asked for started, or it did not, and then the lead is told again.
fn went_on(tx: &Transaction<'_>, duty: &str, run: Option<&str>) -> Result<()> {
    let going = "id=?1 AND status='awaiting_fulfillment' AND go_at IS NOT NULL";
    match run {
        Some(run) => tx.execute(
            &format!("UPDATE coordination_duties SET status='fulfilled',fulfillment_kind='dispatch',fulfillment_ref=?2,deadline_at=NULL,left_ms=NULL,updated_at={NOW}
             WHERE {going} AND EXISTS(SELECT 1 FROM runs r WHERE r.id=?2 AND r.task_id=work_item_id)"),
            (duty, run),
        )?,
        None => tx.execute(
            &format!("UPDATE coordination_duties SET admitted_ref=NULL,go_at=NULL WHERE {going}"),
            [duty],
        )?,
    };
    Ok(())
}

/// It is settled, by what `by` names.
fn follow(tx: &Transaction<'_>, duty: &str, kind: &str, by: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE coordination_duties SET status='fulfilled',fulfillment_kind=?,fulfillment_ref=?,deadline_at=NULL,left_ms=NULL,updated_at={NOW} WHERE id=?"),
        (kind, by, duty),
    )?;
    if kind == "summary" && by.starts_with("evt_") {
        super::told::by_bot(tx, duty, by)?;
    }
    wait::kept(tx, duty, "completed")?;
    patrols::over(tx, duty)
}

/// Ask a person about each duty nobody followed up on in time. Once: it does not wait for its lead
/// any more then.
pub(super) fn overdue(tx: &Transaction<'_>) -> Result<()> {
    wait::due(tx)?;
    left_behind(tx)?;
    shown(tx, None)?;
    let late: Vec<(String, String, String)> = tx
        .prepare(&format!(
            "SELECT d.id,d.work_item_id,d.lead_agent_id FROM coordination_duties d WHERE d.status='awaiting_fulfillment'
             AND NOT {STARTS} AND (d.deadline_at<={NOW} OR ({IN_VAIN} AND d.next_delivery_at<={NOW} AND NOT {HELD}))"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    escalate(tx, late, "A Bot did not follow up on work that came back")
}

fn slept(tx: &Transaction<'_>, time: Duration) -> Result<()> {
    // Never more than a new one gets: this one may have begun after the sleep. One that was put off
    // already has more.
    tx.execute(
        &format!(
            "UPDATE coordination_duties SET updated_at={NOW},deadline_at=max(deadline_at,min(
               strftime('%Y-%m-%dT%H:%M:%fZ',deadline_at,printf('+%.3f seconds',?)),strftime('%Y-%m-%dT%H:%M:%fZ','now','+{} seconds')))
             WHERE status='awaiting_fulfillment' AND deadline_at IS NOT NULL",
            TIME / 1000
        ),
        [time.as_secs_f64()],
    )?;
    Ok(())
}

/// Ask a person about each of these duties.
fn escalate(
    tx: &Transaction<'_>,
    duties: Vec<(String, String, String)>,
    title: &str,
) -> Result<()> {
    for (duty, item, lead) in duties {
        tx.execute(
            &format!("UPDATE coordination_duties SET status='escalated',deadline_at=NULL,left_ms=NULL,updated_at={NOW} WHERE id=?"),
            [&duty],
        )?;
        let id: GateId = new_id("gat_");
        tx.execute(
            &format!("INSERT INTO gates(id,work_item_id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
             VALUES(?,?,?,'question','owner',?,?,{NOW})"),
            (id.to_string(), item, lead, title, json!({ "duty_id": duty }).to_string()),
        )?;
    }
    Ok(())
}

/// Its lead sent this out, and then its conversation went back to before that. The lead knows nothing of
/// it any more, and is not told unless a person asks for that.
const LEFT: &str = "(d.duty_kind IN ('batch_fanin','exception') AND d.wake_reason<>'somebody asked for it again' AND EXISTS(
    SELECT 1 FROM runs r JOIN agents s ON s.id=r.agent_id AND s.parent_agent_id=d.lead_agent_id AND s.origin_event_id IS NOT NULL
    JOIN agents b ON b.id=d.lead_agent_id JOIN segments h ON h.segment_id=b.head_segment_id
    WHERE r.dispatch_batch_id=d.batch_id AND r.admitted_at<h.created_at
      AND NOT EXISTS(SELECT 1 FROM agent_events e WHERE e.agent_id=b.id AND e.id=s.origin_event_id)))";
const AGAIN: &str = "somebody asked for it again";

/// What came of it is with its Task, and Sei says that it is done. A person decides about the rest.
fn left_behind(tx: &Transaction<'_>) -> Result<()> {
    let left: Vec<(String, String, String, bool)> = tx
        .prepare_cached(&format!(
            "SELECT d.id,d.work_item_id,d.lead_agent_id,d.duty_kind='exception' FROM coordination_duties d
             WHERE d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL AND {LEFT}"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (duty, item, lead, wrong) in left {
        match wrong {
            true => escalate(
                tx,
                vec![(duty, item, lead)],
                "Work failed that a Bot sent out before its conversation went back",
            )?,
            false => follow(tx, &duty, "summary", "left behind")?,
        }
    }
    Ok(())
}

/// When the next one is overdue.
pub(super) fn next(db: &Connection) -> Result<Option<String>> {
    Ok(db.query_row(
        // A delivery whose time has passed waits for the lead, not for the clock.
        &format!("SELECT min(at) FROM (
         SELECT min(next_delivery_at) AS at FROM coordination_duties WHERE duty_kind='follow_up'
           AND status='watching_batch' AND suspended_reason IS NULL
         UNION ALL SELECT {NOW} WHERE EXISTS(SELECT 1 FROM coordination_duties WHERE {} OR {})
         UNION ALL SELECT min(CASE WHEN {IN_VAIN} OR (d.admitted_ref IS NULL AND d.next_delivery_at>{NOW})
           THEN min(d.deadline_at,d.next_delivery_at) ELSE d.deadline_at END)
         FROM coordination_duties d WHERE d.status='awaiting_fulfillment' AND d.deadline_at IS NOT NULL AND NOT {STARTS})", wait::STOPPED, wait::LOST),
        [],
        |r| r.get(0),
    )?)
}

/// A person answered: wake the lead for it once more, or let it be.
pub(super) fn answered(tx: &Transaction<'_>, duty: &str, again: bool) -> Result<()> {
    let stopped: Option<(bool, bool)> = tx
        .query_row(
            &format!(
                "SELECT d.duty_kind='follow_up',d.suspended_reason IS NOT NULL OR (w.project_id IS NOT NULL AND {}) FROM coordination_duties d
                 JOIN work_items w ON w.id=d.work_item_id WHERE d.id=? AND d.status='escalated'",
                bots::UNBOUND.0
            ),
            [duty],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match (stopped, again) {
        (None, _) => Err(StoreError::Reconcile),
        (Some((true, _)), true) => wait::resume(tx, duty),
        (Some((false, true)), true) => Err(StoreError::CannotRun(BLIND)),
        (_, true) => wake(tx, duty, AGAIN),
        (_, false) => {
            tx.execute(
                &format!(
                    "UPDATE coordination_duties SET status='cancelled',updated_at={NOW} WHERE id=?"
                ),
                [duty],
            )?;
            wait::kept(tx, duty, "archived")?;
            patrols::over(tx, duty)
        }
    }
}

impl DutyStore for StorePool {
    async fn hand_off_wait(
        &self,
        turn: PhysicalSessionId,
        duty: String,
        wait: DutyWait,
    ) -> StoreResult<String> {
        self.queued(move |tx| wait::handoff(tx, &turn.to_string(), &duty, wait))
            .await
    }

    async fn follow_up(
        &self,
        key: &str,
        work: WorkItemId,
        origin: WaitOrigin,
        wait: DutyWait,
    ) -> StoreResult<String> {
        let key = key.to_owned();
        self.queued(move |tx| wait::register(tx, &key, &work.to_string(), origin, wait))
            .await
    }

    async fn look_later(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        asked: &LookLater,
    ) -> StoreResult<Looking> {
        let (key, asked) = (key.to_owned(), asked.clone());
        self.queued(move |tx| wait::look_later(tx, turn, &key, &asked))
            .await
    }

    async fn unwatch(&self, caller: &StoreCaller, key: &str, duty: &str) -> StoreResult<String> {
        let (caller, key, duty) = (caller.clone(), key.to_owned(), duty.to_owned());
        self.queued(move |tx| wait::unwatch(tx, &caller, &key, &duty))
            .await
    }

    async fn watch_batch(
        &self,
        key: &str,
        work_item: WorkItemId,
        tasks: &[WorkItemId],
    ) -> StoreResult<String> {
        let (key, tasks) = (key.to_owned(), tasks.to_vec());
        self.queued(move |tx| watch(tx, &key, &work_item.to_string(), &tasks))
            .await
    }

    async fn wake_leads(&self) -> StoreResult<Vec<DutyWake>> {
        self.queued(wake_leads).await
    }

    async fn beside(&self, busy: Vec<AgentId>) -> StoreResult<Vec<Beside>> {
        let accounts = self.accounts_set();
        self.queued(move |tx| beside(tx, &busy, &accounts)).await
    }

    async fn beside_over(&self, look: &Beside, end: BesideEnd) -> StoreResult<()> {
        let look = look.clone();
        self.queued(move |tx| beside_over(tx, &look, &end)).await
    }

    async fn slept(&self, time: Duration) -> StoreResult<()> {
        self.queued(move |tx| slept(tx, time)).await
    }

    async fn woken_for(&self, turn: PhysicalSessionId) -> StoreResult<Vec<Woken>> {
        self.queued(move |tx| woken_for(tx, &turn.to_string()))
            .await
    }

    async fn looked(&self, turn: PhysicalSessionId, duties: Vec<String>) -> StoreResult<()> {
        self.queued(move |tx| looked(tx, &turn.to_string(), &duties))
            .await
    }

    async fn dealt_with(
        &self,
        turn: PhysicalSessionId,
        duties: Vec<String>,
        through: Option<String>,
    ) -> StoreResult<()> {
        self.queued(move |tx| dealt_with(tx, &turn.to_string(), duties, through.as_deref()))
            .await
    }

    async fn goes_on(&self, turn: PhysicalSessionId, task: WorkItemId) -> StoreResult<()> {
        self.queued(move |tx| goes_on(tx, &turn.to_string(), task))
            .await
    }

    async fn to_go_on(&self) -> StoreResult<Vec<GoOn>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(to_go_on))
            .await
            .map_err(Into::into)
    }

    async fn went_on(&self, duty: &str, run: Option<&str>) -> StoreResult<()> {
        let (duty, run) = (duty.to_owned(), run.map(str::to_owned));
        self.queued(move |tx| went_on(tx, &duty, run.as_deref()))
            .await
    }
}
