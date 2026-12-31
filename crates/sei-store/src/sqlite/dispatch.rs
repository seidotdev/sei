use super::{Result, StoreError, replay, segment, timeline};
use rusqlite::{OptionalExtension, Transaction, params};
use sei_types::{
    event::{DispatchIntent, DispatchPhase, EventContent, Message, TurnScope},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, DISPATCH_INTENT_VERSION, TrustRole},
    store::{CommitReceipt, DispatchRequest, InputOrigin, NewEvent},
    transcript::Sourced,
};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredDispatch {
    pub dispatch: DispatchIntent,
    pub store_operation: replay::StoredProof,
}

impl StoredDispatch {
    pub(super) fn decode(json: &str, hash: &str, id: &str) -> Result<Self> {
        let stored: Self = replay::checked_payload(json, hash)?;
        stored.store_operation.validate(id)?;
        let proof = &stored.store_operation;
        if proof.caller != "host"
            || proof.method != "queue.dispatch"
            || proof.result.appended.len() != 2
            || !proof.result.forks.is_empty()
            || proof.result.appended[0] == proof.operation_id
            || stored.dispatch.target.turn_id.trim().is_empty()
        {
            return Err(StoreError::Reconcile);
        }
        Ok(stored)
    }
}

pub(super) fn record(
    tx: &Transaction<'_>,
    proof: &replay::OperationProof<'_>,
    req: &DispatchRequest,
) -> Result<CommitReceipt> {
    let op = proof.op;
    let head = &op.expected;
    segment::check_head(tx, head)?;
    let target = &req.target;
    if target.turn_id.trim().is_empty() || req.input_id == op.id {
        return Err(StoreError::InvalidEvent);
    }
    let agent = head.agent_id.to_string();
    let binding = target.physical_session_id.to_string();
    let queue = target.queue_item_id.to_string();
    if has_unconfirmed(tx, &agent)? {
        return Err(StoreError::Reconcile);
    }
    if has_unsettled(tx, &agent)? {
        return Err(StoreError::Conflict);
    }
    let space_generation =
        i64::try_from(target.space_generation.get()).map_err(|_| StoreError::Conflict)?;
    let channel = serde_json::to_value(op.channel)?;
    let row = tx.query_row("SELECT q.content FROM agent_queue_items q
        JOIN agents a ON a.id=q.agent_id JOIN physical_sessions p ON p.id=a.active_physical_session_id AND p.agent_id=a.id
        JOIN space_state s ON s.singleton=1
        WHERE q.id=?1 AND q.agent_id=?2 AND p.id=?3
          AND ((p.status='active' AND p.native_session_id IS NOT NULL
                AND a.status='idle' AND (a.kind='session')=?5)
            -- Or a Bot or a delegated Session without a Task, opened for this one input just now.
            OR (p.status='delivering' AND a.status='running' AND NOT ?5
                AND NOT EXISTS (SELECT 1 FROM work_items w WHERE w.active_agent_id=a.id AND w.held_by_member_id IS NULL)
                AND NOT EXISTS (SELECT 1 FROM timeline_events old WHERE old.physical_session_id=p.id)))
          AND a.paused_at IS NULL AND s.space_generation=?4 AND (s.estop_at IS NULL OR a.bot_role IN ('space_coordinator','project_coordinator')) AND s.transfer_state='normal' AND q.status='pending' AND q.input_event_id IS NULL AND q.content IS NOT NULL
          AND length(CAST(q.content AS BLOB))<=?7 AND q.channel=?6 AND q.provider_switch_json IS NULL
          AND (q.model_config_json IS NULL OR ((a.kind='session' OR p.status='delivering') AND json_extract(q.model_config_json,'$.provider')=p.provider
            AND (json_extract(q.model_config_json,'$.model') IS NULL OR json_extract(q.model_config_json,'$.model')=p.model)))
          AND NOT EXISTS (SELECT 1 FROM gates g WHERE g.status='pending' AND coalesce(g.payload_json->'$.conflict',g.payload_json->'$.stuck',g.payload_json->'$.look',g.payload_json->'$.plan',g.payload_json->'$.duty_id') IS NULL AND (g.agent_id=q.agent_id OR g.work_item_id=q.target_task_id))
          AND NOT EXISTS (SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND state='pending')
          AND q.urgency='queued' AND NOT EXISTS (
              SELECT 1 FROM agent_queue_items prior WHERE prior.agent_id=q.agent_id AND prior.status='pending'
                AND prior.id<>q.id AND (prior.urgency<>'queued' OR prior.position<=q.position))",
        params![queue, agent, binding, space_generation, target.task.is_some(), channel.as_str(), super::group_commit::MAX_BATCH_BYTES as i64],
        |r| r.get::<_, String>(0),
    ).optional()?;
    let content = row.ok_or(StoreError::Conflict)?;
    require_current_task(tx, &agent, target)?;
    let input_seq = head.stream_seq.checked_add(1).ok_or(StoreError::Conflict)?;
    let end = input_seq.checked_add(1).ok_or(StoreError::Conflict)?;
    let input = NewEvent {
        id: req.input_id,
        channel: op.channel,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: Some(target.turn_id.clone()),
        causation_event_id: None,
        trace_id: None,
        physical_session_id: Some(target.physical_session_id),
        raw_event_id: None,
        actor_kind: match req.origin {
            InputOrigin::Host {} => ActorKind::System,
            InputOrigin::Session(_) => ActorKind::Agent,
            _ => ActorKind::User,
        },
        is_state_block: false,
        occurred_at: op.occurred_at.clone(),
        content: EventContent::User(Sourced {
            provenance: None,
            content: Message {
                text: content.clone(),
                content_blocks: super::attachments::blocks(&super::attachments::of_input(
                    tx, &queue,
                )?),
            },
        }),
    };
    timeline::insert(
        tx,
        head,
        input_seq,
        end,
        &input,
        timeline::Evidence::Append(None),
    )?;
    let mut receipt = CommitReceipt {
        appended: vec![input.id, op.id],
        ..Default::default()
    };
    let stored = StoredDispatch {
        dispatch: DispatchIntent {
            capture: Default::default(),
            scope: TurnScope::Turn,
            phase: DispatchPhase::DispatchIntent,
            target: target.clone(),
        },
        store_operation: proof.stored(&receipt),
    };
    let payload = serde_json::to_value(stored)?;
    let inserted = tx.execute("INSERT INTO timeline_events(id,schema_version,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,
        turn_id,causation_event_id,physical_session_id,actor_kind,kind,payload_json,content_sha256,occurred_at)
        SELECT ?,?,segment_id, batch_end_stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,turn_id,id,
        physical_session_id,'system','execution.observed',?,?,occurred_at FROM timeline_events WHERE id=?",
        params![op.id.to_string(),DISPATCH_INTENT_VERSION,payload.to_string(),canonical_content_sha256(&payload)?,input.id.to_string()])?;
    if inserted != 1 {
        return Err(StoreError::Conflict);
    }
    let updated = tx.execute("UPDATE agent_queue_items SET status='dispatched',input_event_id=?,content=NULL,attachments_json=NULL,updated_at=?
        WHERE id=? AND status='pending' AND input_event_id IS NULL",(input.id.to_string(), &op.occurred_at, queue))?;
    if updated != 1 {
        return Err(StoreError::Conflict);
    }
    receipt.delivery = Some(content);
    Ok(receipt)
}

