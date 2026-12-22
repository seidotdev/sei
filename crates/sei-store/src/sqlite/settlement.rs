use super::{Result, StoreError, replay, segment, timeline};
use rusqlite::{OptionalExtension, Transaction, params};
use sei_types::{
    event::{EventContent, ExecutionObservation},
    schema::ActorKind,
    store::{CommitReceipt, DispatchTarget, HostOperation, NewEvent, OperationKind, StorageWrite},
};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredTerminal {
    pub observation: ExecutionObservation,
    pub target: DispatchTarget,
    pub dispatch_id: sei_types::id::EventId,
    pub store_operation: replay::StoredProof,
}

impl StoredTerminal {
    pub(super) fn decode(json: &str, hash: &str, id: &str) -> Result<Self> {
        let stored: Self = replay::checked_payload(json, hash)?;
        stored.store_operation.validate(id)?;
        if !stored.observation.pauses_dispatch()
            || stored.store_operation.caller != "host"
            || stored.store_operation.method != "queue.settle"
            || stored.dispatch_id == stored.store_operation.operation_id
            || stored.target.turn_id.trim().is_empty()
            || !stored.store_operation.result.forks.is_empty()
        {
            return Err(StoreError::Reconcile);
        }
        Ok(stored)
    }
}

// Select by immutable intent identity so the same request takes the proof path after restart.
pub(super) fn operation(
    tx: &Transaction<'_>,
    batch: &[StorageWrite],
) -> Result<Option<HostOperation>> {
    let mut terminal = None;
    for write in batch {
        let StorageWrite::Append { expected, events } = write else {
            continue;
        };
        for (index, e) in events.iter().enumerate() {
            let (EventContent::ExecutionObserved(obs), Some(cause)) =
                (&e.content, e.causation_event_id)
            else {
                continue;
            };
            if e.actor_kind != ActorKind::System || !obs.pauses_dispatch() {
                continue;
            }
            let dispatch:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM timeline_events WHERE id=? AND schema_version IN (3,5) AND kind='execution.observed')",
                [cause.to_string()],|r|r.get(0))?;
            if !dispatch {
                continue;
            }
            if batch.len() != 1 || index + 1 != events.len() || terminal.is_some() {
                return Err(StoreError::InvalidEvent);
            }
            terminal = Some(HostOperation {
                id: e.id,
                expected: *expected,
                kind: OperationKind::TerminalPause,
                method: "queue.settle".into(),
                channel: e.channel,
                occurred_at: e.occurred_at.clone(),
            });
        }
    }
    Ok(terminal)
}

