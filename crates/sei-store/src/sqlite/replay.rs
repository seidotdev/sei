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
        EventContent::ExecutionObserved(o) => {
            return o.observation().phase == sei_types::event::Phase::DispatchIntent;
        }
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

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredHandoff {
    pub handoff: sei_types::event::Handoff,
    pub store_operation: StoredProof,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredProof {
    pub caller: String,
    pub method: String,
    pub operation_id: sei_types::id::EventId,
    pub request_sha256: String,
    pub result: CommitReceipt,
}

impl StoredHandoff {
    pub(super) fn decode(json: &str, hash: &str, id: &str) -> Result<Self> {
        let stored: Self = checked_payload(json, hash)?;
        stored.store_operation.validate(id)?;
        Ok(stored)
    }
}

pub(super) fn checked_payload<T: serde::de::DeserializeOwned + serde::Serialize>(
    json: &str,
    hash: &str,
) -> Result<T> {
    let payload: serde_json::Value =
        serde_json::from_str(json).map_err(|_| StoreError::Reconcile)?;
    if canonical_content_sha256(&payload)? != hash {
        return Err(StoreError::Reconcile);
    }
    let stored: T = serde_json::from_str(json).map_err(|_| StoreError::Reconcile)?;
    // Only the writer creates this format. A nested decoder must not discard extra fields.
    if serde_json::to_value(&stored)? != payload {
        return Err(StoreError::Reconcile);
    }
    Ok(stored)
}

impl StoredProof {
    pub(super) fn validate(&self, id: &str) -> Result<()> {
        let proof = self;
        if proof.operation_id.to_string() != id
            || proof.result.appended.last() != Some(&proof.operation_id)
            || proof.caller.trim().is_empty()
            || proof.method.trim().is_empty()
            || proof.request_sha256.len() != 64
            || !proof
                .request_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(StoreError::Reconcile);
        }
        Ok(())
    }
}

