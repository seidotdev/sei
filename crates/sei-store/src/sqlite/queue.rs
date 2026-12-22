//! Inputs that wait for their Session. One is sent at a time, and only after the one before it
//! is known to have ended.
use super::{
    Result, StoreError, StorePool, authorization, dispatch, group_commit,
    project::{NOW, new_id},
    session,
};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    event::{Capture, Completeness, EventContent, Observation, Outcome, Phase, Source, Subject},
    id::{AgentId, EventId, QueueItemId},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, DiaryChannel, QueueItemStatus, TrustRole},
    store::{
        DelegatedSession, DispatchRequest, DispatchTarget, HostOperation, InputOrigin, NewEvent,
        OperationKind, QueueEntry, QueueInput, QueueStore, StorageWrite, StoreCaller, StoreResult,
    },
};
use serde_json::{Value, json};
use std::num::NonZeroU64;

const METHOD: &str = "agent.send";

fn enqueue(tx: &Transaction<'_>, input: &QueueInput) -> Result<QueueEntry> {
    let sender = authorization::input_origin(tx, input.session_id, input.origin)?;
    // Local callers share the receipts of the other local methods.
    let caller = match input.origin {
        InputOrigin::LocalUser(_) => "host".to_owned(),
        InputOrigin::Device(id) => id.to_string(),
    };
    if input.idempotency_key.trim().is_empty()
        || input.content.trim().is_empty()
        || input.content.len() > group_commit::MAX_BATCH_BYTES / 2
    {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&json!({
        "session_id": input.session_id, "content": input.content, "pass_env": input.pass_env,
    }))?;
    if let Some(json) =
        session::prior_receipt(tx, &caller, &input.idempotency_key, METHOD, &digest)?
    {
        let receipt: Value = serde_json::from_str(&json).map_err(|_| StoreError::Reconcile)?;
        let item = receipt["queue_item_id"].as_str().map(str::parse);
        return entry(tx, item.and_then(|v| v.ok()).ok_or(StoreError::Reconcile)?);
    }
    let agent = input.session_id.to_string();
    check_open(tx, &agent)?;
    let held = blocked(tx, input.session_id)? || exists(tx, &agent, "status='paused'")?;
    let id: QueueItemId = new_id("que_");
    let (device, uid) = match input.origin {
        InputOrigin::Device(id) => (Some(id.to_string()), None),
        InputOrigin::LocalUser(uid) => (None, Some(uid)),
    };
    tx.execute(
        &format!(
            "INSERT INTO agent_queue_items(id,agent_id,position,channel,sender_ref,origin_device_id,
               origin_local_uid,content,pass_env_json,status,created_at,updated_at)
             VALUES(?1,?2,(SELECT coalesce(max(position),0)+1 FROM agent_queue_items WHERE agent_id=?2),
               'cli',?3,?4,?5,?6,?7,?8,{NOW},{NOW})"
        ),
        (id.to_string(), &agent, sender, device, uid, &input.content, json!(input.pass_env).to_string(), if held { "paused" } else { "pending" }),
    )?;
    // Only the ID: a copy of the text would outlive a purge.
    session::receipt(
        tx,
        &caller,
        &input.idempotency_key,
        METHOD,
        &digest,
        &json!({ "queue_item_id": id }),
    )?;
    entry(tx, id)
}

/// A Session whose vendor thread is lost can only go on after an explicit rebuild.
fn check_open(tx: &Transaction<'_>, agent: &str) -> Result<()> {
    let open: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents a JOIN workspaces w ON w.id=a.workspace_id
           AND w.archived_at IS NULL AND w.deleted_at IS NULL
         WHERE a.id=? AND a.kind='session' AND a.status IN ('idle','running') AND a.deleted_at IS NULL)",
        [agent],
        |r| r.get(0),
    )?;
    open.then_some(()).ok_or(StoreError::Conflict)
}

fn exists(tx: &Transaction<'_>, agent: &str, filter: &str) -> Result<bool> {
    Ok(tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM agent_queue_items WHERE agent_id=? AND {filter})"),
        [agent],
        |r| r.get(0),
    )?)
}

/// Whether the turn of an earlier input is over and nobody knows what became of it.
fn blocked(tx: &Transaction<'_>, agent: AgentId) -> Result<bool> {
    let agent = agent.to_string();
    let running: bool = tx.query_row(
        "SELECT status='running' FROM agents WHERE id=?",
        [&agent],
        |r| r.get(0),
    )?;
    Ok(!running && dispatch::unresolved(tx, &agent)?)
}