pub(super) fn require_current_task(
    tx: &Transaction<'_>,
    agent: &str,
    target: &sei_types::store::DispatchTarget,
) -> Result<()> {
    let binding = target.physical_session_id.to_string();
    if let Some(task) = &target.task {
        let generation = i64::try_from(task.generation.get()).map_err(|_| StoreError::Conflict)?;
        let attempt = i64::try_from(task.attempt_no.get()).map_err(|_| StoreError::Conflict)?;
        let current: bool = tx.query_row(&format!("SELECT EXISTS(SELECT 1 FROM work_items w JOIN runs r ON r.task_id=w.id
            JOIN run_attempts ra ON ra.run_id=r.id AND ra.attempt_no=r.attempt_no
            WHERE NOT ({})
              AND NOT EXISTS (SELECT 1 FROM projects z WHERE z.id=w.project_id AND z.paused_at IS NOT NULL)
              AND NOT EXISTS ({} SELECT 1 FROM up JOIN gates g ON g.work_item_id=up.id JOIN work_items p ON p.id=up.id WHERE p.id<>w.id AND p.kind='goal' AND g.status='pending' AND g.payload_json->>'$.duty_id' IS NULL)
              AND w.held_by_member_id IS NULL AND w.blocked_by IS NULL AND w.plan_status='ready'
              AND w.id=?1 AND w.active_agent_id=?2 AND w.bound_agent_id=?2 AND w.lifecycle IN ('open','completing') AND r.agent_id=?2
              AND r.id=?3 AND r.generation=?4 AND ra.generation=r.generation AND r.attempt_no=?5 AND ra.physical_session_id=?6
              AND r.outcome IS NULL AND r.ended_at IS NULL AND ra.ended_at IS NULL
              AND NOT EXISTS(SELECT 1 FROM work_items other WHERE other.active_agent_id=?2 AND other.id<>w.id))", super::estop::OF_WORK, super::graph::UP),
            params![task.task_id.to_string(),agent,task.run_id,generation,attempt,binding], |r|r.get(0))?;
        if !current {
            return Err(StoreError::Conflict);
        }
    }
    Ok(())
}

