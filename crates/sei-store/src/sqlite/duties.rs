//! Who has to follow up on what came back, and by when. A duty hangs on a Goal or on the Task that
//! was split up, never on a run of its own. Its row is also what wakes the lead, so neither a
//! restart nor a late result can lose it or do it twice.
use super::{
    Result, StoreError, StorePool, graph,
    project::{NOW, new_id},
    session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, GateId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{DutyStore, DutyWake, FollowUp, StoreCaller, StoreResult},
};
use serde_json::json;

/// How long a lead has.
// shortcut: a guess, as no Bot runs yet; measure how long they take once they do.
const TIME: i64 = 30 * 60 * 1000;
const AFTER: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now',(30<<deliveries)||' seconds')";
/// Woken as often as it gets, and still not taken.
const IN_VAIN: &str = "(d.deliveries>=5 AND d.admitted_ref IS NULL)";
const HELD: &str = "(d.id IN (SELECT id FROM held_duties))";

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
           SELECT id FROM work_items WHERE parent_id=?1 OR goal_id=?1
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
    let batch = format!("bat_{}", ulid::Ulid::generate());
    tx.execute(
        &format!("INSERT INTO coordination_duties(id,work_item_id,batch_id,lead_agent_id,status,members_json,created_at,updated_at)
         VALUES(?,?,?,?,'watching_batch',?,{NOW},{NOW})"),
        (format!("dty_{}", ulid::Ulid::generate()), item, &batch, lead, members),
    )?;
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

/// Wake the lead, whose time starts now unless its clock stands still.
fn wake(tx: &Transaction<'_>, duty: &str, why: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE coordination_duties SET status='awaiting_fulfillment',wake_reason=?,deliveries=0,woken_at={NOW},next_delivery_at={NOW},
           admitted_ref=NULL,deadline_at=NULL,left_ms=?,updated_at={NOW} WHERE id=?"),
        (why, TIME, duty),
    )?;
    Ok(())
}

/// A run ended. Only one of a batch concerns anybody but the Task itself.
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
             SELECT ?1,d.work_item_id,d.batch_id,'exception',?2,r.id||'/'||r.attempt_no,w.owner_agent_id,'watching_batch',{NOW},{NOW}
             FROM runs r JOIN coordination_duties d ON d.batch_id=r.dispatch_batch_id AND d.duty_kind='batch_fanin'
             JOIN work_items w ON w.id=d.work_item_id AND w.lifecycle IN ('open','parked') AND w.owner_agent_id IS NOT NULL
             WHERE r.id=?3"),
            (&id, &task, run),
        )?;
        if new > 0 {
            wake(tx, &id, "a run of the batch failed")?;
        }
    }
    settle(tx, "d.batch_id=?1", &batch)
}

/// A Task was delivered or given up, so nobody waits for a run of it any more.
pub(super) fn closed(tx: &Transaction<'_>, task: &str) -> Result<()> {
    let member = "EXISTS(SELECT 1 FROM json_each(d.members_json) WHERE value=?1)";
    settle(tx, member, task)
}

/// Wake the leads of the batches `which` that nothing is missing from. What is only held, or tried
/// again, is still missing. This happens once: a batch that was settled is not watched any more.
fn settle(tx: &Transaction<'_>, which: &str, id: &str) -> Result<()> {
    let back: Vec<String> = tx
        .prepare(&format!(
            "SELECT d.id FROM coordination_duties d WHERE d.status='watching_batch' AND d.duty_kind='batch_fanin' AND {which}
             AND NOT EXISTS(SELECT 1 FROM json_each(d.members_json) m JOIN work_items w ON w.id=m.value
               LEFT JOIN runs r ON r.task_id=w.id AND r.dispatch_batch_id=d.batch_id
               GROUP BY w.id HAVING count(r.id)>count(r.outcome) OR (count(r.id)=0 AND max({})))",
            graph::UNDONE
        ))?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for duty in back {
        wake(tx, &duty, "all of the batch came back")?;
    }
    Ok(())
}

fn due(tx: &Transaction<'_>) -> Result<Vec<DutyWake>> {
    type Row = (String, String, String, String, Option<String>);
    let rows: Vec<Row> = tx
        .prepare(&format!(
            "UPDATE coordination_duties SET deliveries=deliveries+1,next_delivery_at={AFTER} WHERE id IN (
               SELECT d.id FROM coordination_duties d WHERE d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL
                 AND NOT {IN_VAIN} AND d.next_delivery_at<={NOW} AND NOT {HELD} ORDER BY d.next_delivery_at LIMIT 64)
             RETURNING id,lead_agent_id,work_item_id,batch_id,trigger_key"
        ))?
        .query_map([], |r| {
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
                run_id: trigger.and_then(|t| t.split('/').next().map(str::to_owned)),
            })
        })
        .collect()
}

/// A turn of `agent` ended. What it took and did not follow up on is given to it again.
pub(super) fn let_go(tx: &Transaction<'_>, agent: &str) -> Result<()> {
    tx.execute(
        "UPDATE coordination_duties SET admitted_ref=NULL
         WHERE status='awaiting_fulfillment' AND lead_agent_id=? AND admitted_ref IS NOT NULL",
        [agent],
    )?;
    Ok(())
}

