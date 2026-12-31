//! Actions towards the outside. Each is stored before it is sent, and sent by whoever claimed it,
//! once. What a crash leaves open is settled by what the other side knows, never by sending.
use super::{
    Result, StoreError, StorePool, estop, inputs,
    project::{self, NOW},
    requests, runs,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use sei_types::{
    id::{AgentId, GateId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{
        Asked, EffectClaim, EffectFact, EffectIntent, EffectStore, EffectView, Permit, StoreResult,
        Wish,
    },
};
use serde_json::{Value, json};
use std::path::PathBuf;

/// The Task `w` has done something nobody knows the result of yet.
pub(super) const UNSETTLED: &str = "EXISTS(SELECT 1 FROM effect_receipts f WHERE f.state IN ('pending','sending','unknown') AND (f.work_item_id=w.id OR f.agent_id=w.bound_agent_id))";
pub(super) const UNSETTLED_WHY: &str = "it is not known yet what an action towards the outside did";
/// The `grant_ref` of what the project's own list allows.
const PROJECT: &str = "project";
pub(super) const OF: &str = "operation_id,action,destination,state,external_ref,last_error";
/// The run `s` is a step of has done something nobody knows the result of yet.
pub(super) const OPEN: &str = "EXISTS(SELECT 1 FROM effect_receipts f WHERE f.agent_id=s.agent_id AND f.run_id=s.run_id AND f.state IN ('pending','sending','unknown'))";

pub(super) fn view(r: &Row<'_>) -> rusqlite::Result<EffectView> {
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
    type Of = (Option<String>, bool, bool, Option<String>);
    let (task, run_open, granted, kind): Of = tx.query_row(
        &format!("SELECT e.work_item_id,
           e.run_id IS NULL OR EXISTS(SELECT 1 FROM runs r WHERE r.id=e.run_id AND r.outcome IS NULL
             AND r.task_id=e.work_item_id AND r.agent_id=e.agent_id),
           EXISTS(SELECT 1 FROM gates g WHERE g.id=e.grant_ref AND g.status='approved'
             AND g.payload_json->>'$.request_sha256'=e.request_sha256 AND (g.work_item_id=e.work_item_id OR (g.work_item_id IS NULL AND g.agent_id=e.agent_id))
             AND (g.payload_json->>'$.revision' IS NULL OR g.payload_json->>'$.revision'=(SELECT t.revision FROM work_items t WHERE t.id=g.work_item_id))
             AND NOT EXISTS(SELECT 1 FROM effect_receipts o WHERE o.grant_ref=g.id AND o.operation_id<>e.operation_id)
             AND NOT EXISTS(SELECT 1 FROM paired_devices d WHERE d.id=g.resolution_json->>'$.device_id' AND d.revoked_at IS NOT NULL))
           OR (e.grant_ref='project' AND EXISTS(SELECT 1 FROM agents a JOIN workspaces k ON k.id=a.workspace_id
             JOIN projects p ON p.id=k.project_id AND p.deleted_at IS NULL, json_each(p.meta_json,'$.outbound') j
             WHERE a.id=e.agent_id AND j.value=e.action))
           OR {}
           OR EXISTS(SELECT 1 FROM standing_grants g JOIN agents a ON a.id=e.agent_id
             WHERE g.id=e.grant_ref AND g.grant_kind='outbound_action' AND g.scope=e.action
             AND g.bot_id IN (a.id,coalesce((SELECT t.owner_agent_id FROM work_items t WHERE t.id=e.work_item_id),{})) AND g.revoked_at IS NULL AND g.suspended_at IS NULL
             AND julianday(g.expires_at)>julianday('now')
             AND EXISTS(SELECT 1 FROM json_each(g.policy_json,'$.destinations') j WHERE j.value=e.destination)
             AND (g.project_id IS NULL OR g.project_id=(SELECT project_id FROM work_items WHERE id=e.work_item_id))
             AND NOT EXISTS(SELECT 1 FROM paired_devices d WHERE d.id=g.granted_by_device AND d.revoked_at IS NOT NULL)),
           CASE WHEN e.action='{}' THEN e.channel_key END
         FROM effect_receipts e WHERE e.operation_id=?", requests::allowed(), super::forest::lead("a"), requests::ACTION),
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    if estop::holds(tx, id)? {
        return Err(StoreError::CannotRun(estop::WHY));
    }
    if !run_open {
        return Err(StoreError::CannotRun("the run it belongs to has ended"));
    }
    if let Some(task) = task {
        let task: WorkItemId = task.parse().map_err(|_| StoreError::Reconcile)?;
        runs::refused(tx, task, runs::Check::Act)?;
        let doubted = [(&*inputs::doubted("w"), inputs::DOUBTED)];
        if let Some(why) = runs::against(tx, &task.to_string(), &doubted)? {
            return Err(StoreError::CannotRun(why));
        }
        let of = "SELECT agent_id,request_sha256 FROM effect_receipts WHERE operation_id=?";
        let (agent, request): (String, String) =
            tx.query_row(of, [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        super::brief::refuse(tx, &agent)?;
        super::talk::refuse(tx, &agent, &request)?;
    }
    if !granted {
        return Err(StoreError::CannotRun("nothing allows it any more"));
    }
    kind.map_or(Ok(()), |kind| requests::all_known(tx, &kind))
}

/// What an approval of this action holds for.
pub(super) fn digest(action: &str, destination: &str, payload: &Value) -> Result<String> {
    Ok(canonical_content_sha256(
        &json!({ "action": action, "destination": destination, "payload": payload }),
    )?)
}

fn permit(tx: &Transaction<'_>, wish: &Wish) -> Result<Permit> {
    let agent = wish.agent_id.to_string();
    let grants = project::outbound_now(tx, Some(&wish.project_id.to_string()), wish.agent_id)?;
    let digest = digest(&wish.action, &wish.destination, &wish.payload)?;
    let open: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM effect_receipts WHERE request_sha256=? AND state IN ('pending','sending','unknown'))",
        [&digest],
        |r| r.get(0),
    )?;
    if open {
        return Ok(Permit::No(
            "it is not known yet what became of the same action before",
        ));
    }
    let run: Option<(String, String)> = tx
        .query_row(
            "SELECT task_id,id FROM runs WHERE agent_id=? AND outcome IS NULL",
            [&agent],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((task, run)) = &run
        && super::handed::unsettled(tx, (task, run), &wish.action, &wish.destination)?
    {
        return Ok(Permit::No(
            "it is not known yet what the same action did in an earlier run of this, or in work that \
             belongs together with it; a person has to look at that first",
        ));
    }
    let go = |grant_ref: String| -> Result<Permit> {
        let task = run.as_ref().map(|(task, _)| task.parse()).transpose();
        // What it was allowed by fell away before it was sent. With another permission it is still
        // the same action.
        let again: Option<String> = tx
            .query_row(
                "SELECT operation_id FROM effect_receipts WHERE request_sha256=? AND agent_id=? AND run_id IS ? AND state='withdrawn'
                 AND attempts=0 AND grant_ref IS NOT ? ORDER BY rowid DESC LIMIT 1",
                (&digest, &agent, run.as_ref().map(|(_, run)| run), &grant_ref),
                |r| r.get(0),
            )
            .optional()?;
        Ok(Permit::Go(Box::new(EffectIntent {
            operation_id: again.unwrap_or_else(|| wish.operation_id.clone()),
            agent_id: wish.agent_id,
            task_id: task.map_err(|_| StoreError::Reconcile)?,
            run_id: run.as_ref().map(|(_, run)| run.clone()),
            action: wish.action.clone(),
            destination: wish.destination.clone(),
            payload: wish.payload.clone(),
            grant_ref,
        })))
    };
    if grants.iter().any(|grant| grant.as_str() == wish.action) {
        return go(PROJECT.into());
    }
    let task = run.as_ref().map(|(task, _)| task.as_str());
    let asked: Option<(String, String)> = tx
        .query_row(
            &format!("SELECT id,status FROM gates g WHERE {SAME} AND status<>'expired'
             AND (g.payload_json->>'$.revision' IS NULL OR g.payload_json->>'$.revision'=(SELECT revision FROM work_items WHERE id=?3))
             AND NOT EXISTS(SELECT 1 FROM effect_receipts e WHERE e.grant_ref=g.id) ORDER BY rowid DESC LIMIT 1"),
            (&agent, &digest, task),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((id, status)) = asked {
        return match status.as_str() {
            "approved" => go(id),
            "pending" => Ok(Permit::Ask(id.parse().map_err(|_| StoreError::Reconcile)?)),
            _ => Ok(Permit::No("a person refused it")),
        };
    }
    spent(tx, (&agent, &digest, task), None)?;
    let id: GateId = project::new_id("gat_");
    let requests = [Asked {
        what: wish.what.clone(),
        tool: wish.action.clone(),
        params: json!({ "destination": wish.destination, "payload": wish.payload }),
        sha256: digest.clone(),
    }];
    // The history says nothing of it: the turn that asks is writing there.
    tx.execute(
        &format!("INSERT INTO gates(id,workspace_id,work_item_id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
         SELECT ?1,a.workspace_id,?2,a.id,'approval',
           coalesce((SELECT origin_role FROM work_items WHERE id=?2),'unknown'),'A Session wants to change something outside',?3,{NOW}
         FROM agents a WHERE a.id=?4"),
        (id.to_string(), run.as_ref().map(|(task, _)| task),
         json!({ "requests": requests, "request_sha256": digest }).to_string(), &agent),
    )?;
    // A person allows it for the work as it is now.
    tx.execute(
        "UPDATE gates SET payload_json=json_set(payload_json,'$.revision',(SELECT revision FROM work_items WHERE id=gates.work_item_id))
         WHERE id=? AND work_item_id IS NOT NULL",
        [id.to_string()],
    )?;
    Ok(Permit::Ask(id))
}

/// The gate `g` is about this action of this Agent, for the same work: another Task that its Session
/// goes on with has to ask by itself.
const SAME: &str =
    "g.agent_id=?1 AND g.payload_json->>'$.request_sha256'=?2 AND g.work_item_id IS ?3";

/// What was asked or allowed for the same action before holds no longer, but for `but`.
fn spent(tx: &Transaction<'_>, of: (&str, &str, Option<&str>), but: Option<&str>) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE gates AS g SET status='expired' WHERE {SAME} AND g.status IN ('approved','pending') AND g.id IS NOT ?4
             AND NOT EXISTS(SELECT 1 FROM effect_receipts e WHERE e.grant_ref=g.id AND e.state<>'withdrawn')"
        ),
        (of.0, of.1, of.2, but),
    )?;
    Ok(())
}

fn intend(tx: &Transaction<'_>, new: &EffectIntent) -> Result<EffectView> {
    if new.operation_id.trim().is_empty() || (new.run_id.is_some() && new.task_id.is_none()) {
        return Err(StoreError::InvalidEvent);
    }
    // Shown to whoever approves it, so it is all that will be sent, and where.
    let digest = digest(&new.action, &new.destination, &new.payload)?;
    let prior: Option<(String, String, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT request_sha256,agent_id,work_item_id,run_id FROM effect_receipts WHERE operation_id=?",
            [&new.operation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let task = new.task_id.map(|id| id.to_string());
    let agent = new.agent_id.to_string();
    let same = (&*agent, &*digest, task.as_deref());
    if let Some(prior) = prior {
        if prior
            != (
                digest.clone(),
                agent.clone(),
                task.clone(),
                new.run_id.clone(),
            )
        {
            return Err(StoreError::KeyConflict);
        }
        // Withdrawn, it was never sent. The permission before is used up by that.
        let before: Option<Option<String>> = tx
            .query_row(
                "SELECT grant_ref FROM effect_receipts WHERE operation_id=? AND state='withdrawn' AND attempts=0 AND grant_ref IS NOT ?",
                (&new.operation_id, &new.grant_ref),
                |r| r.get(0),
            )
            .optional()?;
        if let Some(before) = before {
            tx.execute(
                "UPDATE gates SET status='expired' WHERE id=? AND status='approved'",
                [before],
            )?;
            tx.execute(
                &format!("UPDATE effect_receipts SET state='pending',grant_ref=?,last_error=NULL,updated_at={NOW} WHERE operation_id=?"),
                (&new.grant_ref, &new.operation_id),
            )?;
            allowed(tx, &new.operation_id)?;
            spent(tx, same, Some(&new.grant_ref))?;
        }
        return at(tx, &new.operation_id);
    }
    tx.execute(
        &format!("INSERT INTO effect_receipts(id,operation_id,work_item_id,run_id,agent_id,action,destination,request_sha256,payload_json,grant_ref,created_at,updated_at)
         VALUES(?,?,?,?,?,?,?,?,?,?,{NOW},{NOW})"),
        (format!("eff_{}", ulid::Ulid::generate()), &new.operation_id, &task, &new.run_id, &agent,
         &new.action, &new.destination, &digest, new.payload.to_string(), &new.grant_ref),
    )?;
    // Refused, it is as if it had never been asked for.
    allowed(tx, &new.operation_id)?;
    // Something else can have allowed it meanwhile. It was asked for once, and is done once.
    spent(tx, same, Some(&new.grant_ref))?;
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
    // Held, not withdrawn: once the stop is released it is judged again.
    if estop::holds(tx, id)? {
        return Ok(EffectClaim::Taken(now.state));
    }
    let why = match allowed(tx, id) {
        Ok(()) => None,
        Err(StoreError::CannotRun(why)) => Some(why.to_owned()),
        Err(StoreError::Refused(why)) => Some(why),
        Err(e) => return Err(e),
    };
    if let Some(why) = why {
        put(tx, id, "withdrawn", None, Some(&why))?;
        return Ok(EffectClaim::Withdrawn(why));
    }
    let payload: String = tx.query_row(
        &format!("UPDATE effect_receipts SET state='sending',attempts=attempts+1,updated_at={NOW} WHERE operation_id=? RETURNING payload_json"),
        [id],
        |r| r.get(0),
    )?;
    Ok(EffectClaim::Send(serde_json::from_str(&payload)?))
}

pub(super) fn settle(tx: &Transaction<'_>, id: &str, fact: &EffectFact) -> Result<EffectView> {
    let now = at(tx, id)?;
    match (now.state.as_str(), fact) {
        // Never claimed, so nobody can know anything about it.
        ("pending" | "withdrawn" | "dropped", _) => return Err(StoreError::Conflict),
        // The first proof counts. A second answer or a late doubt changes nothing.
        ("sent", _)
        | (
            "failed",
            EffectFact::Unknown(_) | EffectFact::NeverArrived(_) | EffectFact::Accepted(_),
        ) => {}
        // It stays open until the other side has done it.
        (_, EffectFact::Accepted(external)) => put(tx, id, "sending", Some(external), None)?,
        (_, EffectFact::Arrived(external)) => put(tx, id, "sent", Some(external), None)?,
        (_, EffectFact::NeverArrived(why)) => put(tx, id, "failed", None, Some(why))?,
        (_, EffectFact::Unknown(why)) => put(tx, id, "unknown", None, Some(why))?,
    }
    at(tx, id)
}

fn unsettled(tx: &Transaction<'_>) -> Result<Vec<EffectView>> {
    tx.execute(
        &format!("UPDATE effect_receipts SET state='unknown',last_error='nobody saw what became of it',updated_at={NOW} WHERE state='sending' AND external_ref IS NULL AND action NOT IN ('line','client_call')"),
        [],
    )?;
    open(tx)
}

fn open(db: &Connection) -> Result<Vec<EffectView>> {
    let mut query = db.prepare(&format!(
        "SELECT {OF} FROM effect_receipts WHERE state IN ('pending','sending','unknown') AND connector_id IS NULL AND action NOT IN ('line','client_call') ORDER BY rowid"
    ))?;
    Ok(query
        .query_map([], view)?
        .collect::<rusqlite::Result<_>>()?)
}

impl EffectStore for StorePool {
    async fn permit(&self, wish: &Wish) -> StoreResult<Permit> {
        let wish = wish.clone();
        self.queued(move |tx| permit(tx, &wish)).await
    }

    async fn code_of(&self, session: AgentId) -> StoreResult<PathBuf> {
        self.reading(move |db| {
            let root: String = db.query_row(
                "SELECT c.root_path FROM agents a JOIN workspaces k ON k.id=a.workspace_id
                 JOIN checkouts c ON c.id=k.checkout_id WHERE a.id=?",
                [session.to_string()],
                |r| r.get(0),
            )?;
            Ok(root.into())
        })
        .await
    }

    async fn open_effects(&self) -> StoreResult<Vec<EffectView>> {
        self.reading(open).await
    }

    async fn intend(&self, intent: &EffectIntent) -> StoreResult<EffectView> {
        let intent = intent.clone();
        let agent = intent.agent_id.to_string();
        // The same thing asked for again has another operation.
        let request = digest(&intent.action, &intent.destination, &intent.payload);
        let request = request.map_err(sei_types::error::SeiError::from)?;
        self.queued(move |tx| super::talk::holds_up(tx, &agent, &request))
            .await?;
        self.queued(move |tx| intend(tx, &intent)).await
    }

    async fn claim_effect(&self, operation_id: &str) -> StoreResult<EffectClaim> {
        let id = operation_id.to_owned();
        self.queued(move |tx| claim(tx, &id)).await
    }

    async fn withdraw_effect(&self, operation_id: &str, why: &str) -> StoreResult<EffectView> {
        let (id, why) = (operation_id.to_owned(), why.to_owned());
        self.queued(move |tx| {
            if at(tx, &id)?.state == "pending" {
                put(tx, &id, "withdrawn", None, Some(&why))?;
            }
            at(tx, &id)
        })
        .await
    }

    async fn settle_effect(&self, operation_id: &str, fact: EffectFact) -> StoreResult<EffectView> {
        let id = operation_id.to_owned();
        self.queued(move |tx| settle(tx, &id, &fact)).await
    }

    async fn unsettled_effects(&self) -> StoreResult<Vec<EffectView>> {
        self.queued(unsettled).await
    }
}