// Resolve retry positions once per statement. The original intent already has an indexed batch end.
pub(super) fn retry_positions(segments: &str) -> String {
    format!(
        "WITH retry_positions AS MATERIALIZED (
        SELECT causation_event_id AS input_id,max(stream_seq) AS last_seq FROM timeline_events
        WHERE segment_id IN ({segments}) AND kind='execution.observed' AND schema_version=5
          AND actor_kind='system' AND subagent_key IS NULL GROUP BY causation_event_id)"
    )
}

const QUEUE_SEGMENTS: &str = "SELECT DISTINCT e.segment_id FROM agent_queue_items q
    JOIN timeline_events e ON e.id=q.input_event_id WHERE q.agent_id=?1 AND q.status='dispatched'";

// Both forms of dispatch reference the permanent input. The newest attempt owns its confirmation.
macro_rules! latest_attempt {
    () => {
        "SELECT next.id FROM timeline_events next WHERE next.segment_id=e.segment_id
         AND next.stream_seq=coalesce((SELECT last_seq FROM retry_positions WHERE input_id=e.id),e.batch_end_stream_seq)
         AND next.agent_id=e.agent_id
         AND next.kind='execution.observed' AND next.schema_version IN (3,5)
         AND next.actor_kind='system' AND next.subagent_key IS NULL AND next.causation_event_id=e.id"
    };
}
macro_rules! unconfirmed {
    () => {
        concat!("e.kind='message.user' AND EXISTS (
    SELECT 1 FROM timeline_events first WHERE first.segment_id=e.segment_id AND first.stream_seq=e.batch_end_stream_seq
      AND first.kind='execution.observed' AND first.schema_version=3 AND first.causation_event_id=e.id) AND EXISTS (
    SELECT 1 FROM timeline_events intent WHERE intent.id=(",latest_attempt!(),")
      AND (intent.codec<>0 OR NOT EXISTS (SELECT 1 FROM timeline_events c
        WHERE c.physical_session_id=intent.physical_session_id AND c.kind='native.confirmed'
          AND c.subagent_key IS NULL AND c.actor_kind='system' AND c.schema_version=1 AND c.codec=0
          AND ((intent.schema_version=3 AND c.causation_event_id IS NULL) OR c.causation_event_id=intent.id)
          AND c.agent_id=intent.agent_id AND c.seq>intent.seq AND c.turn_id=intent.turn_id
          AND sei_confirms_input(c.payload_json,c.content_sha256,e.segment_id,e.stream_seq))))")
    };
}
// Guidance has no turn and so no intent of its own. Only a confirmation of its position counts.
macro_rules! unread_steer {
    () => {
        "e.kind='message.user' AND EXISTS (SELECT 1 FROM agent_queue_items g WHERE g.agent_id=e.agent_id
      AND g.input_event_id=e.id AND g.urgency='steer') AND NOT EXISTS (SELECT 1 FROM timeline_events c
        WHERE c.physical_session_id=e.physical_session_id AND c.kind='native.confirmed'
          AND c.subagent_key IS NULL AND c.actor_kind='system' AND c.schema_version=1 AND c.codec=0
          AND c.agent_id=e.agent_id AND c.seq>e.seq
          AND sei_confirms_input(c.payload_json,c.content_sha256,e.segment_id,e.stream_seq))"
    };
}
pub(super) const UNREAD_STEER: &str = unread_steer!();
pub(super) const UNCONFIRMED_INPUT: &str =
    concat!("((", unconfirmed!(), ") OR (", unread_steer!(), "))");