impl OperationProof<'_> {
    pub(super) fn lookup(
        &self,
        tx: &Transaction<'_>,
        batch: &[StorageWrite],
    ) -> Result<Option<CommitReceipt>> {
        // The operation ID is the unique immutable event ID, also after erasure.
        let row: Option<(String, String, String, u32, String, String, u32)> = tx.query_row(
            "SELECT agent_id,kind,actor_kind,codec,payload_json,content_sha256,schema_version FROM timeline_events WHERE id=?",
            [self.op.id.to_string()], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))
        ).optional()?;
        let Some((agent, kind, actor, codec, json, hash, version)) = row else {
            return Ok(None);
        };
        if codec != 0 {
            return Err(StoreError::Reconcile);
        }
        if actor != "system" {
            return Err(StoreError::Reconcile);
        }
        if !sei_types::schema::supports_event_version(&kind, version.into()) {
            return Err(StoreError::Reconcile);
        }
        if agent != self.op.expected.agent_id.to_string() || kind != fact_kind(self.op.kind) {
            return Err(StoreError::KeyConflict);
        }
        let proof: StoredProof = if self.op.kind == OperationKind::RetryDispatch {
            if version != sei_types::schema::RETRY_INTENT_VERSION {
                return Err(StoreError::Reconcile);
            }
            let stored = super::retry::StoredRetry::decode(&json, &hash, &self.op.id.to_string())?;
            if stored.store_operation.request_sha256 == self.digest {
                let [StorageWrite::Request(_), StorageWrite::RetryDispatch(req)] = batch else {
                    return Err(StoreError::Reconcile);
                };
                if stored.intent.target!=req.dispatch.target || stored.intent.input_id!=req.dispatch.input_id
                    || stored.intent.previous_attempt!=req.previous_attempt || stored.evidence!=req.evidence
                    || !tx.query_row("SELECT EXISTS(SELECT 1 FROM timeline_events WHERE id=? AND causation_event_id=?
                         AND physical_session_id=? AND turn_id=? AND subagent_key IS NULL AND is_state_block=0)",
                        (self.op.id.to_string(),req.dispatch.input_id.to_string(),req.dispatch.target.physical_session_id.to_string(),&req.dispatch.target.turn_id),
                        |r| r.get::<_,bool>(0))? {
                    return Err(StoreError::Reconcile);
                }
            }
            stored.store_operation
        } else if self.op.kind == OperationKind::Dispatch {
            if version != sei_types::schema::DISPATCH_INTENT_VERSION {
                return Err(StoreError::Reconcile);
            }
            let stored =
                super::dispatch::StoredDispatch::decode(&json, &hash, &self.op.id.to_string())?;
            if stored.store_operation.request_sha256 == self.digest {
                let [StorageWrite::Request(_), StorageWrite::Dispatch(request)] = batch else {
                    return Err(StoreError::Reconcile);
                };
                if stored.dispatch.target != request.target
                    || stored.store_operation.result.appended != [request.input_id, self.op.id]
                    || !tx.query_row("SELECT EXISTS(SELECT 1 FROM timeline_events i JOIN timeline_events e ON e.id=i.causation_event_id
                        WHERE i.id=?1 AND e.id=?2 AND i.agent_id=e.agent_id AND i.physical_session_id=?3
                          AND e.physical_session_id=i.physical_session_id AND i.turn_id=?4 AND e.turn_id=i.turn_id
                          AND e.kind='message.user' AND e.actor_kind IN ('user','system') AND e.segment_id=i.segment_id
                          AND e.stream_seq+1=i.stream_seq AND e.batch_end_stream_seq=i.stream_seq AND i.batch_end_stream_seq=i.stream_seq)",
                        (self.op.id.to_string(),request.input_id.to_string(),request.target.physical_session_id.to_string(),&request.target.turn_id),
                        |r|r.get::<_,bool>(0))? {
                    return Err(StoreError::Reconcile);
                }
            }
            stored.store_operation
        } else if self.op.kind == OperationKind::TerminalPause {
            if version != sei_types::schema::TERMINAL_PAUSE_VERSION {
                return Err(StoreError::Reconcile);
            }
            let stored =
                super::settlement::StoredTerminal::decode(&json, &hash, &self.op.id.to_string())?;
            if stored.store_operation.request_sha256 == self.digest {
                let [StorageWrite::Append { events, .. }] = batch else {
                    return Err(StoreError::Reconcile);
                };
                let terminal = events.last().ok_or(StoreError::Reconcile)?;
                if terminal.causation_event_id != Some(stored.dispatch_id)
                    || terminal.physical_session_id != Some(stored.target.physical_session_id)
                    || terminal.turn_id.as_ref() != Some(&stored.target.turn_id)
                {
                    return Err(StoreError::Reconcile);
                }
            }
            stored.store_operation
        } else if self.op.kind == OperationKind::Handoff {
            if version != sei_types::schema::HANDOFF_PROOF_VERSION {
                return Err(StoreError::Reconcile);
            }
            StoredHandoff::decode(&json, &hash, &self.op.id.to_string())?.store_operation
        } else {
            let payload: serde_json::Value =
                serde_json::from_str(&json).map_err(|_| StoreError::Reconcile)?;
            if canonical_content_sha256(&payload)? != hash {
                return Err(StoreError::Reconcile);
            }
            serde_json::from_value(
                payload
                    .get("store_operation")
                    .ok_or(StoreError::KeyConflict)?
                    .clone(),
            )
            .map_err(|_| StoreError::Reconcile)?
        };
        if proof.caller != self.caller {
            return Err(StoreError::Forbidden);
        }
        if proof.method != self.op.method
            || proof.operation_id != self.op.id
            || proof.request_sha256 != self.digest
        {
            return Err(StoreError::KeyConflict);
        }
        if self.op.kind == OperationKind::TerminalPause
            && !super::settlement::matches_result(batch, &proof.result)
        {
            return Err(StoreError::Reconcile);
        }
        let receipt = proof.result;
        Ok(Some(receipt))
    }

    pub(super) fn stored(&self, receipt: &CommitReceipt) -> StoredProof {
        StoredProof {
            caller: self.caller.into(),
            method: self.op.method.clone(),
            operation_id: self.op.id,
            request_sha256: self.digest.into(),
            result: receipt.clone(),
        }
    }

    pub(super) fn record(
        &self,
        tx: &Transaction<'_>,
        end: i64,
        receipt: &CommitReceipt,
        transition: Option<super::repos::agent::HandoffFact>,
    ) -> Result<()> {
        let op = self.op;
        let proof = self.stored(receipt);
        let legacy_fields = || -> Result<_> {
            Ok(serde_json::Map::from_iter([(
                "store_operation".into(),
                serde_json::to_value(&proof)?,
            )]))
        };
        let mut binding = None;
        let mut cause = None;
        let mut evidence = super::timeline::Evidence::Append(None);
        let content = match op.kind {
            OperationKind::RetryDispatch
            | OperationKind::TerminalPause
            | OperationKind::Dispatch => {
                return Err(StoreError::InvalidEvent);
            }
            OperationKind::BranchCreated => EventContent::BranchCreated(legacy_fields()?),
            OperationKind::GateResolved => EventContent::GateResolved(legacy_fields()?),
            OperationKind::Handoff => {
                let fact = transition.ok_or(StoreError::InvalidEvent)?;
                binding = Some(fact.target);
                cause = fact.intent;
                evidence = super::timeline::Evidence::Handoff(&proof);
                EventContent::Handoff(fact.handoff)
            }
        };
        let event = NewEvent {
            id: op.id,
            channel: op.channel,
            subagent_key: None,
            acts_for_role: TrustRole::Owner,
            turn_id: None,
            causation_event_id: cause,
            trace_id: None,
            physical_session_id: binding,
            raw_event_id: None,
            actor_kind: ActorKind::System,
            is_state_block: false,
            content,
            occurred_at: op.occurred_at.clone(),
        };
        super::timeline::insert(tx, &op.expected, end, end, &event, evidence)
    }
}

pub(super) struct OperationProof<'a> {
    pub op: &'a HostOperation,
    pub caller: &'a str,
    pub digest: &'a str,
}

fn fact_kind(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::RetryDispatch | OperationKind::TerminalPause | OperationKind::Dispatch => {
            "execution.observed"
        }
        OperationKind::BranchCreated => "branch.created",
        OperationKind::GateResolved => "gate.resolved",
        OperationKind::Handoff => "handoff",
    }
}
