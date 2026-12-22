//! Actions towards the outside. Each is stored before it is sent, and sent by whoever claimed it,
//! once. What a crash leaves open is settled by what the other side knows, never by sending.
use super::{Result, StoreError, StorePool, project::NOW, runs};
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use sei_types::{
    id::WorkItemId,
    sanitize::canonical_content_sha256,
    store::{EffectClaim, EffectFact, EffectIntent, EffectStore, EffectView, StoreResult},
};
use serde_json::json;

/// The Task `w` has done something nobody knows the result of yet.
pub(super) const UNSETTLED: &str = "EXISTS(SELECT 1 FROM effect_receipts f WHERE f.state IN ('pending','sending','unknown') AND (f.work_item_id=w.id OR f.agent_id=w.bound_agent_id))";
pub(super) const UNSETTLED_WHY: &str = "it is not known yet what an action towards the outside did";
const OF: &str = "operation_id,action,destination,state,external_ref,last_error";
/// The run `s` is a step of has done something nobody knows the result of yet.
pub(super) const OPEN: &str = "EXISTS(SELECT 1 FROM effect_receipts f WHERE f.agent_id=s.agent_id AND f.run_id=s.run_id AND f.state IN ('pending','sending','unknown'))";

fn view(r: &Row<'_>) -> rusqlite::Result<EffectView> {
    Ok(EffectView {
        operation_id: r.get(0)?,
        action: r.get(1)?,
        destination: r.get(2)?,
        state: r.get(3)?,
        external_ref: r.get(4)?,
        reason: r.get(5)?,
    })
}

pub(super) fn of_run(db: &Connection, run: &str) -> Result<Vec<EffectView>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT {OF} FROM effect_receipts WHERE run_id=? ORDER BY rowid"
    ))?;
    Ok(query
        .query_map([run], view)?
        .collect::<rusqlite::Result<_>>()?)
}

fn at(tx: &Transaction<'_>, id: &str) -> Result<EffectView> {
    let found = tx.query_row(
        &format!("SELECT {OF} FROM effect_receipts WHERE operation_id=?"),
        [id],
        view,
    );
    found.optional()?.ok_or(StoreError::Conflict)
}