pub(super) fn register_confirmation_check(db: &rusqlite::Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    db.create_scalar_function(
        "sei_confirms_input",
        4,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            let (segment, seq): (i64, i64) = (ctx.get(2)?, ctx.get(3)?);
            let json: String = ctx.get(0)?;
            let hash: String = ctx.get(1)?;
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&json) else {
                return Ok(false);
            };
            if canonical_content_sha256(&payload).ok().as_ref() != Some(&hash) {
                return Ok(false);
            }
            let Ok(EventContent::NativeConfirmed { ranges, .. }) = serde_json::from_value(
                serde_json::json!({"kind":"native.confirmed","payload_json":payload}),
            ) else {
                return Ok(false);
            };
            Ok(ranges.as_slice().iter().any(|r| {
                r.segment_id.get() == segment as u64
                    && (r.from_stream_seq.get()..=r.to_stream_seq.get()).contains(&(seq as u64))
            }))
        },
    )?;
    db.create_scalar_function(
        "sei_settled_turn",
        2,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            use sei_types::event::{ExecutionObservation, Outcome, Phase, Source, Subject};
            let json: String = ctx.get(0)?;
            let hash: String = ctx.get(1)?;
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&json) else {
                return Ok(false);
            };
            if canonical_content_sha256(&payload).ok().as_ref() != Some(&hash) {
                return Ok(false);
            }
            let Ok(observation) = serde_json::from_value::<ExecutionObservation>(payload) else {
                return Ok(false);
            };
            let obs = observation.observation();
            Ok(matches!(obs.subject, Subject::Turn)
                && matches!(obs.phase, Phase::Settled | Phase::Reconciled)
                && matches!(
                    obs.capture.source,
                    Source::Host | Source::Verifier | Source::Harness
                )
                && matches!(obs.outcome, Some(Outcome::Succeeded)))
        },
    )?;
    db.create_scalar_function(
        "sei_not_run",
        2,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            let json: String = ctx.get(0)?;
            let hash: String = ctx.get(1)?;
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&json) else {
                return Ok(false);
            };
            if canonical_content_sha256(&payload).ok().as_ref() != Some(&hash) {
                return Ok(false);
            }
            use sei_types::event::{ExecutionObservation, Outcome, Phase, Source, Subject};
            Ok(
                serde_json::from_value::<ExecutionObservation>(payload).is_ok_and(|o| {
                    let obs = o.observation();
                    matches!(obs.subject, Subject::Turn)
                        && matches!(obs.capture.source, Source::Host | Source::Verifier)
                        && obs.phase == Phase::Reconciled
                        && matches!(obs.outcome, Some(Outcome::NotRun))
                }),
            )
        },
    )?;
    db.create_scalar_function(
        "sei_resolved_turn",
        2,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            use sei_types::event::{ExecutionObservation, Outcome, Phase, Source, Subject};
            let json: String = ctx.get(0)?;
            let hash: String = ctx.get(1)?;
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&json) else {
                return Ok(false);
            };
            if canonical_content_sha256(&payload).ok().as_ref() != Some(&hash) {
                return Ok(false);
            }
            Ok(
                serde_json::from_value::<ExecutionObservation>(payload).is_ok_and(|o| {
                    let obs = o.observation();
                    matches!(obs.subject, Subject::Turn)
                        && matches!(obs.capture.source, Source::Host | Source::Verifier)
                        && (obs.phase == Phase::Reconciled
                            || (obs.phase == Phase::Settled
                                && obs.outcome == Some(Outcome::Succeeded)))
                }),
            )
        },
    )?;
    db.create_scalar_function(
        "sei_verified_pause",
        6,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            let stored = super::settlement::StoredTerminal::decode(
                &ctx.get::<String>(0)?,
                &ctx.get::<String>(1)?,
                &ctx.get::<String>(2)?,
            );
            let (cause, binding, turn): (String, String, String) =
                (ctx.get(3)?, ctx.get(4)?, ctx.get(5)?);
            Ok(stored.is_ok_and(|s| {
                s.dispatch_id.to_string() == cause
                    && s.target.physical_session_id.to_string() == binding
                    && s.target.turn_id == turn
            }))
        },
    )?;
    Ok(())
}

