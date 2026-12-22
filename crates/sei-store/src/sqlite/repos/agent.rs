//! Persist delivery and binding state together. The provider call happens outside this transaction.
use super::super::{Result, StoreError, upcast};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    event::Handoff,
    id::{EventId, PhysicalSessionId},
    schema::ReadEvent,
    store::{BindingAction, HostOperation, NativeHandleKind, SessionSwitch},
};

pub(in crate::sqlite) struct HandoffFact {
    pub target: PhysicalSessionId,
    pub intent: Option<EventId>,
    pub handoff: Handoff,
}

fn check_coverage(
    tx: &Transaction<'_>,
    agent: sei_types::id::AgentId,
    handoff: &Handoff,
) -> Result<()> {
    use std::collections::{HashMap, HashSet};
    let Handoff::Intent {
        ranges, exceptions, ..
    } = handoff
    else {
        return Err(StoreError::InvalidEvent);
    };
    let path = super::super::timeline::visible_segments(tx, agent)?
        .into_iter()
        .map(|s| s.bounds)
        .collect::<Vec<_>>();
    let mut ends = HashSet::new();
    let mut locations = HashMap::new();
    let agent = agent.to_string();
    let reset = super::super::handoff::reset(tx, &agent)?;
    for range in ranges.as_slice() {
        let segment =
            i64::try_from(range.segment_id.get()).map_err(|_| StoreError::InvalidEvent)?;
        let first =
            i64::try_from(range.from_stream_seq.get()).map_err(|_| StoreError::InvalidEvent)?;
        let last =
            i64::try_from(range.to_stream_seq.get()).map_err(|_| StoreError::InvalidEvent)?;
        let unconfirmed = super::super::dispatch::UNCONFIRMED_INPUT;
        let positions = super::super::dispatch::retry_positions("SELECT ?2");
        let mut q = tx.prepare_cached(&format!("{positions} SELECT e.stream_seq,e.batch_end_stream_seq,e.kind,
            e.subagent_key IS NULL AND e.codec=0 AND NOT ({unconfirmed}) AND e.seq>{reset}
            AND e.id NOT IN (SELECT input_event_id FROM agent_queue_items WHERE agent_id=?1
                AND status IN ('recalled','cancelled') AND input_event_id IS NOT NULL) AS retained
            FROM agent_events e JOIN agents a ON a.id=e.agent_id
            WHERE e.agent_id=?1 AND e.segment_id=?2 AND e.stream_seq BETWEEN ?3 AND ?4 ORDER BY e.stream_seq"))?;
        let mut rows = q.query((&agent, segment, first - 1, last))?;
        // An archive ends with a whole batch, so what follows it starts with one.
        if tx
            .prepare_cached("SELECT 1 FROM session_seals WHERE segment_id=? AND last_stream_seq=?")?
            .exists((segment, first - 1))?
        {
            ends.insert((segment as u64, (first - 1) as u64));
        }
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let seq = row.get::<_, i64>(0)?;
            if seq == row.get::<_, i64>(1)? && (seq == first - 1 || seq == last) {
                ends.insert((segment as u64, seq as u64));
            }
            if seq < first {
                continue;
            }
            let kind = row.get::<_, String>(2)?;
            if !row.get::<_, bool>(3)?
                || matches!(
                    kind.as_str(),
                    "handoff" | "context.reset" | "native.confirmed" | "input.withdrawn"
                )
            {
                return Err(StoreError::Conflict);
            }
            count += 1;
        }
        if count != last - first + 1 {
            return Err(StoreError::Conflict);
        }
    }
    for exception in exceptions.as_slice() {
        let (seg, seq): (i64, i64) = tx
            .query_row(
                "SELECT segment_id,stream_seq FROM agent_events WHERE agent_id=? AND id=?",
                (&agent, exception.event_id.to_string()),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(StoreError::Conflict)?;
        locations.insert(exception.event_id, (seg as u64, seq as u64));
    }
    handoff
        .validate_coverage(
            &path,
            |s, n| ends.contains(&(s, n)),
            |id| locations.get(&id).copied(),
        )
        .map_err(|_| StoreError::Conflict)
}

pub(in crate::sqlite) fn switch_session(
    tx: &Transaction<'_>,
    op: &HostOperation,
    change: SessionSwitch,
) -> Result<HandoffFact> {
    let agent = op.expected.agent_id.to_string();
    // A delegated Session opens a binding for every turn, so its handover is to the turn that
    // runs. The turn's own settlement decides what becomes of that binding.
    let running: Option<String> = tx
        .query_row(
            "SELECT p.id FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id AND p.agent_id=a.id
             WHERE a.id=? AND a.kind='session' AND a.status='running' AND p.status='delivering'",
            [&agent],
            |r| r.get(0),
        )
        .optional()?;
    let previous = change.previous.map(|id| id.to_string());
    let reset = super::super::handoff::reset(tx, &agent)?;
    let guard: bool = tx.query_row(
        // Delegated execution uses its Task reset boundary and starts through the Run engine.
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id=?1 AND kind='bot' AND active_physical_session_id IS ?2
         AND (?2 IS NULL OR EXISTS(SELECT 1 FROM physical_sessions WHERE id=?2 AND agent_id=?1 AND status='active')))",
        (&agent,&previous),|r|r.get(0))?;
    if !guard && running.is_none() {
        return Err(StoreError::Conflict);
    }
    let remember = |thread: bool| {
        tx.execute(&format!("INSERT INTO temp.live_handoffs SELECT ?1,a.path_version,a.active_physical_session_id,{reset},?2 FROM agents a WHERE a.id=?3"),
            (op.id.to_string(), thread, &agent))
    };
    let (target, intent) = match (&change.action, &change.handoff) {
        (
            BindingAction::Attach,
            Handoff::Intent {
                target_physical_session_id: target,
                target_native_id,
                ..
            },
        ) if running == Some(target.to_string()) => {
            super::super::handoff::may_hand_over(tx, &agent)?;
            check_coverage(tx, op.expected.agent_id, &change.handoff)?;
            let native = target_native_id.as_ref().map(|id| id.as_str());
            let (session, thread) = handles(change.handle_kind, native);
            check_untaken(tx, *target, session, thread, true)?;
            remember(matches!(change.handle_kind, NativeHandleKind::Thread))?;
            (*target, None)
        }
        (
            BindingAction::Begin {
                provider,
                model,
                account_ref,
                host_id,
                strategy,
            },
            Handoff::Intent {
                handoff_id,
                target_physical_session_id,
                target_native_id,
                projection_version,
                projection_digest,
                ..
            },
        ) => {
            if provider.trim().is_empty()
                || handoff_id.trim().is_empty()
                || *projection_version == 0
                || projection_digest.len() != 64
                || !projection_digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(StoreError::InvalidEvent);
            }
            check_coverage(tx, op.expected.agent_id, &change.handoff)?;
            let native = target_native_id.as_ref().map(|id| id.as_str());
            let (session, thread) = handles(change.handle_kind, native);
            let host = host_id.map(|id| id.to_string());
            let strategy = serde_json::to_value(strategy)?;
            let inserted = tx.execute(
                "INSERT INTO physical_sessions(id,agent_id,ordinal,provider,model,account_ref,host_id,native_session_id,native_thread_id,handoff_strategy,status,created_at,updated_at)
                 SELECT ?1,?2,coalesce((SELECT max(ordinal) FROM physical_sessions WHERE agent_id=?2),0)+1,?3,?4,?5,?6,?7,?8,?9,'delivering',?10,?10
                 WHERE NOT EXISTS(SELECT 1 FROM physical_sessions WHERE agent_id=?2 AND status='delivering')",
                 rusqlite::params![target_physical_session_id.to_string(),agent,provider,model,account_ref,host,session,thread,strategy.as_str(),op.occurred_at])?;
            if inserted != 1 {
                return Err(StoreError::Conflict);
            }
            check_native_handle(
                tx,
                *target_physical_session_id,
                session,
                thread,
                strategy.as_str() == Some("delta_since_last_seen"),
            )?;
            remember(matches!(change.handle_kind, NativeHandleKind::Thread))?;
            (*target_physical_session_id, None)
        }
        (BindingAction::Finish { intent }, terminal) => {
            let (handoff_id, native, status) = match terminal {
                Handoff::Delivered {
                    handoff_id,
                    target_native_id,
                } => (handoff_id, Some(target_native_id.as_str()), "active"),
                Handoff::Unsent {
                    handoff_id,
                    target_native_id,
                }
                | Handoff::Unknown {
                    handoff_id,
                    target_native_id,
                } => (
                    handoff_id,
                    target_native_id.as_ref().map(|id| id.as_str()),
                    "failed",
                ),
                _ => return Err(StoreError::InvalidEvent),
            };
            let visible: bool = tx.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM agent_events e JOIN agents a ON a.id=e.agent_id
                 WHERE e.agent_id=? AND e.id=? AND e.seq>{reset})"
                ),
                (&agent, intent.to_string()),
                |r| r.get(0),
            )?;
            let invalidated = !visible;
            if invalidated && !matches!(terminal, Handoff::Unknown { .. }) {
                return Err(StoreError::Reconcile);
            }
            // Recovery may retire a detached binding. Only its original host fact can identify it.
            let mut q = tx.prepare_cached(
                "SELECT e.*, e.agent_id AS writer_agent_id FROM timeline_events e
                 WHERE e.agent_id=?1 AND e.id=?2 AND e.schema_version=?3 AND e.kind='handoff' AND e.actor_kind='system'
                 AND e.causation_event_id IS NULL AND e.subagent_key IS NULL AND e.codec=0")?;
            let mut rows = q.query((
                &agent,
                intent.to_string(),
                sei_types::schema::HANDOFF_PROOF_VERSION,
            ))?;
            let ReadEvent::Current(row) =
                upcast::decode(rows.next()?.ok_or(StoreError::Reconcile)?)?
            else {
                return Err(StoreError::Reconcile);
            };
            let original: Handoff = serde_json::from_value(row.payload_json)?;
            let Handoff::Intent {
                handoff_id: original_id,
                target_native_id,
                target_physical_session_id: target,
                ..
            } = &original
            else {
                return Err(StoreError::Conflict);
            };
            let known = target_native_id.as_ref().map(|id| id.as_str());
            if original_id != handoff_id
                || row.physical_session_id != Some(*target)
                || known.zip(native).is_some_and(|(a, b)| a != b)
            {
                return Err(StoreError::Conflict);
            }
            let (session, thread) = handles(change.handle_kind, native.or(known));
            if !matches!(terminal, Handoff::Unknown { .. }) {
                let live: bool = tx.query_row(&format!("SELECT EXISTS(SELECT 1 FROM temp.live_handoffs h JOIN agents a
                    ON a.path_version=h.path_version AND {reset}=h.reset_seq AND a.active_physical_session_id IS h.previous
                    WHERE h.intent_id=?1 AND a.id=?2 AND h.thread=?3)"),
                    (intent.to_string(), &agent, matches!(change.handle_kind, NativeHandleKind::Thread)), |r|r.get(0))?;
                if !live {
                    return Err(StoreError::Reconcile);
                }
            }
            if running == Some(target.to_string()) {
                if status == "active" {
                    super::super::handoff::may_hand_over(tx, &agent)?;
                    check_coverage(tx, op.expected.agent_id, &original)?;
                    check_untaken(tx, *target, session, thread, true)?;
                }
                let kept = tx.execute(
                    "UPDATE physical_sessions SET native_session_id=coalesce(?2,native_session_id),
                       native_thread_id=coalesce(?3,native_thread_id),updated_at=?4 WHERE id=?1
                       AND (?2 IS NULL OR native_session_id IS NULL OR native_session_id=?2)
                       AND (?3 IS NULL OR native_thread_id IS NULL OR native_thread_id=?3)",
                    (target.to_string(), session, thread, &op.occurred_at),
                )?;
                if kept != 1 {
                    return Err(StoreError::Conflict);
                }
                if matches!(terminal, Handoff::Unknown { .. }) {
                    quarantine(tx, op, &agent, *target)?;
                }
                tx.execute(
                    "DELETE FROM temp.live_handoffs WHERE intent_id=?",
                    [intent.to_string()],
                )?;
                return Ok(HandoffFact {
                    target: *target,
                    intent: Some(*intent),
                    handoff: change.handoff,
                });
            }
            if status == "active" {
                check_coverage(tx, op.expected.agent_id, &original)?;
                let resume: bool=tx.query_row("SELECT handoff_strategy IS 'delta_since_last_seen' FROM physical_sessions WHERE id=?",
                    [target.to_string()],|r|r.get(0))?;
                check_native_handle(tx, *target, session, thread, resume && known.is_some())?;
            }
            let status = if invalidated { "expired" } else { status };
            let changed=tx.execute("UPDATE physical_sessions SET status=?3,updated_at=?4,
                native_session_id=?5,native_thread_id=?6 WHERE agent_id=?1 AND id=?2 AND status='delivering'
                AND (native_session_id IS NULL OR native_session_id IS ?5) AND (native_thread_id IS NULL OR native_thread_id IS ?6)",
                (&agent,target.to_string(),status,&op.occurred_at,session,thread))?;
            if changed != 1 {
                return Err(StoreError::Conflict);
            }
            if status == "active" {
                tx.execute("UPDATE physical_sessions SET status='closed',updated_at=? WHERE agent_id=? AND id=? AND status='active'",
                    (&op.occurred_at,&agent,previous))?;
                tx.execute(
                    "UPDATE agents SET active_physical_session_id=?, updated_at=? WHERE id=?",
                    (target.to_string(), &op.occurred_at, &agent),
                )?;
            } else if matches!(terminal, Handoff::Unknown { .. }) {
                quarantine(tx, op, &agent, *target)?;
            }
            tx.execute(
                "DELETE FROM temp.live_handoffs WHERE intent_id=?",
                [intent.to_string()],
            )?;
            (*target, Some(*intent))
        }
        _ => return Err(StoreError::InvalidEvent),
    };
    Ok(HandoffFact {
        target,
        intent,
        handoff: change.handoff,
    })
}

