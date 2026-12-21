use super::{Result, StoreError, upcast};
use rusqlite::Transaction;
use sei_types::{
    sanitize::canonical_content_sha256,
    schema::ReadEvent,
    store::{CommitReceipt, NewEvent, StorageWrite},
};

/// Verify the original writer and positions, even if its active head has moved.
pub(super) fn pure_append(
    tx: &Transaction<'_>,
    batch: &[StorageWrite],
    digest: &str,
) -> Result<Option<CommitReceipt>> {
    let Some(StorageWrite::Append {
        expected: head,
        events: first,
    }) = batch.first()
    else {
        return Ok(None);
    };
    let first_id = first.first().ok_or(StoreError::InvalidEvent)?.id;
    let saved: Option<Option<String>> = tx.query_row("SELECT CASE WHEN batch_request_sha256 IS NOT NULL THEN lower(hex(batch_request_sha256)) END FROM timeline_events WHERE id=?",
        [first_id.to_string()], |row|row.get(0)).optional()?;
    match saved {
        None => return Ok(None),
        Some(None) => return Err(StoreError::Reconcile),
        Some(Some(hash)) if hash != digest => return Err(StoreError::KeyConflict),
        Some(Some(_)) => {}
    }
    let agent = head.agent_id.to_string();
    let segment = head.head_segment_id;
    let before = head.stream_seq;
    let mut cursor = before;
    for write in batch {
        let StorageWrite::Append { expected, events } = write else {
            return Err(StoreError::Reconcile);
        };
        if expected.agent_id != head.agent_id
            || expected.head_segment_id != segment
            || expected.path_version != head.path_version
            || expected.stream_seq != cursor
            || events.is_empty()
        {
            return Err(StoreError::KeyConflict);
        }
        cursor = cursor
            .checked_add(i64::try_from(events.len()).map_err(|_| StoreError::InvalidEvent)?)
            .ok_or(StoreError::InvalidEvent)?;
    }
    let end = cursor;
    if before != 0
        && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM timeline_events WHERE agent_id=?
        AND segment_id=? AND stream_seq=? AND batch_end_stream_seq=stream_seq)",
            (&agent, segment, before),
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(StoreError::Reconcile);
    }
    let mut query = tx.prepare_cached(
        "SELECT e.*, e.agent_id AS writer_agent_id FROM timeline_events e WHERE agent_id=? AND segment_id=?
        AND stream_seq>? AND stream_seq<=? ORDER BY stream_seq",
    )?;
    let mut rows = query.query((&agent, segment, before, end))?;
    let mut appended = Vec::new();
    cursor = before;
    for write in batch {
        let StorageWrite::Append { events, .. } = write else {
            unreachable!()
        };
        for event in events {
            let row = rows.next()?.ok_or(StoreError::Reconcile)?;
            let ReadEvent::Current(stored) = upcast::decode(row)? else {
                return Err(StoreError::Reconcile);
            };
            cursor += 1;
            if stored.agent_id != head.agent_id
                || stored.stream_seq != cursor
                || stored.batch_end_stream_seq != end
                || stored.schema_version != 1
                || !same_event(event, &stored)?
            {
                return Err(StoreError::KeyConflict);
            }
            appended.push(event.id);
        }
    }
    Ok(Some(CommitReceipt {
        appended,
        ..Default::default()
    }))
}

pub(super) fn reserved_fact(e: &NewEvent, mixed: bool) -> bool {
    let fields = match &e.content {
        EventContent::BranchCreated(f)
        | EventContent::BranchEnded(f)
        | EventContent::GateResolved(f)
        | EventContent::ContextReset(f)
        | EventContent::Checkpoint(f) => f,
        _ => return false,
    };
    // Only the transaction writer emits the terminal host fact in a mixed batch.
    (mixed && e.actor_kind == ActorKind::System) || fields.contains_key("store_operation")
}