// The host saw the turn succeed, or someone checked what became of it.
const RESOLVED: &str = concat!(
    "EXISTS (SELECT 1 FROM timeline_events s WHERE s.segment_id=e.segment_id
    AND s.stream_seq>e.batch_end_stream_seq AND s.causation_event_id=(",
    latest_attempt!(),
    ")
    AND s.kind='execution.observed' AND s.schema_version=1 AND s.codec=0 AND s.actor_kind='system'
    AND s.subagent_key IS NULL AND sei_resolved_turn(s.payload_json,s.content_sha256))"
);

/// Nothing is archived while an input is open, so one that went into an archive is settled.
fn unconfirmed_queue(scope: &str) -> String {
    format!("EXISTS(SELECT 1 FROM agent_queue_items q LEFT JOIN timeline_events e ON e.id=q.input_event_id
        WHERE {scope} AND q.status='dispatched' AND q.urgency='queued' AND q.input_event_id IS NOT NULL
          AND NOT (e.id IS NULL AND EXISTS(SELECT 1 FROM session_seals l WHERE l.agent_id=q.agent_id AND l.sealed_at>=q.updated_at))
          AND (e.id IS NULL OR NOT EXISTS (SELECT 1 FROM timeline_events intent WHERE intent.segment_id=e.segment_id
              AND intent.stream_seq=e.batch_end_stream_seq AND intent.causation_event_id=e.id
              AND intent.kind='execution.observed' AND intent.schema_version=3) OR (({UNCONFIRMED_INPUT}) AND NOT {RESOLVED})))")
}

pub(super) fn has_unconfirmed(db: &rusqlite::Connection, agent: &str) -> Result<bool> {
    let mut query = db.prepare_cached(&format!(
        "{} SELECT {}",
        retry_positions(QUEUE_SEGMENTS),
        unconfirmed_queue("q.agent_id=?1")
    ))?;
    Ok(query.query_row([agent], |r| r.get(0))?)
}

// A native confirmation can precede settlement. It releases the input for context reads only.
fn has_unsettled(db: &rusqlite::Connection, agent: &str) -> Result<bool> {
    let sql=concat!("SELECT EXISTS(SELECT 1 FROM agent_queue_items q
        JOIN timeline_events e ON e.id=q.input_event_id
        JOIN timeline_events i ON i.id=(",latest_attempt!(),")
        WHERE q.agent_id=?1 AND q.status='dispatched' AND i.kind='execution.observed'
          AND i.causation_event_id=e.id
          AND NOT EXISTS (SELECT 1 FROM timeline_events s
              WHERE s.segment_id=i.segment_id AND s.stream_seq>i.stream_seq AND s.kind='execution.observed'
                AND s.schema_version IN (1,4) AND s.codec=0 AND s.actor_kind='system' AND s.subagent_key IS NULL
                AND s.agent_id=i.agent_id AND s.physical_session_id=i.physical_session_id
                AND s.causation_event_id=i.id AND s.turn_id=i.turn_id AND ((s.schema_version=1 AND (sei_settled_turn(s.payload_json,s.content_sha256) OR sei_resolved_turn(s.payload_json,s.content_sha256))) OR (s.schema_version=4 AND sei_verified_pause(s.payload_json,s.content_sha256,s.id,i.id,i.physical_session_id,i.turn_id)))))");
    let mut query = db.prepare_cached(&format!("{} {sql}", retry_positions(QUEUE_SEGMENTS)))?;
    Ok(query.query_row([agent], |r| r.get(0))?)
}