/// Nobody knows what the target's thread holds now, so no binding returns to it.
fn quarantine(
    tx: &Transaction<'_>,
    op: &HostOperation,
    agent: &str,
    target: PhysicalSessionId,
) -> Result<()> {
    tx.execute("UPDATE physical_sessions AS old SET status='expired',updated_at=?1 WHERE old.agent_id=?2 AND old.status='closed'
        AND EXISTS(SELECT 1 FROM physical_sessions t WHERE t.id=?3 AND t.provider=old.provider AND t.host_id IS old.host_id
        AND t.account_ref IS old.account_ref AND (t.native_session_id=old.native_session_id OR t.native_thread_id=old.native_thread_id))",
        (&op.occurred_at, agent, target.to_string()))?;
    Ok(())
}

/// No other binding uses the thread; with `resume`, the agent's own closed ones may have.
fn check_untaken(
    tx: &Transaction<'_>,
    target: PhysicalSessionId,
    session: Option<&str>,
    thread: Option<&str>,
    resume: bool,
) -> Result<()> {
    let id = target.to_string();
    let collision: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM physical_sessions t JOIN physical_sessions p
        ON p.provider=t.provider AND p.account_ref IS t.account_ref AND p.host_id IS t.host_id
        WHERE t.id=?1 AND p.id<>t.id AND (p.native_session_id=?2 OR p.native_thread_id=?3)
        AND (?4=0 OR p.agent_id<>t.agent_id OR p.status<>'closed'))",
        (&id, session, thread, resume),
        |r| r.get(0),
    )?;
    if collision {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

fn check_native_handle(
    tx: &Transaction<'_>,
    target: PhysicalSessionId,
    session: Option<&str>,
    thread: Option<&str>,
    resume: bool,
) -> Result<()> {
    check_untaken(tx, target, session, thread, resume)?;
    let id = target.to_string();
    if resume {
        let latest: bool = tx.query_row(
            "SELECT t.account_ref,t.model,coalesce((SELECT p.status='closed' AND p.account_ref=t.account_ref
             AND p.host_id=t.host_id AND p.model=t.model AND (p.native_session_id=?2 OR p.native_thread_id=?3)
             FROM physical_sessions p WHERE p.agent_id=t.agent_id AND p.provider=t.provider AND p.id<>t.id
             ORDER BY ordinal DESC LIMIT 1),0) FROM physical_sessions t WHERE t.id=?1",
            (&id,session,thread), |row| {
                let account:Option<String>=row.get(0)?;
                let model:Option<String>=row.get(1)?;
                Ok(account.is_some_and(|s|!s.trim().is_empty())
                    && model.is_some_and(|s|!s.trim().is_empty()) && row.get::<_,bool>(2)?)
            })?;
        if !latest {
            return Err(StoreError::Conflict);
        }
    }
    Ok(())
}