/// Whether the stored intent `id` may be sent now. Asked when it is stored and again when it is
/// about to be sent.
fn allowed(tx: &Transaction<'_>, id: &str) -> Result<()> {
    type Of = (Option<String>, bool, bool);
    let (task, run_open, granted): Of = tx.query_row(
        "SELECT e.work_item_id,
           e.run_id IS NULL OR EXISTS(SELECT 1 FROM runs r WHERE r.id=e.run_id AND r.outcome IS NULL
             AND r.task_id=e.work_item_id AND r.agent_id=e.agent_id),
           EXISTS(SELECT 1 FROM gates g WHERE g.id=e.grant_ref AND g.status='approved'
             AND g.payload_json->>'$.request_sha256'=e.request_sha256 AND (g.agent_id=e.agent_id OR g.work_item_id=e.work_item_id)
             AND NOT EXISTS(SELECT 1 FROM paired_devices d WHERE d.id=g.resolution_json->>'$.device_id' AND d.revoked_at IS NOT NULL))
           OR EXISTS(SELECT 1 FROM standing_grants g JOIN agents a ON a.id=e.agent_id
             WHERE g.id=e.grant_ref AND g.grant_kind='outbound_action' AND g.scope=e.action
             AND g.bot_id IN (a.id,a.parent_agent_id) AND g.revoked_at IS NULL AND g.suspended_at IS NULL
             AND julianday(g.expires_at)>julianday('now')
             AND EXISTS(SELECT 1 FROM json_each(g.policy_json,'$.destinations') j WHERE j.value=e.destination)
             AND (g.project_id IS NULL OR g.project_id=(SELECT project_id FROM work_items WHERE id=e.work_item_id))
             AND NOT EXISTS(SELECT 1 FROM paired_devices d WHERE d.id=g.granted_by_device AND d.revoked_at IS NOT NULL))
         FROM effect_receipts e WHERE e.operation_id=?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if !run_open {
        return Err(StoreError::CannotRun("the run it belongs to has ended"));
    }
    if let Some(task) = task {
        let task: WorkItemId = task.parse().map_err(|_| StoreError::Reconcile)?;
        runs::refused(tx, task, runs::Check::Act)?;
    }
    if !granted {
        return Err(StoreError::CannotRun("nothing allows it any more"));
    }
    Ok(())
}

fn intend(tx: &Transaction<'_>, new: &EffectIntent) -> Result<EffectView> {
    if new.operation_id.trim().is_empty() || (new.run_id.is_some() && new.task_id.is_none()) {
        return Err(StoreError::InvalidEvent);
    }
    // Shown to whoever approves it, so it is all that will be sent, and where.
    let digest = canonical_content_sha256(&json!({ "action": new.action,
        "destination": new.destination, "payload": new.payload }))?;
    let prior: Option<(String, String, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT request_sha256,agent_id,work_item_id,run_id FROM effect_receipts WHERE operation_id=?",
            [&new.operation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let task = new.task_id.map(|id| id.to_string());
    if let Some(prior) = prior {
        if prior != (digest, new.agent_id.to_string(), task, new.run_id.clone()) {
            return Err(StoreError::KeyConflict);
        }
        return at(tx, &new.operation_id);
    }
    tx.execute(
        &format!("INSERT INTO effect_receipts(id,operation_id,work_item_id,run_id,agent_id,action,destination,request_sha256,payload_json,grant_ref,created_at,updated_at)
         VALUES(?,?,?,?,?,?,?,?,?,?,{NOW},{NOW})"),
        (format!("eff_{}", ulid::Ulid::generate()), &new.operation_id, task, &new.run_id, new.agent_id.to_string(),
         &new.action, &new.destination, digest, new.payload.to_string(), &new.grant_ref),
    )?;
    // Refused, it is as if it had never been asked for.
    allowed(tx, &new.operation_id)?;
    at(tx, &new.operation_id)
}

fn put(
    tx: &Transaction<'_>,
    id: &str,
    state: &str,
    external: Option<&str>,
    why: Option<&str>,
) -> Result<()> {
    tx.execute(
        &format!("UPDATE effect_receipts SET state=?,external_ref=coalesce(?,external_ref),last_error=?,updated_at={NOW} WHERE operation_id=?"),
        (state, external, why, id),
    )?;
    Ok(())
}

fn claim(tx: &Transaction<'_>, id: &str) -> Result<EffectClaim> {
    let now = at(tx, id)?;
    if now.state != "pending" {
        return Ok(match now.state.as_str() {
            "withdrawn" | "dropped" => EffectClaim::Withdrawn(now.reason.unwrap_or_default()),
            _ => EffectClaim::Taken(now.state),
        });
    }
    match allowed(tx, id) {
        Ok(()) => {}
        Err(StoreError::CannotRun(why)) => {
            put(tx, id, "withdrawn", None, Some(why))?;
            return Ok(EffectClaim::Withdrawn(why.into()));
        }
        Err(e) => return Err(e),
    }
    let payload: String = tx.query_row(
        &format!("UPDATE effect_receipts SET state='sending',attempts=attempts+1,updated_at={NOW} WHERE operation_id=? RETURNING payload_json"),
        [id],
        |r| r.get(0),
    )?;
    Ok(EffectClaim::Send(serde_json::from_str(&payload)?))
}

fn settle(tx: &Transaction<'_>, id: &str, fact: &EffectFact) -> Result<EffectView> {
    let now = at(tx, id)?;
    match (now.state.as_str(), fact) {
        // Never claimed, so nobody can know anything about it.
        ("pending" | "withdrawn" | "dropped", _) => return Err(StoreError::Conflict),
        // The first proof counts. A second answer or a late doubt changes nothing.
        ("sent", _) | ("failed", EffectFact::Unknown(_) | EffectFact::NeverArrived(_)) => {}
        (_, EffectFact::Arrived(external)) => put(tx, id, "sent", Some(external), None)?,
        (_, EffectFact::NeverArrived(why)) => put(tx, id, "failed", None, Some(why))?,
        (_, EffectFact::Unknown(why)) => put(tx, id, "unknown", None, Some(why))?,
    }
    at(tx, id)
}

fn unsettled(tx: &Transaction<'_>) -> Result<Vec<EffectView>> {
    tx.execute(
        &format!("UPDATE effect_receipts SET state='unknown',last_error='nobody saw what became of it',updated_at={NOW} WHERE state='sending'"),
        [],
    )?;
    let mut query = tx.prepare(&format!(
        "SELECT {OF} FROM effect_receipts WHERE state IN ('pending','unknown') ORDER BY rowid"
    ))?;
    Ok(query
        .query_map([], view)?
        .collect::<rusqlite::Result<_>>()?)
}

impl EffectStore for StorePool {
    async fn intend(&self, intent: &EffectIntent) -> StoreResult<EffectView> {
        let intent = intent.clone();
        self.queued(move |tx| intend(tx, &intent)).await
    }

    async fn claim_effect(&self, operation_id: &str) -> StoreResult<EffectClaim> {
        let id = operation_id.to_owned();
        self.queued(move |tx| claim(tx, &id)).await
    }

    async fn settle_effect(&self, operation_id: &str, fact: EffectFact) -> StoreResult<EffectView> {
        let id = operation_id.to_owned();
        self.queued(move |tx| settle(tx, &id, &fact)).await
    }

    async fn unsettled_effects(&self) -> StoreResult<Vec<EffectView>> {
        self.queued(unsettled).await
    }
}
