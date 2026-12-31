//! A host installs the verifier at startup. Retry requests can only name evidence.
use super::{Result, StoreError, StorePool, replay};
use rusqlite::{OptionalExtension, Transaction, params};
use sei_types::{
    event::RetryIntent,
    id::{AgentId, EventId, SpaceId},
    sanitize::canonical_content_sha256,
    store::{
        CommitReceipt, DispatchTarget, DispatchTask, RetryEvidenceRefs, RetryRequest, StorageWrite,
        StoreCaller,
    },
};
use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

/// Implementations authenticate their own immutable journal. A fence must prevent the
/// named executor from ever sending again, even after restart. Inventory closure covers
/// all effect producers for the attempt. Reading this interface never sends or fences.
pub trait RetryEvidenceSource: Send + Sync {
    fn closed_attempt(
        &self,
        space: SpaceId,
        agent: AgentId,
        attempt: EventId,
    ) -> Option<ClosedAttempt>;
}

/// The original authenticated billing identity. The store rechecks the binding and
/// reads current ledger values. A subscription snapshot expires with its window.
pub enum RetryBilling {
    ApiKey {
        account_ref: String,
        fingerprint: String,
    },
    Subscription {
        account_ref: String,
        window_key: String,
        ends_at: time::OffsetDateTime,
    },
}

pub struct JournalRecord {
    pub position: NonZeroU64,
    pub digest: [u8; 32],
}

/// Returned only for durable exclusion of native consumption, established with the fence
/// in force. Operation IDs and their request hashes come from the closed producer inventory.
pub struct ClosedAttempt {
    pub space: SpaceId,
    pub agent: AgentId,
    pub attempt: EventId,
    pub input: EventId,
    pub target: DispatchTarget,
    pub provider: String,
    pub billing: RetryBilling,
    pub fence: JournalRecord,
    pub nonconsumption: JournalRecord,
    pub inventory: JournalRecord,
    pub effects: BTreeMap<String, String>,
}

impl StorePool {
    /// Register the trusted adapter for this provider on this host handle.
    pub fn with_retry_evidence(
        mut self,
        provider: String,
        source: Arc<dyn RetryEvidenceSource>,
    ) -> Self {
        self.retry_source = Some((provider, source));
        self
    }