fn handles(kind: NativeHandleKind, native: Option<&str>) -> (Option<&str>, Option<&str>) {
    match kind {
        NativeHandleKind::Session => (native, None),
        NativeHandleKind::Thread => (None, native),
    }
}

/// The previous writer can no longer attest delivery. Resolve each retained intent separately.
/// A delegated Session's is resolved when its interrupted turn is settled.
pub(in crate::sqlite) fn recover_deliveries(pool: &super::super::StorePool) -> Result<()> {
    let mut after = 0;
    loop {
        let next: Option<(i64, String)> = pool.read(|db| {
            let mut query = db.prepare_cached(
                "SELECT p.rowid,p.id FROM physical_sessions p JOIN agents a ON a.id=p.agent_id
                 WHERE p.status='delivering' AND a.kind='bot' AND a.deleted_at IS NULL AND p.rowid>? ORDER BY p.rowid LIMIT 1",
            )?;
            Ok(query.query_row([after], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
        })?;
        let Some((rowid, target)) = next else {
            return Ok(());
        };
        after = rowid;
        match pool
            .writer
            .transaction(None, move |tx| recover_one(tx, &target))
        {
            // Keep an unprovable binding fenced. Other streams can still open.
            Err(
                StoreError::Reconcile
                | StoreError::NewerSchema
                | StoreError::Conflict
                | StoreError::InvalidEvent
                | StoreError::Json(_),
            ) => (),
            result => result?,
        }
    }
}

fn recover_one(tx: &Transaction<'_>, target: &str) -> Result<()> {
    use sei_types::{
        id::IdGenerator,
        store::{ExpectedHead, OperationKind, StorageWrite, StoreCaller},
    };
    let mut q=tx.prepare_cached("SELECT e.*, e.agent_id AS writer_agent_id FROM physical_sessions p JOIN timeline_events e
        ON e.agent_id=p.agent_id AND e.physical_session_id=p.id
        WHERE p.id=?1 AND p.status='delivering' AND e.kind='handoff' AND e.subagent_key IS NULL
        AND e.causation_event_id IS NULL AND e.schema_version=?2 AND e.codec=0 AND e.actor_kind='system' LIMIT 2")?;
    let mut rows = q.query((target, sei_types::schema::HANDOFF_PROOF_VERSION))?;
    let ReadEvent::Current(row) = upcast::decode(rows.next()?.ok_or(StoreError::Reconcile)?)?
    else {
        return Err(StoreError::Reconcile);
    };
    if rows.next()?.is_some() {
        return Err(StoreError::Reconcile);
    }
    let Handoff::Intent {
        handoff_id,
        target_native_id,
        target_physical_session_id,
        ..
    } = serde_json::from_value(row.payload_json)?
    else {
        return Err(StoreError::Reconcile);
    };
    if target_physical_session_id.to_string() != target {
        return Err(StoreError::Reconcile);
    }
    let mut head = tx.prepare_cached(&format!(
        "SELECT a.head_segment_id,a.path_version,{},
            a.active_physical_session_id,p.native_thread_id IS NOT NULL
         FROM agents a JOIN physical_sessions p ON p.agent_id=a.id WHERE p.id=?",
        super::super::seal::end_of("a.head_segment_id")
    ))?;
    let (expected, previous, is_thread) = head.query_row([target], |r| {
        Ok((
            ExpectedHead {
                agent_id: row.agent_id,
                head_segment_id: r.get(0)?,
                path_version: r.get(1)?,
                stream_seq: r.get(2)?,
            },
            r.get::<_, Option<String>>(3)?,
            r.get::<_, bool>(4)?,
        ))
    })?;
    let (now, millis, entropy): (String,i64,[u8;10]) = tx.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now'), cast(unixepoch('subsec')*1000 AS INTEGER), randomblob(10)",
        [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let id = EventId::generate_at(
        &mut IdGenerator::default(),
        millis.try_into().map_err(|_| StoreError::InvalidEvent)?,
        || entropy,
    )
    .map_err(|_| StoreError::InvalidEvent)?;
    let previous = previous
        .map(|s| s.parse())
        .transpose()
        .map_err(|_| StoreError::Reconcile)?;
    let batch = vec![
        StorageWrite::Request(HostOperation {
            id,
            method: "session.reconcile".into(),
            expected,
            kind: OperationKind::Handoff,
            channel: row.channel,
            occurred_at: now,
        }),
        StorageWrite::SwitchSession(Box::new(SessionSwitch {
            previous,
            handle_kind: if is_thread {
                NativeHandleKind::Thread
            } else {
                NativeHandleKind::Session
            },
            action: BindingAction::Finish { intent: row.id },
            handoff: Handoff::Unknown {
                handoff_id,
                target_native_id,
            },
        })),
    ];
    let caller = StoreCaller::Host;
    let digest = super::super::group_commit::batch_digest(&caller, &batch)?;
    super::super::group_commit::apply(tx, &caller, batch, &digest, None)?;
    Ok(())
}