fn current_target(
    tx: &Transaction<'_>,
    op: &HostOperation,
    event: &NewEvent,
) -> Result<DispatchTarget> {
    let cause = event
        .causation_event_id
        .ok_or(StoreError::InvalidEvent)?
        .to_string();
    let agent = op.expected.agent_id.to_string();
    let (json,hash,input,version):(String,String,String,u32)=tx.query_row("SELECT i.payload_json,i.content_sha256,i.causation_event_id,i.schema_version
        FROM timeline_events i JOIN agents a ON a.id=i.agent_id JOIN physical_sessions p ON p.id=i.physical_session_id
        WHERE i.id=? AND i.agent_id=? AND i.segment_id=? AND i.physical_session_id=? AND i.turn_id=?
          AND i.kind='execution.observed' AND i.schema_version IN (3,5) AND i.codec=0 AND i.actor_kind='system'
          AND NOT EXISTS(SELECT 1 FROM timeline_events n WHERE n.segment_id=i.segment_id AND n.stream_seq>i.stream_seq
              AND n.causation_event_id=i.causation_event_id AND n.schema_version=5 AND n.kind='execution.observed')
          AND i.channel=? AND a.active_physical_session_id=p.id AND p.agent_id=a.id AND p.status IN ('active','delivering')",
        params![cause,agent,op.expected.head_segment_id,event.physical_session_id.map(|p|p.to_string()),event.turn_id,
            serde_json::to_value(event.channel)?.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?.ok_or(StoreError::Conflict)?;
    let (target, input_id) = super::retry::attempt_target(version, &json, &hash, &cause)?;
    if input_id.to_string() != input
        || Some(target.physical_session_id) != event.physical_session_id
        || Some(&target.turn_id) != event.turn_id.as_ref()
        || event.subagent_key.is_some()
        || event.is_state_block
    {
        return Err(StoreError::Conflict);
    }
    let task = target.task.as_ref();
    let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM agent_queue_items q JOIN space_state s ON s.singleton=1
        WHERE q.id=?1 AND q.agent_id=?2 AND q.input_event_id=?3 AND q.status='dispatched' AND q.target_task_id IS ?4
          AND s.space_generation=?5 AND (?4 IS NULL OR EXISTS(
            SELECT 1 FROM work_items w JOIN runs r ON r.task_id=w.id JOIN run_attempts ra ON ra.run_id=r.id AND ra.attempt_no=r.attempt_no
            WHERE w.id=?4 AND w.bound_agent_id=?2 AND w.active_agent_id=?2 AND r.id=?6 AND r.agent_id=?2
              AND r.generation=?7 AND r.attempt_no=?8 AND ra.generation=r.generation AND ra.physical_session_id=?9
              AND ra.ended_at IS NULL AND r.ended_at IS NULL AND r.outcome IS NULL
              AND NOT EXISTS(SELECT 1 FROM work_items other WHERE other.active_agent_id=?2 AND other.id<>w.id))))",
        params![target.queue_item_id.to_string(),agent,input,task.map(|t|t.task_id.to_string()),target.space_generation.get() as i64,
            task.map(|t|&t.run_id),task.map(|t|t.generation.get() as i64),task.map(|t|t.attempt_no.get() as i64),target.physical_session_id.to_string()],
        |r|r.get(0))?;
    let settled:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM timeline_events i JOIN timeline_events s
        ON s.segment_id=i.segment_id AND s.stream_seq>i.stream_seq AND s.causation_event_id=i.id AND s.actor_kind='system'
        AND s.kind='execution.observed' AND s.agent_id=i.agent_id AND s.turn_id=i.turn_id AND s.physical_session_id=i.physical_session_id
        AND s.subagent_key IS NULL WHERE i.id=? AND (s.schema_version=4 OR (s.schema_version=1 AND s.codec=0
        AND sei_settled_turn(s.payload_json,s.content_sha256))))",[cause],|r|r.get(0))?;
    if !valid || settled {
        return Err(StoreError::Conflict);
    }
    Ok(target)
}

pub(super) fn record(
    tx: &Transaction<'_>,
    proof: &replay::OperationProof<'_>,
    events: &[NewEvent],
) -> Result<CommitReceipt> {
    let (terminal, prefix) = events.split_last().ok_or(StoreError::InvalidEvent)?;
    let EventContent::ExecutionObserved(observation) = &terminal.content else {
        return Err(StoreError::InvalidEvent);
    };
    let head = &proof.op.expected;
    segment::check_head(tx, head)?;
    let receipt = CommitReceipt {
        appended: events.iter().map(|e| e.id).collect(),
        ..Default::default()
    };
    let end = head
        .stream_seq
        .checked_add(events.len() as i64)
        .ok_or(StoreError::Conflict)?;
    for (index, e) in prefix.iter().enumerate() {
        if replay::reserved_fact(e, true) {
            return Err(StoreError::InvalidEvent);
        }
        timeline::insert(
            tx,
            head,
            head.stream_seq + index as i64 + 1,
            end,
            e,
            timeline::Evidence::Append(None),
        )?;
    }
    let target = current_target(tx, proof.op, terminal)?;
    tx.execute("UPDATE agent_queue_items SET status='paused',updated_at=? WHERE agent_id=? AND target_task_id IS ? AND status='pending'",
        (&terminal.occurred_at,head.agent_id.to_string(),target.task.as_ref().map(|t|t.task_id.to_string())))?;
    let stored = StoredTerminal {
        observation: observation.clone(),
        dispatch_id: terminal
            .causation_event_id
            .ok_or(StoreError::InvalidEvent)?,
        target,
        store_operation: proof.stored(&receipt),
    };
    timeline::insert(
        tx,
        head,
        end,
        end,
        terminal,
        timeline::Evidence::Terminal(&stored),
    )?;
    Ok(receipt)
}

pub(super) fn matches_result(batch: &[StorageWrite], receipt: &CommitReceipt) -> bool {
    matches!(batch,[StorageWrite::Append{events,..}] if receipt.forks.is_empty() && events.iter().map(|e|e.id).eq(receipt.appended.iter().copied()))
}