fn same_event(expected: &NewEvent, stored: &sei_types::schema::TimelineEvent) -> Result<bool> {
    let mut fields = serde_json::to_value(expected)?;
    let fields = fields.as_object_mut().ok_or(StoreError::InvalidEvent)?;
    let content = fields.remove("content").ok_or(StoreError::InvalidEvent)?;
    let envelope = serde_json::to_value(stored)?;
    let payload = &content["payload_json"];
    Ok(fields
        .iter()
        .all(|(key, value)| envelope.get(key) == Some(value))
        && content["kind"] == envelope["kind"]
        && stored.content_sha256 == canonical_content_sha256(payload)?
        && match stored.codec {
            0 => stored.payload_json == *payload,
            254 => stored.payload_json == serde_json::json!({}),
            _ => false,
        })
}

use rusqlite::OptionalExtension;
use sei_types::{
    event::EventContent,
    schema::{ActorKind, TrustRole},
    store::{HostOperation, OperationKind},
};

impl OperationProof<'_> {
    pub(super) fn lookup(&self, tx: &Transaction<'_>) -> Result<Option<CommitReceipt>> {
        // The operation ID is the unique immutable event ID, also after erasure.
        let row: Option<(String, String, String, u32, String, String)> = tx.query_row(
            "SELECT agent_id,kind,actor_kind,codec,payload_json,content_sha256 FROM timeline_events WHERE id=?",
            [self.op.id.to_string()], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))
        ).optional()?;
        let Some((agent, kind, actor, codec, json, hash)) = row else {
            return Ok(None);
        };
        if codec != 0 {
            return Err(StoreError::Reconcile);
        }
        let payload: serde_json::Value =
            serde_json::from_str(&json).map_err(|_| StoreError::Reconcile)?;
        if canonical_content_sha256(&payload)? != hash || actor != "system" {
            return Err(StoreError::Reconcile);
        }
        let proof = payload
            .get("store_operation")
            .ok_or(StoreError::KeyConflict)?;
        if proof["caller"] != self.caller {
            return Err(StoreError::Forbidden);
        }
        if agent != self.op.expected.agent_id.to_string()
            || kind != fact_kind(self.op.kind)
            || proof["method"] != self.op.method
            || proof["operation_id"] != self.op.id.to_string()
            || proof["request_sha256"] != self.digest
        {
            return Err(StoreError::KeyConflict);
        }
        let receipt =
            serde_json::from_value(proof["result"].clone()).map_err(|_| StoreError::Reconcile)?;
        Ok(Some(receipt))
    }

    pub(super) fn record(
        &self,
        tx: &Transaction<'_>,
        end: i64,
        receipt: &CommitReceipt,
    ) -> Result<()> {
        let op = self.op;
        let proof = serde_json::json!({"caller":self.caller, "method":op.method, "operation_id":op.id,
            "request_sha256":self.digest, "result":receipt});
        let fields = serde_json::Map::from_iter([("store_operation".into(), proof)]);
        let content = match op.kind {
            OperationKind::BranchCreated => EventContent::BranchCreated(fields),
            OperationKind::GateResolved => EventContent::GateResolved(fields),
        };
        let event = NewEvent {
            id: op.id,
            channel: op.channel,
            subagent_key: None,
            acts_for_role: TrustRole::Owner,
            turn_id: None,
            causation_event_id: None,
            trace_id: None,
            physical_session_id: None,
            raw_event_id: None,
            actor_kind: ActorKind::System,
            is_state_block: false,
            content,
            occurred_at: op.occurred_at.clone(),
        };
        super::timeline::insert(tx, &op.expected, end, end, &event, None)
    }
}

pub(super) struct OperationProof<'a> {
    pub op: &'a HostOperation,
    pub caller: &'a str,
    pub digest: &'a str,
}

fn fact_kind(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::BranchCreated => "branch.created",
        OperationKind::GateResolved => "gate.resolved",
    }
}