fn follow(tx: &Transaction<'_>, duty: &str, lead: &str, how: &FollowUp) -> Result<()> {
    let (kind, shown, at) = match how {
        FollowUp::Dispatch(batch) => (
            "dispatch",
            "SELECT 1 FROM coordination_duties o WHERE o.batch_id=?2 AND o.duty_kind='batch_fanin'
               AND o.work_item_id=d.work_item_id AND o.id<>d.id AND o.created_at>=d.woken_at",
            batch.clone(),
        ),
        FollowUp::Summary(event) => (
            "summary",
            "SELECT 1 FROM timeline_events e WHERE e.id=?2 AND e.agent_id=d.lead_agent_id AND e.kind='message.assistant'
               AND e.occurred_at>=d.woken_at",
            event.to_string(),
        ),
        FollowUp::Escalation(gate) => (
            "escalation",
            "SELECT 1 FROM gates q WHERE q.id=?2 AND q.agent_id=d.lead_agent_id AND q.payload_json->>'$.duty_id' IS NULL
               AND q.created_at>=d.woken_at",
            gate.to_string(),
        ),
    };
    let (status, own, same, shows): (String, bool, bool, bool) = tx
        .query_row(
            &format!("SELECT d.status,d.lead_agent_id=?3,d.fulfillment_kind IS ?4 AND d.fulfillment_ref IS ?2,EXISTS({shown})
             FROM coordination_duties d WHERE d.id=?1"),
            (duty, &at, lead, kind),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or(StoreError::CannotRun("there is no such duty"))?;
    match status.as_str() {
        // Somebody else leads now, whatever the old one still has to say.
        _ if !own => Err(StoreError::Forbidden),
        "fulfilled" if same => Ok(()),
        // Late is better than never.
        "awaiting_fulfillment" | "escalated" if shows => {
            tx.execute(
                &format!("UPDATE coordination_duties SET status='fulfilled',fulfillment_kind=?,fulfillment_ref=?,deadline_at=NULL,left_ms=NULL,updated_at={NOW} WHERE id=?"),
                (kind, &at, duty),
            )?;
            Ok(())
        }
        "awaiting_fulfillment" | "escalated" => Err(StoreError::CannotRun(
            "nothing shows that the Bot followed up",
        )),
        _ => Err(StoreError::Conflict),
    }
}

/// Ask a person about each duty nobody followed up on in time. Once: it does not wait for its lead
/// any more then.
pub(super) fn overdue(tx: &Transaction<'_>) -> Result<()> {
    let late: Vec<(String, String, String)> = tx
        .prepare(&format!(
            "SELECT d.id,d.work_item_id,d.lead_agent_id FROM coordination_duties d WHERE d.status='awaiting_fulfillment'
             AND (d.deadline_at<={NOW} OR ({IN_VAIN} AND d.next_delivery_at<={NOW} AND NOT {HELD}))"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (duty, item, lead) in late {
        tx.execute(
            &format!("UPDATE coordination_duties SET status='escalated',deadline_at=NULL,left_ms=NULL,updated_at={NOW} WHERE id=?"),
            [&duty],
        )?;
        let id: GateId = new_id("gat_");
        tx.execute(
            &format!("INSERT INTO gates(id,work_item_id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
             VALUES(?,?,?,'question','owner','A Bot did not follow up on work that came back',?,{NOW})"),
            (id.to_string(), item, lead, json!({ "duty_id": duty }).to_string()),
        )?;
    }
    Ok(())
}

/// When the next one is overdue.
pub(super) fn next(db: &Connection) -> Result<Option<String>> {
    Ok(db.query_row(
        &format!("SELECT min(CASE WHEN {IN_VAIN} THEN min(d.deadline_at,d.next_delivery_at) ELSE d.deadline_at END)
         FROM coordination_duties d WHERE d.status='awaiting_fulfillment' AND d.deadline_at IS NOT NULL"),
        [],
        |r| r.get(0),
    )?)
}

/// A person answered: wake the lead for it once more, or let it be.
pub(super) fn answered(tx: &Transaction<'_>, duty: &str, again: bool) -> Result<()> {
    let waits = tx
        .prepare("SELECT 1 FROM coordination_duties WHERE id=? AND status='escalated'")?
        .exists([duty])?;
    match (waits, again) {
        (false, _) => Err(StoreError::Reconcile),
        (true, true) => wake(tx, duty, "somebody asked for it again"),
        (true, false) => {
            tx.execute(
                &format!(
                    "UPDATE coordination_duties SET status='cancelled',updated_at={NOW} WHERE id=?"
                ),
                [duty],
            )?;
            Ok(())
        }
    }
}

impl DutyStore for StorePool {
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

    async fn due_wakes(&self) -> StoreResult<Vec<DutyWake>> {
        self.queued(due).await
    }

    async fn admit_wake(&self, duty: &str, lead: AgentId, turn: &str) -> StoreResult<bool> {
        let (duty, turn) = (duty.to_owned(), turn.to_owned());
        self.queued(move |tx| {
            Ok(tx.execute(
                "UPDATE coordination_duties SET admitted_ref=?1 WHERE id=?2 AND lead_agent_id=?3 AND status='awaiting_fulfillment'
                 AND (admitted_ref IS NULL OR admitted_ref=?1) AND id NOT IN (SELECT id FROM held_duties)",
                (turn, duty, lead.to_string()),
            )? > 0)
        })
        .await
    }

    async fn follow_up(&self, duty: &str, lead: AgentId, how: &FollowUp) -> StoreResult<()> {
        let (duty, how) = (duty.to_owned(), how.clone());
        self.queued(move |tx| follow(tx, &duty, &lead.to_string(), &how))
            .await
    }
}