    pub(super) fn retry_evidence(
        &self,
        caller: &StoreCaller,
        batch: &[StorageWrite],
    ) -> Result<Option<ClosedAttempt>> {
        let (
            StoreCaller::Host,
            [StorageWrite::Request(op), StorageWrite::RetryDispatch(req)],
            Some((provider, source)),
        ) = (caller, batch, &self.retry_source)
        else {
            return Ok(None);
        };
        let space: Option<String> = self.read_in_own_transaction(|db| {
            let tx=db.unchecked_transaction()?;
            super::authorization::authorize(&tx,caller,batch)?;
            Ok(tx.query_row("SELECT s.space_id FROM timeline_events i JOIN physical_sessions p ON p.id=i.physical_session_id
                JOIN space_state s ON s.singleton=1 WHERE i.id=? AND i.agent_id=? AND p.provider=?
                AND NOT EXISTS (SELECT 1 FROM timeline_events WHERE id=?)",
                params![req.previous_attempt.to_string(),op.expected.agent_id.to_string(),provider,op.id.to_string()], |r|r.get(0)).optional()?)
        })?;
        let Some(space) = space else { return Ok(None) };
        let space = space.parse().map_err(|_| StoreError::Reconcile)?;
        Ok(source.closed_attempt(space, op.expected.agent_id, req.previous_attempt))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredRetry {
    pub intent: RetryIntent,
    pub evidence: RetryEvidenceRefs,
    pub store_operation: replay::StoredProof,
}

impl StoredRetry {
    pub(super) fn decode(json: &str, hash: &str, id: &str) -> Result<Self> {
        let stored: Self = replay::checked_payload(json, hash)?;
        stored.store_operation.validate(id)?;
        let proof = &stored.store_operation;
        if proof.caller != "host"
            || proof.method != "queue.retry"
            || proof.result.appended != [proof.operation_id]
            || !proof.result.forks.is_empty()
            || !stored.intent.valid(proof.operation_id)
        {
            return Err(StoreError::Reconcile);
        }
        Ok(stored)
    }
}

pub(super) fn record(
    tx: &Transaction<'_>,
    proof: &replay::OperationProof<'_>,
    req: &RetryRequest,
    closed: &ClosedAttempt,
) -> Result<CommitReceipt> {
    let op = proof.op;
    let agent = op.expected.agent_id;
    let input = req.dispatch.input_id;
    let target = &req.dispatch.target;
    let intent = RetryIntent {
        capture: Default::default(),
        scope: sei_types::event::TurnScope::Turn,
        phase: sei_types::event::DispatchPhase::DispatchIntent,
        target: target.clone(),
        input_id: input,
        previous_attempt: req.previous_attempt,
        attempt_id: op.id,
    };
    if !intent.valid(op.id)
        || closed.attempt != req.previous_attempt
        || closed.input != input
        || closed.agent != agent
        || closed.target.queue_item_id != target.queue_item_id
        || closed.target.task.as_ref().map(|t| (t.task_id, &t.run_id))
            != target.task.as_ref().map(|t| (t.task_id, &t.run_id))
        || closed.fence.position > closed.nonconsumption.position
        || closed.inventory.position <= closed.nonconsumption.position
        || req.evidence.fence != closed.fence.digest
        || req.evidence.nonconsumption != closed.nonconsumption.digest
        || req.evidence.inventory != closed.inventory.digest
    {
        return Err(StoreError::Reconcile);
    }
    super::segment::check_head(tx, &op.expected)?;
    let agent = agent.to_string();
    verify_chain(tx, op, req, closed)?;
    let binding = closed.target.physical_session_id.to_string();
    let row=tx.query_row(&format!("SELECT e.payload_json,e.content_sha256 FROM agent_queue_items q
        JOIN agents a ON a.id=q.agent_id JOIN space_state s ON s.singleton=1
        JOIN physical_sessions p ON p.id=a.active_physical_session_id AND p.agent_id=a.id
        JOIN physical_sessions old ON old.id=? AND old.agent_id=a.id
        JOIN timeline_events e ON e.id=q.input_event_id AND e.agent_id=a.id
        LEFT JOIN agents owner ON owner.id={}
        LEFT JOIN work_items task ON task.id=q.target_task_id
        WHERE s.space_id=? AND s.space_generation=? AND s.transfer_state='normal' AND s.estop_at IS NULL
        AND p.id=? AND p.status='active' AND p.provider=old.provider AND old.provider=? AND p.account_ref IS old.account_ref
        AND p.native_session_id IS NOT NULL
        AND a.status='idle' AND a.deleted_at IS NULL AND q.agent_id=? AND q.id=? AND q.status='dispatched'
        AND q.input_event_id=? AND q.target_task_id IS ? AND q.content IS NULL AND q.channel=?
        AND e.kind='message.user' AND e.actor_kind='user' AND e.codec=0 AND e.schema_version=1
        AND e.channel=q.channel AND e.subagent_key IS NULL AND e.segment_id=?
        AND e.seq>max(a.context_reset_seq,coalesce(owner.context_reset_seq,0),coalesce(task.context_reset_seq,0))
        AND NOT EXISTS(SELECT 1 FROM gates g WHERE g.status='pending' AND coalesce(g.payload_json->'$.conflict',g.payload_json->'$.stuck',g.payload_json->'$.look',g.payload_json->'$.plan') IS NULL AND (g.agent_id=q.agent_id OR g.work_item_id=q.target_task_id))
        AND NOT EXISTS(SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND state='pending')", super::forest::lead("a")),
        params![binding,closed.space.to_string(),i64::try_from(target.space_generation.get()).map_err(|_|StoreError::Conflict)?,
        target.physical_session_id.to_string(),closed.provider,agent,target.queue_item_id.to_string(),input.to_string(),
        target.task.as_ref().map(|t|t.task_id.to_string()),serde_json::to_value(op.channel)?.as_str(),op.expected.head_segment_id],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?.ok_or(StoreError::Reconcile)?;
    super::dispatch::require_current_task(tx, &agent, target)?;
    // A later acknowledgment may contradict the closure of any earlier attempt of this input.
    let contradiction=tx.query_row("SELECT EXISTS(SELECT 1 FROM timeline_events i JOIN timeline_events e
        ON e.segment_id=i.segment_id AND e.stream_seq>i.stream_seq AND e.agent_id=i.agent_id
        WHERE i.segment_id=?1 AND i.causation_event_id=?2 AND i.schema_version IN (3,5) AND i.kind='execution.observed'
          AND (e.causation_event_id=i.id OR (e.physical_session_id=i.physical_session_id AND e.turn_id=i.turn_id))
          AND (e.kind IN ('native.confirmed','tool.call','tool.result','message.assistant')
               OR (e.kind='execution.observed' AND e.schema_version NOT IN (3,5)
                   AND NOT (e.schema_version=1 AND e.codec=0 AND e.actor_kind='system'
                       AND sei_not_run(e.payload_json,e.content_sha256)))))",
        (op.expected.head_segment_id,input.to_string()),|r|r.get::<_,bool>(0))?;
    if contradiction {
        return Err(StoreError::Reconcile);
    }
    check_inventory(tx, closed)?;
    check_budget(tx, &agent, target, &closed.billing)?;
    let payload: serde_json::Value = serde_json::from_str(&row.0)?;
    if canonical_content_sha256(&payload)? != row.1 {
        return Err(StoreError::Reconcile);
    }
    let text = payload
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or(StoreError::Reconcile)?;
    let seq = op
        .expected
        .stream_seq
        .checked_add(1)
        .ok_or(StoreError::Conflict)?;
    let mut receipt = CommitReceipt {
        appended: vec![op.id],
        ..Default::default()
    };
    let payload = serde_json::to_value(StoredRetry {
        intent,
        evidence: req.evidence.clone(),
        store_operation: proof.stored(&receipt),
    })?;
    tx.execute("INSERT INTO timeline_events(id,schema_version,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,
        acts_for_role,turn_id,causation_event_id,physical_session_id,actor_kind,kind,payload_json,content_sha256,occurred_at)
        VALUES(?,5,?,?,?,?,?,'owner',?,?,?,'system','execution.observed',?,?,?)",
        params![op.id.to_string(),op.expected.head_segment_id,seq,seq,agent,serde_json::to_value(op.channel)?.as_str(),
            target.turn_id,input.to_string(),target.physical_session_id.to_string(),payload.to_string(),canonical_content_sha256(&payload)?,op.occurred_at])?;
    receipt.delivery = Some(text.to_owned());
    Ok(receipt)
}

fn verify_chain(
    tx: &Transaction<'_>,
    op: &sei_types::store::HostOperation,
    req: &RetryRequest,
    closed: &ClosedAttempt,
) -> Result<()> {
    let input = req.dispatch.input_id;
    let mut query=tx.prepare_cached("SELECT i.id,i.schema_version,i.codec,i.payload_json,i.content_sha256,
        i.physical_session_id,i.turn_id,i.stream_seq,e.batch_end_stream_seq
        FROM timeline_events e JOIN timeline_events i ON i.segment_id=e.segment_id AND i.stream_seq>=e.batch_end_stream_seq
        WHERE e.id=? AND e.segment_id=? AND i.agent_id=e.agent_id AND i.kind='execution.observed'
         AND i.schema_version IN (3,5) AND i.actor_kind='system' AND i.subagent_key IS NULL
         AND i.causation_event_id=e.id ORDER BY i.stream_seq")?;
    let mut rows = query.query((input.to_string(), op.expected.head_segment_id))?;
    let mut previous = None;
    let mut latest = None;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if row.get::<_, i64>(2)? != 0 {
            return Err(StoreError::Reconcile);
        }
        let json: String = row.get(3)?;
        let hash: String = row.get(4)?;
        let (target, bound_input) = match (row.get::<_, u32>(1)?, previous) {
            (sei_types::schema::DISPATCH_INTENT_VERSION, None)
                if row.get::<_, i64>(7)? == row.get::<_, i64>(8)? =>
            {
                attempt_target(
                    sei_types::schema::DISPATCH_INTENT_VERSION,
                    &json,
                    &hash,
                    &id,
                )?
            }
            (sei_types::schema::RETRY_INTENT_VERSION, Some(parent)) => {
                let stored = StoredRetry::decode(&json, &hash, &id)?;
                if stored.intent.previous_attempt != parent
                    || stored.evidence.fence == req.evidence.fence
                    || stored.evidence.nonconsumption == req.evidence.nonconsumption
                    || stored.evidence.inventory == req.evidence.inventory
                {
                    return Err(StoreError::Reconcile);
                }
                (stored.intent.target, stored.intent.input_id)
            }
            _ => return Err(StoreError::Reconcile),
        };
        if input != bound_input
            || target.physical_session_id.to_string() != row.get::<_, String>(5)?
            || target.turn_id != row.get::<_, String>(6)?
            || target.queue_item_id != req.dispatch.target.queue_item_id
        {
            return Err(StoreError::Reconcile);
        }
        previous = Some(id.parse().map_err(|_| StoreError::Reconcile)?);
        latest = Some(target);
    }
    if previous != Some(req.previous_attempt) {
        return Err(StoreError::Conflict);
    }
    if latest.as_ref() != Some(&closed.target) {
        return Err(StoreError::Reconcile);
    }
    Ok(())
}

pub(super) fn attempt_target(
    version: u32,
    json: &str,
    hash: &str,
    id: &str,
) -> Result<(DispatchTarget, EventId)> {
    match version {
        sei_types::schema::DISPATCH_INTENT_VERSION => {
            let stored = super::dispatch::StoredDispatch::decode(json, hash, id)?;
            Ok((
                stored.dispatch.target,
                stored.store_operation.result.appended[0],
            ))
        }
        sei_types::schema::RETRY_INTENT_VERSION => {
            let stored = StoredRetry::decode(json, hash, id)?;
            Ok((stored.intent.target, stored.intent.input_id))
        }
        _ => Err(StoreError::Reconcile),
    }
}

/// Refused while it is not known what an action towards the outside did.
pub(super) fn effects_settled(
    tx: &Transaction<'_>,
    agent: &str,
    task: Option<&DispatchTask>,
) -> Result<()> {
    let unresolved: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM effect_receipts
        WHERE state IN ('pending','sending','unknown') AND (agent_id=?1 OR agent_id IS NULL AND action<>'request')
          AND (work_item_id IS ?2 OR work_item_id IS NULL) AND (run_id IS ?3 OR run_id IS NULL))",
        params![
            agent,
            task.map(|t| t.task_id.to_string()),
            task.map(|t| &t.run_id)
        ],
        |r| r.get(0),
    )?;
    if unresolved {
        return Err(StoreError::Reconcile);
    }
    Ok(())
}