/// Refuse a turn that would go past inputs that wait. After a lost turn was reviewed, a
/// rebuilt thread may start while the rest stays paused.
pub(super) fn check_bypass(tx: &Transaction<'_>, agent: AgentId, rebuild: bool) -> Result<()> {
    if blocked(tx, agent)?
        || (!rebuild && exists(tx, &agent.to_string(), "status IN ('pending','paused')")?)
    {
        return Err(StoreError::QueuePaused);
    }
    Ok(())
}

pub(super) fn pause(tx: &Transaction<'_>, agent: AgentId) -> Result<()> {
    tx.execute(
        &format!("UPDATE agent_queue_items SET status='paused',updated_at={NOW} WHERE agent_id=? AND status='pending'"),
        [agent.to_string()],
    )?;
    Ok(())
}

fn entry(tx: &rusqlite::Connection, item: QueueItemId) -> Result<QueueEntry> {
    type Row = (
        String,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = tx
        .query_row(
            "SELECT agent_id,position,status,content,input_event_id,pass_env_json FROM agent_queue_items WHERE id=?",
            [item.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?;
    let (agent, position, status, content, input, env) = row.ok_or(StoreError::Conflict)?;
    let status: QueueItemStatus = serde_json::from_value(json!(status))?;
    let mut entry = QueueEntry {
        queue_item_id: item,
        session_id: agent.parse().map_err(|_| StoreError::Reconcile)?,
        position,
        status,
        content,
        pass_env: env.map_or(Ok(Vec::new()), |env| serde_json::from_str(&env))?,
        input_event_id: input.as_deref().and_then(|id| id.parse().ok()),
        physical_session_id: None,
        confirmed: false,
        outcome: None,
        reason: None,
        needs_review: false,
    };
    let Some(input) = input else {
        return Ok(entry);
    };
    let Some((intent, physical, confirmed)) = dispatch::attempt(tx, &input)? else {
        return Ok(entry);
    };
    entry.physical_session_id = physical.parse().ok();
    entry.confirmed = confirmed;
    let mut facts = tx.prepare_cached(
        "SELECT s.schema_version,s.payload_json FROM timeline_events s JOIN timeline_events i ON i.id=?
         WHERE s.segment_id=i.segment_id AND s.stream_seq>i.stream_seq AND s.causation_event_id=i.id
           AND s.kind='execution.observed' AND s.schema_version IN (1,4) AND s.codec=0
           AND s.actor_kind='system' AND s.subagent_key IS NULL ORDER BY s.stream_seq",
    )?;
    let mut reviewed = false;
    for fact in facts.query_map([intent], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?))
    })? {
        let (version, payload) = fact?;
        let mut fact: Value = serde_json::from_str(&payload)?;
        if version == 4 {
            fact = fact["observation"].take();
        }
        reviewed |= fact["phase"] == "reconciled";
        if let Ok(outcome) = serde_json::from_value(fact["outcome"].clone()) {
            entry.outcome = Some(outcome);
            entry.reason = fact["reason"].as_str().map(str::to_owned);
        }
    }
    entry.needs_review =
        !reviewed && !confirmed && entry.outcome.is_some_and(|o| o != Outcome::Succeeded);
    Ok(entry)
}

