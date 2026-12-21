use super::{Result, StoreError, StorePool, segment, timeline, upcast};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::AgentId,
    sanitize::canonical_content_sha256,
    store::{CommitReceipt, ControlStore, StorageWrite, StoreResult},
};
use std::collections::{HashMap, HashSet};

fn streams(batch: &[StorageWrite]) -> HashSet<AgentId> {
    batch
        .iter()
        .flat_map(|op| match op {
            StorageWrite::Append { expected, .. } => [Some(expected.agent_id), None],
            StorageWrite::Fork {
                expected, child_id, ..
            } => [Some(expected.agent_id), Some(*child_id)],
            _ => [None, None],
        })
        .flatten()
        .collect()
}

fn identity(batch: &[StorageWrite]) -> Result<Option<(String, String)>> {
    let mut requests = batch.iter().filter_map(|op| match op {
        StorageWrite::Request {
            caller_key,
            idempotency_key,
        } => Some((caller_key, idempotency_key)),
        _ => None,
    });
    if let Some((caller, key)) = requests.next() {
        if caller.trim().is_empty() || key.trim().is_empty() || requests.next().is_some() {
            return Err(StoreError::InvalidEvent);
        }
        return Ok(Some((format!("request/{caller}"), key.clone())));
    }
    Ok(batch.iter().find_map(|op| match op {
        StorageWrite::Append { expected, events } => events
            .first()
            .map(|e| (expected.agent_id.to_string(), e.id.to_string())),
        _ => None,
    }))
}

fn apply(tx: &Transaction<'_>, batch: Vec<StorageWrite>) -> Result<CommitReceipt> {
    let key = identity(&batch)?;
    let digest = if key.is_some() {
        Some(canonical_content_sha256(&serde_json::to_value(&batch)?)?)
    } else {
        None
    };
    for stream in streams(&batch) {
        upcast::require_writable(tx, stream)?;
    }
    if let (Some((caller, id)), Some(hash)) = (&key, &digest) {
        let prior: Option<(String, String)> = tx
            .query_row(
                "SELECT payload_sha256,response_json FROM rpc_idempotency_receipts
            WHERE kind='rpc' AND caller_key=? AND idempotency_key=? AND method='store.commit'",
                (caller, id),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((previous, receipt)) = prior {
            if previous != *hash {
                return Err(StoreError::KeyConflict);
            }
            return Ok(serde_json::from_str(&receipt)?);
        }
    }

    let mut totals = HashMap::new();
    for op in &batch {
        if let StorageWrite::Append { expected, events } = op {
            if events.is_empty() {
                return Err(StoreError::InvalidEvent);
            }
            *totals.entry(expected.head_segment_id).or_insert(0i64) +=
                i64::try_from(events.len()).map_err(|_| StoreError::InvalidEvent)?;
        }
    }
    let mut end_by_segment = HashMap::new();
    let mut receipt = CommitReceipt {
        appended: Vec::new(),
    };
    for op in batch {
        match op {
            StorageWrite::Append { expected, events } => {
                segment::check_head(tx, &expected)?;
                let end = *end_by_segment.entry(expected.head_segment_id).or_insert(
                    expected
                        .stream_seq
                        .checked_add(totals[&expected.head_segment_id])
                        .ok_or(StoreError::InvalidEvent)?,
                );
                for (i, event) in events.into_iter().enumerate() {
                    let seq = expected
                        .stream_seq
                        .checked_add(i as i64 + 1)
                        .ok_or(StoreError::InvalidEvent)?;
                    timeline::insert(tx, &expected, seq, end, &event)?;
                    receipt.appended.push(event.id);
                }
            }
            StorageWrite::Fork {
                expected,
                child_id,
                through_stream_seq,
            } => segment::fork(tx, &expected, child_id, through_stream_seq)?,
            StorageWrite::ArchiveWorkspace { workspace_id } => {
                super::repos::workspace::archive(tx, workspace_id)?
            }
            StorageWrite::PairDevice(device) => super::repos::topology::pair(tx, device)?,
            StorageWrite::RevokeDevice { device_id, reason } => {
                super::repos::topology::revoke(tx, device_id, reason)?
            }
            StorageWrite::ResolveGate {
                gate_id,
                expected,
                status,
                resolution,
            } => {
                super::repos::governance::resolve(tx, gate_id, expected, status, resolution)?;
            }
            StorageWrite::RenewLease {
                run_id,
                step_name,
                expected_fencing_token,
                lease_owner,
                expires_at,
            } => super::repos::runtime::renew(
                tx,
                &run_id,
                &step_name,
                expected_fencing_token,
                &lease_owner,
                &expires_at,
            )?,
            StorageWrite::Request { .. } => {}
        }
    }
    if let (Some((caller, id)), Some(hash)) = (key, digest) {
        tx.execute("INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
            VALUES('rpc',?,?,'store.commit',?,'completed',?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'))",
            (caller,id,hash,serde_json::to_string(&receipt)?))?;
    }
    Ok(receipt)
}

fn write_error(error: StoreError) -> sei_types::error::SeiError {
    use rusqlite::ffi;
    use sei_types::error::ErrorCode;
    match &error {
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(code, _)) => match code.extended_code {
            ffi::SQLITE_CONSTRAINT_UNIQUE
            | ffi::SQLITE_CONSTRAINT_PRIMARYKEY
            | ffi::SQLITE_CONSTRAINT_FOREIGNKEY
            | ffi::SQLITE_CONSTRAINT_TRIGGER => StoreError::Conflict.into(),
            ffi::SQLITE_CONSTRAINT_CHECK | ffi::SQLITE_CONSTRAINT_NOTNULL => {
                StoreError::InvalidEvent.into()
            }
            _ => sei_types::error::SeiError {
                code: ErrorCode::Internal,
                ..error.into()
            },
        },
        _ => error.into(),
    }
}

impl ControlStore for StorePool {
    async fn checkout_active_refs(&self, id: sei_types::id::CheckoutId) -> StoreResult<u64> {
        let pool = self.clone();
        blocking::unblock(move || super::repos::workspace::active_refs(&pool, id))
            .await
            .map_err(Into::into)
    }

    async fn commit(
        &self,
        batches: Vec<Vec<StorageWrite>>,
        mut receive: impl FnMut(usize, StoreResult<CommitReceipt>) + Send,
    ) -> StoreResult<()> {
        let mut rejected = HashSet::new();
        for (index, batch) in batches.into_iter().enumerate() {
            let touched = streams(&batch);
            let result = if touched.is_disjoint(&rejected) {
                let writer = self.writer.clone();
                blocking::unblock(move || writer.transaction(None, move |tx| apply(tx, batch)))
                    .await
            } else {
                Err(StoreError::Conflict)
            };
            if matches!(result, Err(StoreError::Unknown)) {
                // A stalled writer may still own the lock. Only confirmed outcomes reach receive.
                let mut error = sei_types::error::SeiError::from(StoreError::Unknown);
                error.details = Some(serde_json::json!({"uncertain_batch": index}));
                return Err(error);
            }
            if result.is_err() {
                rejected.extend(touched);
            }
            receive(index, result.map_err(write_error));
        }
        Ok(())
    }
}