/// Whether an input that was dispatched may still be running or may have been lost.
pub(super) fn unresolved(db: &rusqlite::Connection, agent: &str) -> Result<bool> {
    Ok(has_unconfirmed(db, agent)? || has_unsettled(db, agent)?)
}

/// The latest dispatch intent of an input, its vendor session, and whether that acknowledged it.
pub(super) fn attempt(
    db: &rusqlite::Connection,
    input: &str,
) -> Result<Option<(String, String, bool)>> {
    let sql = concat!(
        " SELECT i.id,i.physical_session_id,NOT (",
        unconfirmed!(),
        ")
          FROM timeline_events e JOIN timeline_events i ON i.id=(",
        latest_attempt!(),
        ") WHERE e.id=?1"
    );
    let positions = retry_positions("SELECT segment_id FROM timeline_events WHERE id=?1");
    Ok(db
        .prepare_cached(&format!("{positions}{sql}"))?
        .query_row([input], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?)
}

pub(super) fn pause_unconfirmed(pool: &super::StorePool) -> Result<()> {
    let mut after = String::new();
    loop {
        let next = pool.read(|db| {
            Ok(db.query_row(
                "SELECT q.agent_id FROM agent_queue_items q WHERE q.agent_id>? AND q.status='pending'
                 AND EXISTS (SELECT 1 FROM agent_queue_items d WHERE d.agent_id=q.agent_id
                             AND d.status='dispatched' AND d.input_event_id IS NOT NULL)
                 -- The next daemon may join this turn. If it does not, settling it pauses the rest.
                 AND NOT EXISTS (SELECT 1 FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
                                 WHERE a.id=q.agent_id AND a.status='running'
                                   AND p.status='delivering' AND a.deleted_at IS NULL)
                 ORDER BY q.agent_id LIMIT 1", [&after], |r| r.get::<_,String>(0),
            ).optional()?)
        })?;
        let Some(agent) = next else { return Ok(()) };
        after = agent.clone();
        loop {
            let agent = agent.clone();
            let changed = pool.writer.transaction(None, move |tx| {
                let positions=retry_positions(QUEUE_SEGMENTS);
                let unresolved=unconfirmed_queue("q.agent_id=pending.agent_id AND q.target_task_id IS pending.target_task_id");
                Ok(tx.execute(
                    &format!("{positions} UPDATE agent_queue_items SET status='paused',updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                     WHERE id IN (SELECT id FROM agent_queue_items pending WHERE agent_id=?1 AND status='pending'
                         AND {unresolved} ORDER BY position LIMIT 256)"),
                    [agent],
                )?)
            })?;
            if changed < 256 {
                break;
            }
        }
    }
}

pub(super) fn review_paused(
    tx: &Transaction<'_>,
    agent: sei_types::id::AgentId,
    item: sei_types::id::QueueItemId,
    task: Option<sei_types::id::WorkItemId>,
    action: sei_types::store::PausedQueueAction,
) -> Result<()> {
    use sei_types::store::PausedQueueAction;
    let agent = agent.to_string();
    let status = match action {
        PausedQueueAction::Resume if has_unconfirmed(tx, &agent)? => {
            return Err(StoreError::Reconcile);
        }
        PausedQueueAction::Resume => "pending",
        PausedQueueAction::Discard => "cancelled",
    };
    let changed=tx.execute("UPDATE agent_queue_items SET status=?1,content=CASE WHEN ?1='cancelled' THEN NULL ELSE content END,attachments_json=CASE WHEN ?1='cancelled' THEN NULL ELSE attachments_json END,
        updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
        WHERE id=?2 AND agent_id=?3 AND target_task_id IS ?4 AND status='paused' AND (?1='cancelled' OR urgency='queued') AND input_event_id IS NULL",
        (status,item.to_string(),agent,task.map(|t|t.to_string())))?;
    if changed != 1 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}
