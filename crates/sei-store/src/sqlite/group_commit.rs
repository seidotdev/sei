use super::{Result, StoreError, StorePool, segment, timeline, upcast};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::AgentId,
    sanitize::canonical_content_sha256,
    store::{
        CommitReceipt, ControlStore, HostOperation, OperationKind, StorageWrite, StoreCaller,
        StoreResult,
    },
};
use std::collections::{HashMap, HashSet};

// Bound a single lock hold and the largest batch that a page must finish.
pub(super) const MAX_BATCH_EVENTS: usize = 256;
pub(super) const MAX_BATCH_BYTES: usize = 2 * 1024 * 1024;

pub(super) fn batch_digest(caller: &StoreCaller, batch: &[StorageWrite]) -> Result<String> {
    let count: usize = batch
        .iter()
        .map(|op| match op {
            StorageWrite::Append { events, .. } => events.len(),
            _ => 1,
        })
        .sum();
    if count > MAX_BATCH_EVENTS {
        return Err(StoreError::InvalidEvent);
    }
    struct Remaining(usize);
    impl std::io::Write for Remaining {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("batch exceeds storage limit"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Remaining(MAX_BATCH_BYTES), batch)
        .map_err(|_| StoreError::InvalidEvent)?;
    Ok(canonical_content_sha256(&serde_json::to_value((
        caller, batch,
    ))?)?)
}

fn streams(batch: &[StorageWrite]) -> HashSet<AgentId> {
    batch
        .iter()
        .flat_map(|op| match op {
            StorageWrite::Request(op) => [Some(op.expected.agent_id), None],
            StorageWrite::Append { expected, .. } | StorageWrite::ReviewPaused { expected, .. } => {
                [Some(expected.agent_id), None]
            }
            StorageWrite::Fork {
                expected, child_id, ..
            } => [Some(expected.agent_id), Some(*child_id)],
            StorageWrite::SetDiaryReadGrants { reader, .. } => [Some(*reader), None],
            _ => [None, None],
        })
        .flatten()
        .collect()
}

fn operation(batch: &[StorageWrite]) -> Result<Option<HostOperation>> {
    if batch.iter().any(|w| {
        matches!(
            w,
            StorageWrite::Dispatch(_) | StorageWrite::RetryDispatch(_)
        )
    }) {
        return match batch {
            [StorageWrite::Request(op), StorageWrite::Dispatch(_)]
                if op.kind == OperationKind::Dispatch && op.method == "queue.dispatch" =>
            {
                Ok(Some(op.clone()))
            }
            [StorageWrite::Request(op), StorageWrite::RetryDispatch(_)]
                if op.kind == OperationKind::RetryDispatch && op.method == "queue.retry" =>
            {
                Ok(Some(op.clone()))
            }
            _ => Err(StoreError::InvalidEvent),
        };
    }
    let mut facts = batch.iter().filter_map(|w| match w {
        StorageWrite::Request(fact) => Some(fact),
        _ => None,
    });
    let fact = facts.next().cloned();
    if facts.next().is_some() || batch.is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let has_fork = batch.iter().any(|w| matches!(w, StorageWrite::Fork { .. }));
    let switches = batch
        .iter()
        .filter(|w| matches!(w, StorageWrite::SwitchSession(_)))
        .count();
    if switches > 1 || (switches == 1 && has_fork) {
        return Err(StoreError::InvalidEvent);
    }
    let expected_kind = if switches == 1 {
        Some(OperationKind::Handoff)
    } else if has_fork {
        Some(OperationKind::BranchCreated)
    } else if batch
        .iter()
        .any(|w| matches!(w, StorageWrite::ResolveGate { .. }))
    {
        Some(OperationKind::GateResolved)
    } else {
        None
    };
    if fact
        .as_ref()
        .is_some_and(|op| Some(op.kind) != expected_kind)
        || ((has_fork || switches != 0) && fact.is_none())
    {
        return Err(StoreError::InvalidEvent);
    }
    if let Some(op) = &fact {
        if op.method.trim().is_empty() || batch.len() == 1 {
            return Err(StoreError::InvalidEvent);
        }
    } else if batch.len() > 1 {
        let Some(StorageWrite::Append {
            expected: first, ..
        }) = batch.first()
        else {
            return Err(StoreError::InvalidEvent);
        };
        if !batch.iter().all(|w| matches!(w, StorageWrite::Append {expected,..} if expected.agent_id==first.agent_id && expected.head_segment_id==first.head_segment_id)) {
            return Err(StoreError::InvalidEvent);
        }
    }
    Ok(fact)
}

pub(super) fn apply(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    batch: Vec<StorageWrite>,
    digest: &str,
    evidence: Option<&super::ClosedAttempt>,
) -> Result<CommitReceipt> {
    let subject = super::authorization::authorize(tx, caller, &batch)?;
    if batch.len() != 1
        && batch.iter().any(|w| {
            matches!(
                w,
                StorageWrite::SetDiaryReadGrants { .. } | StorageWrite::ReviewPaused { .. }
            )
        })
    {
        return Err(StoreError::InvalidEvent);
    }
    let explicit = operation(&batch)?;
    let op = match super::settlement::operation(tx, &batch)? {
        Some(terminal) if matches!(caller, StoreCaller::Host) && explicit.is_none() => {
            Some(terminal)
        }
        Some(_) => return Err(StoreError::Forbidden),
        None => explicit,
    };
    let proof = op.as_ref().map(|op| super::replay::OperationProof {
        op,
        caller: &subject,
        digest,
    });
    let key = if let Some(op) = &op {
        Some((subject.clone(), op.id.to_string(), op.method.as_str()))
    } else if let [StorageWrite::Append { expected, events }, ..] = batch.as_slice() {
        let first = events.first().ok_or(StoreError::InvalidEvent)?;
        Some((
            match caller {
                StoreCaller::Local { .. } => return Err(StoreError::Forbidden),
                StoreCaller::Host => expected.agent_id.to_string(),
                StoreCaller::Device { .. } => subject.clone(),
            },
            first.id.to_string(),
            "store.commit",
        ))
    } else {
        None
    };
    for stream in streams(&batch) {
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND deleted_at IS NULL)",
            [stream.to_string()],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(StoreError::Forbidden);
        }
    }
    let mut expired = false;
    if let Some((receipt_owner, id, method)) = &key {
        let prior: Option<(String, String, Option<String>, bool)> = tx
            .query_row(
                "SELECT method,payload_sha256,response_json,
             coalesce(state='completed' AND julianday(expires_at)>julianday('now'),0)
             FROM rpc_idempotency_receipts WHERE kind='rpc' AND caller_key=? AND idempotency_key=?",
                (receipt_owner, id),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((original, hash, json, valid)) = prior {
            if valid {
                if original != *method {
                    return Err(StoreError::KeyConflict);
                }
                if hash != digest {
                    // The previous writer accepted only host calls and keyed pure appends by Agent.
                    if !matches!(caller, StoreCaller::Host)
                        || proof.is_some()
                        || hash != canonical_content_sha256(&serde_json::to_value(&batch)?)?
                    {
                        return Err(StoreError::KeyConflict);
                    }
                }
                let receipt: CommitReceipt =
                    serde_json::from_str(json.as_deref().ok_or(StoreError::Reconcile)?)
                        .map_err(|_| StoreError::Reconcile)?;
                if let [StorageWrite::Request(op), StorageWrite::Dispatch(request)] =
                    batch.as_slice()
                    && (receipt.appended != [request.input_id, op.id] || !receipt.forks.is_empty())
                {
                    return Err(StoreError::Reconcile);
                }
                if let [StorageWrite::Request(op), StorageWrite::RetryDispatch(_)] =
                    batch.as_slice()
                    && (receipt.appended != [op.id] || !receipt.forks.is_empty())
                {
                    return Err(StoreError::Reconcile);
                }
                if op
                    .as_ref()
                    .is_some_and(|op| op.kind == OperationKind::TerminalPause)
                    && !super::settlement::matches_result(&batch, &receipt)
                {
                    return Err(StoreError::Reconcile);
                }
                return Ok(receipt);
            }
            expired = true;
        }
    }

    let previous = match &proof {
        Some(p) => p.lookup(tx, &batch)?,
        None => super::replay::pure_append(tx, &batch, digest)?,
    };
    if let Some(receipt) = previous {
        return Ok(receipt);
    }
    if expired {
        return Err(StoreError::Reconcile);
    }
    for stream in streams(&batch) {
        upcast::fence_writer(tx, stream)?;
    }

    let receipt = match (batch.as_slice(), &proof) {
        ([StorageWrite::Request(_), StorageWrite::RetryDispatch(req)], Some(proof)) => {
            super::retry::record(tx, proof, req, evidence.ok_or(StoreError::Reconcile)?)?
        }
        ([StorageWrite::Request(_), StorageWrite::Dispatch(request)], Some(proof)) => {
            super::dispatch::record(tx, proof, request)?
        }
        ([StorageWrite::Append { events, .. }], Some(proof))
            if proof.op.kind == OperationKind::TerminalPause =>
        {
            super::settlement::record(tx, proof, events)?
        }
        _ => apply_fresh(tx, batch, op.as_ref(), proof.as_ref(), digest)?,
    };
    if let Some((caller, id, method)) = key {
        tx.execute("INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
            VALUES('rpc',?,?,?,?,'completed',?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'))",
            (caller,id,method,digest,serde_json::to_string(&receipt)?))?;
    }
    Ok(receipt)
}

fn apply_fresh(
    tx: &Transaction<'_>,
    batch: Vec<StorageWrite>,
    op: Option<&HostOperation>,
    proof: Option<&super::replay::OperationProof<'_>>,
    digest: &str,
) -> Result<CommitReceipt> {
    if let Some(fact) = &op {
        let matches_target = match fact.kind {
            OperationKind::RetryDispatch | OperationKind::TerminalPause | OperationKind::Dispatch => return Err(StoreError::InvalidEvent),
            OperationKind::Handoff => true,
            OperationKind::BranchCreated => batch.iter().any(|w| matches!(w, StorageWrite::Fork {expected,..}
                if expected.agent_id == fact.expected.agent_id && expected.head_segment_id == fact.expected.head_segment_id)),
            OperationKind::GateResolved => {
                let mut found = false;
                for write in &batch {
                    if let StorageWrite::ResolveGate { gate_id, .. } = write {
                        found |= super::authorization::gate_agent(tx, *gate_id)? == Some(fact.expected.agent_id);
                    }
                }
                found
            }
        };
        if !matches_target {
            return Err(StoreError::InvalidEvent);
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
    let fact_end = if let Some(op) = &op {
        segment::check_head(tx, &op.expected)?;
        let count = totals.entry(op.expected.head_segment_id).or_insert(0);
        *count = count.checked_add(1).ok_or(StoreError::InvalidEvent)?;
        Some(
            op.expected
                .stream_seq
                .checked_add(*count)
                .ok_or(StoreError::InvalidEvent)?,
        )
    } else {
        None
    };
    let mut end_by_segment = HashMap::new();
    let mut receipt = CommitReceipt::default();
    let mut handoff = None;
    for write in batch {
        match write {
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
                    if super::replay::reserved_fact(&event, proof.is_some()) {
                        return Err(StoreError::InvalidEvent);
                    }
                    let batch_hash =
                        (proof.is_none() && receipt.appended.is_empty()).then_some(digest);
                    timeline::insert(
                        tx,
                        &expected,
                        seq,
                        end,
                        &event,
                        timeline::Evidence::Append(batch_hash),
                    )?;
                    receipt.appended.push(event.id);
                }
            }
            StorageWrite::Fork {
                expected,
                child_id,
                from_segment_id,
                through_stream_seq,
            } => receipt.forks.push(segment::fork(
                tx,
                &expected,
                child_id,
                from_segment_id,
                through_stream_seq,
                segment::Archives::Unread,
            )?),
            StorageWrite::ArchiveWorkspace { workspace_id } => {
                super::repos::workspace::archive(tx, workspace_id)?
            }
            StorageWrite::SetDiaryReadGrants {
                reader,
                expected_revision,
                diary_read_grants,
            } => super::diary::set_grants(tx, reader, expected_revision, &diary_read_grants)?,
            StorageWrite::ReviewPaused {
                expected,
                item,
                task,
                action,
            } => {
                segment::check_head(tx, &expected)?;
                super::dispatch::review_paused(tx, expected.agent_id, item, task, action)?;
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
                fence,
                lease_owner,
                expires_at,
            } => super::repos::runtime::renew(
                tx,
                &run_id,
                &step_name,
                fence,
                &lease_owner,
                &expires_at,
            )?,
            StorageWrite::SwitchSession(change) => {
                handoff = Some(super::repos::agent::switch_session(
                    tx,
                    op.as_ref().ok_or(StoreError::InvalidEvent)?,
                    *change,
                )?);
            }
            StorageWrite::RetryDispatch(_) | StorageWrite::Dispatch(_) => {
                return Err(StoreError::InvalidEvent);
            }
            StorageWrite::Request(_) => {}
        }
    }
    if let (Some(proof), Some(end)) = (proof, fact_end) {
        receipt.appended.push(proof.op.id);
        proof.record(tx, end, &receipt, handoff)?;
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
    async fn diary_read_policy(
        &self,
        caller: &StoreCaller,
        reader: AgentId,
    ) -> StoreResult<sei_types::policy::DiaryReadPolicy> {
        let pool = self.clone();
        let caller = caller.clone();
        blocking::unblock(move || {
            pool.read_in_own_transaction(|db| {
                let tx = db.unchecked_transaction()?;
                super::authorization::read_diary_policy(&tx, &caller, reader)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn checkout_active_refs(&self, id: sei_types::id::CheckoutId) -> StoreResult<u64> {
        let pool = self.clone();
        blocking::unblock(move || super::repos::workspace::active_refs(&pool, id))
            .await
            .map_err(Into::into)
    }

    async fn commit_as(
        &self,
        caller: &StoreCaller,
        batches: Vec<Vec<StorageWrite>>,
        mut receive: impl FnMut(usize, StoreResult<CommitReceipt>) + Send,
    ) -> StoreResult<()> {
        let mut rejected = HashSet::new();
        for (index, batch) in batches.into_iter().enumerate() {
            let touched = streams(&batch);
            let result = if touched.is_disjoint(&rejected) {
                let pool = self.clone();
                let caller = caller.clone();
                blocking::unblock(move || {
                    let digest = batch_digest(&caller, &batch)?;
                    let evidence = pool.retry_evidence(&caller, &batch)?;
                    pool.writer.transaction(None, move |tx| {
                        apply(tx, &caller, batch, &digest, evidence.as_ref())
                    })
                })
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