fn entries(tx: &rusqlite::Connection, agent: AgentId) -> Result<Vec<QueueEntry>> {
    // Nothing is dispatched past an unresolved input, so only the last dispatched one can be.
    let mut query = tx.prepare_cached(
        "SELECT q.id FROM agent_queue_items q LEFT JOIN timeline_events e ON e.id=q.input_event_id
         WHERE q.agent_id=?1 AND (q.status IN ('pending','paused') OR q.id=(
           SELECT d.id FROM agent_queue_items d JOIN timeline_events i ON i.id=d.input_event_id
           WHERE d.agent_id=?1 AND d.status='dispatched' ORDER BY i.seq DESC LIMIT 1))
         ORDER BY e.seq IS NULL, q.position, q.id",
    )?;
    let ids: Vec<String> = query
        .query_map([agent.to_string()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all = Vec::new();
    for id in ids {
        let entry = entry(tx, id.parse().map_err(|_| StoreError::Reconcile)?)?;
        if entry.status != QueueItemStatus::Dispatched
            || entry.outcome.is_none()
            || entry.needs_review
        {
            all.push(entry);
        }
    }
    Ok(all)
}

fn recall(tx: &Transaction<'_>, item: QueueItemId) -> Result<QueueEntry> {
    let before = entry(tx, item)?;
    let withdrawn = tx.execute(
        &format!(
            "UPDATE agent_queue_items SET status='recalled',content=NULL,updated_at={NOW}
             WHERE id=? AND status IN ('pending','paused') AND input_event_id IS NULL"
        ),
        [item.to_string()],
    )?;
    let mut after = entry(tx, item)?;
    if withdrawn == 1 {
        // Given back once, for the user to edit.
        after.content = before.content;
    }
    Ok(after)
}

fn reorder(
    tx: &Transaction<'_>,
    item: QueueItemId,
    before: Option<QueueItemId>,
) -> Result<QueueEntry> {
    let agent = entry(tx, item)?.session_id;
    let (mut ids, positions): (Vec<String>, Vec<i64>) = tx
        .prepare(
            "SELECT id,position FROM agent_queue_items WHERE agent_id=? AND status IN ('pending','paused')
             ORDER BY position,id",
        )?
        .query_map([agent.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, i64)>>>()?
        .into_iter()
        .unzip();
    let place = |ids: &[String], id: QueueItemId| {
        (ids.iter().position(|i| *i == id.to_string())).ok_or(StoreError::Conflict)
    };
    let moved = ids.remove(place(&ids, item)?);
    let to = match before {
        Some(before) => place(&ids, before)?,
        None => ids.len(),
    };
    ids.insert(to, moved);
    for (id, position) in ids.iter().zip(positions) {
        tx.execute(
            &format!("UPDATE agent_queue_items SET position=?,updated_at={NOW} WHERE id=?"),
            (position, id),
        )?;
    }
    entry(tx, item)
}

fn resume_queue(tx: &Transaction<'_>, agent: AgentId) -> Result<Vec<QueueEntry>> {
    if blocked(tx, agent)? {
        return Err(StoreError::QueuePaused);
    }
    check_open(tx, &agent.to_string())?;
    tx.execute(
        &format!("UPDATE agent_queue_items SET status='pending',updated_at={NOW} WHERE agent_id=? AND status='paused'"),
        [agent.to_string()],
    )?;
    entries(tx, agent)
}

fn review(tx: &Transaction<'_>, item: QueueItemId) -> Result<QueueEntry> {
    let found = entry(tx, item)?;
    let (Some(input), true) = (found.input_event_id, found.needs_review) else {
        return Err(StoreError::Conflict);
    };
    if !blocked(tx, found.session_id)? {
        return Err(StoreError::Conflict);
    }
    let (intent, ..) = dispatch::attempt(tx, &input.to_string())?.ok_or(StoreError::Reconcile)?;
    let turn: Option<String> = tx.query_row(
        "SELECT turn_id FROM timeline_events WHERE id=?",
        [&intent],
        |r| r.get(0),
    )?;
    let fact = NewEvent {
        id: new_id("evt_"),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: turn,
        causation_event_id: intent.parse().ok(),
        trace_id: None,
        physical_session_id: found.physical_session_id,
        raw_event_id: None,
        actor_kind: ActorKind::System,
        is_state_block: false,
        content: EventContent::ExecutionObserved(
            Observation {
                subject: Subject::Turn,
                phase: Phase::Reconciled,
                capture: Capture {
                    source: Source::Host,
                    completeness: Completeness::Complete,
                    losses: Vec::new(),
                },
                // The user looked; that is no evidence of how it went.
                outcome: Some(Outcome::Unknown),
                reason: Some("the user checked what it left behind; it was not sent again".into()),
                content_blocks: Vec::new(),
            }
            .try_into()
            .map_err(|_| StoreError::InvalidEvent)?,
        ),
        occurred_at: jiff::Timestamp::now().to_string(),
    };
    session::append(tx, session::head(tx, found.session_id)?, vec![fact])?;
    entry(tx, item)
}

fn dispatch(tx: &Transaction<'_>, item: QueueItemId) -> Result<Option<(DelegatedSession, String)>> {
    type Head = (String, Option<String>, Option<u32>);
    let agent = entry(tx, item)?.session_id;
    let head: Option<Head> = tx
        .query_row(
            "SELECT id,origin_device_id,origin_local_uid FROM agent_queue_items
             WHERE agent_id=? AND status='pending' ORDER BY position,id LIMIT 1",
            [agent.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((_, device, uid)) = head.filter(|(id, ..)| *id == item.to_string()) else {
        return Ok(None);
    };
    let origin = match (device, uid) {
        (Some(id), None) => id.parse().ok().map(InputOrigin::Device),
        (None, Some(uid)) => Some(InputOrigin::LocalUser(uid)),
        _ => None,
    };
    let allowed = origin.ok_or(StoreError::Forbidden).and_then(|origin| {
        authorization::input_origin(tx, agent, origin)?;
        Ok(origin)
    });
    let origin = match allowed {
        Ok(origin) => origin,
        Err(StoreError::Forbidden | StoreError::Revoked) => {
            tx.execute(
                &format!(
                    "UPDATE agent_queue_items SET status='paused',updated_at={NOW} WHERE id=?"
                ),
                [item.to_string()],
            )?;
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if dispatch::unresolved(tx, &agent.to_string())? {
        return Ok(None);
    }
    let mut session = match session::reopen(tx, agent, None, false) {
        Err(StoreError::Conflict) => return Ok(None),
        session => session?,
    };
    let generation: i64 = tx.query_row(
        "SELECT space_generation FROM space_state WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let intent: EventId = new_id("evt_");
    let input: EventId = new_id("evt_");
    let batch = vec![
        StorageWrite::Request(HostOperation {
            id: intent,
            expected: session::head(tx, agent)?,
            kind: OperationKind::Dispatch,
            method: "queue.dispatch".into(),
            channel: DiaryChannel::Cli,
            occurred_at: jiff::Timestamp::now().to_string(),
        }),
        StorageWrite::Dispatch(Box::new(DispatchRequest {
            input_id: input,
            origin,
            target: DispatchTarget {
                queue_item_id: item,
                physical_session_id: session.physical_session_id,
                turn_id: format!("turn_{}", ulid::Ulid::generate()),
                space_generation: u64::try_from(generation)
                    .ok()
                    .and_then(NonZeroU64::new)
                    .ok_or(StoreError::Reconcile)?,
                task: None,
            },
        })),
    ];
    let digest = group_commit::batch_digest(&StoreCaller::Host, &batch)?;
    let receipt = group_commit::apply(tx, &StoreCaller::Host, batch, &digest, None)?;
    session.prompt_event_id = Some(input);
    Ok(Some((
        session,
        receipt.delivery.ok_or(StoreError::Reconcile)?,
    )))
}

impl StorePool {
    async fn queued<T: Send + 'static>(
        &self,
        change: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> StoreResult<T> {
        let writer = self.writer.clone();
        blocking::unblock(move || writer.transaction(None, change))
            .await
            .map_err(Into::into)
    }
}

impl QueueStore for StorePool {
    async fn enqueue(&self, input: &QueueInput) -> StoreResult<QueueEntry> {
        let input = input.clone();
        self.queued(move |tx| enqueue(tx, &input)).await
    }

    async fn queue(&self, session: AgentId) -> StoreResult<Vec<QueueEntry>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| entries(db, session)))
            .await
            .map_err(Into::into)
    }

    async fn queue_item(&self, item: QueueItemId) -> StoreResult<QueueEntry> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| entry(db, item)))
            .await
            .map_err(Into::into)
    }

    async fn recall(&self, item: QueueItemId) -> StoreResult<QueueEntry> {
        self.queued(move |tx| recall(tx, item)).await
    }

    async fn reorder(
        &self,
        item: QueueItemId,
        before: Option<QueueItemId>,
    ) -> StoreResult<QueueEntry> {
        self.queued(move |tx| reorder(tx, item, before)).await
    }

    async fn resume_queue(&self, session: AgentId) -> StoreResult<Vec<QueueEntry>> {
        self.queued(move |tx| resume_queue(tx, session)).await
    }

    async fn review(&self, item: QueueItemId) -> StoreResult<QueueEntry> {
        self.queued(move |tx| review(tx, item)).await
    }

    async fn pause_queue(&self, session: AgentId) -> StoreResult<()> {
        self.queued(move |tx| pause(tx, session)).await
    }

    async fn dispatch(&self, item: QueueItemId) -> StoreResult<Option<(DelegatedSession, String)>> {
        self.queued(move |tx| dispatch(tx, item)).await
    }

    async fn waiting(&self) -> StoreResult<Vec<AgentId>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                db.prepare(
                    "SELECT DISTINCT agent_id FROM agent_queue_items WHERE status='pending'",
                )?
                .query_map([], |r| r.get::<_, String>(0))?
                .map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
                .collect()
            })
        })
        .await
        .map_err(Into::into)
    }
}