fn check_inventory(tx: &Transaction<'_>, closed: &ClosedAttempt) -> Result<()> {
    let task = closed.target.task.as_ref();
    let agent = closed.agent.to_string();
    let task_id = task.map(|t| t.task_id.to_string());
    let run = task.map(|t| &t.run_id);
    effects_settled(tx, &agent, task)?;
    let mut verify = tx.prepare_cached(
        "SELECT 1 FROM effect_receipts WHERE operation_id=? AND request_sha256=?
        AND state IN ('withdrawn','dropped') AND (agent_id=? OR agent_id IS NULL)
        AND (work_item_id IS ? OR work_item_id IS NULL) AND (run_id IS ? OR run_id IS NULL)",
    )?;
    for (id, hash) in &closed.effects {
        if !verify.exists(params![id, hash, agent, task_id, run])? {
            return Err(StoreError::Reconcile);
        }
    }
    Ok(())
}

fn check_budget(
    tx: &Transaction<'_>,
    agent: &str,
    target: &DispatchTarget,
    billing: &RetryBilling,
) -> Result<()> {
    let task = target.task.as_ref();
    let (owner,account,policy,explicit): (String,Option<String>,Option<String>,bool) = tx.query_row(
        &format!("SELECT owner.id,p.account_ref,owner.policy_json,
            EXISTS({} SELECT 1 FROM up JOIN work_items p ON p.id=up.id WHERE p.budget_json IS NOT NULL) OR r.budget_json IS NOT NULL
         FROM agents a JOIN agents owner ON owner.id={}
         JOIN physical_sessions p ON p.id=a.active_physical_session_id LEFT JOIN work_items w ON w.id=?2
         LEFT JOIN runs r ON r.id=?3 WHERE a.id=?1", super::graph::UP, super::forest::lead("a")),
        params![agent,task.map(|t|t.task_id.to_string()),task.map(|t|&t.run_id)],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    let policy: sei_types::policy::Policy = serde_json::from_str(policy.as_deref().unwrap_or("{}"))
        .map_err(|_| StoreError::Reconcile)?;
    // Run admission owns these overrides and token limits. They need its resolved budget.
    if explicit || (task.is_some() && policy.budget.max_tokens_per_task.is_some()) {
        return Err(StoreError::Reconcile);
    }
    let today: String = tx.query_row("SELECT date('now')", [], |r| r.get(0))?;
    let (kind, scope, window, configured) = match billing {
        RetryBilling::ApiKey {
            account_ref,
            fingerprint,
        } if account.as_ref() == Some(account_ref)
            && !account_ref.is_empty()
            && !fingerprint.is_empty() =>
        {
            (
                "api_key_daily",
                fingerprint.as_str(),
                today.as_str(),
                policy.budget.max_usd_per_day,
            )
        }
        RetryBilling::Subscription {
            account_ref,
            window_key,
            ends_at,
        } if account.as_ref() == Some(account_ref)
            && !account_ref.is_empty()
            && !window_key.is_empty()
            && tx.query_row(
                "SELECT ?>unixepoch('now')",
                [ends_at.unix_timestamp()],
                |r| r.get::<_, bool>(0),
            )? =>
        {
            ("bot_sub", owner.as_str(), window_key.as_str(), None)
        }
        _ => return Err(StoreError::Reconcile),
    };
    let check = |kind: &str,
                 id: &str,
                 window: &str,
                 configured: Option<sei_types::policy::SpendingLimit>|
     -> Result<()> {
        let amounts: Option<(i64, i64)> = tx
            .query_row(
                "SELECT spent_microusd,limit_microusd FROM budget_ledgers
            WHERE scope_kind=? AND scope_id=? AND window_key=?",
                (kind, id, window),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match amounts {
            Some((spent, limit))
                if spent >= limit
                    || configured.is_some_and(|cap| (spent as f64) / 1_000_000.0 >= cap.usd()) =>
            {
                Err(StoreError::BudgetExceeded)
            }
            None if configured.is_some() => Err(StoreError::Reconcile),
            _ => Ok(()),
        }
    };
    check(kind, scope, window, configured)?;
    if let Some(task) = task {
        check(
            "work_item",
            &task.task_id.to_string(),
            "lifetime",
            policy.budget.max_usd_per_task_estimated,
        )?;
        let above: Vec<String> = tx
            .prepare_cached(&format!(
                "SELECT up.id FROM ({} SELECT id FROM up) up",
                super::graph::UP.replace("SELECT w.id UNION", "SELECT ?1 UNION")
            ))?
            .query_map([task.task_id.to_string()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in above {
            check("work_item", &id, "lifetime", None)?;
        }
    }
    Ok(())
}
