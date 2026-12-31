//! Inputs that wait for their Session. One is sent at a time, and only after the one before it
//! is known to have ended.
use super::{
    Result, StoreError, StorePool, attachments, authorization, calls, dispatch, group_commit,
    handoff,
    project::{NOW, new_id},
    scope, session,
};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    event::{
        Capture, Completeness, EventContent, Message, Observation, Outcome, Phase, Source, Subject,
    },
    id::{AgentId, EffectId, EventId, PhysicalSessionId, QueueItemId},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, DiaryChannel, QueueItemStatus, QueueItemUrgency, TrustRole},
    store::{
        About, ClientCall, DelegatedSession, DispatchRequest, DispatchTarget, HostOperation,
        InputOrigin, NewEvent, OperationKind, QueueEntry, QueueInput, QueueStore, Steer,
        SteerState, StorageWrite, StoreCaller, StoreResult, TurnProgress,
    },
    transcript::Sourced,
};
use serde_json::{Value, json};
use std::num::NonZeroU64;

const METHOD: &str = "agent.send";

pub(super) fn enqueue(
    tx: &Transaction<'_>,
    input: &QueueInput,
    about: &About,
) -> Result<QueueEntry> {
    let sender = authorization::input_origin(tx, input.session_id.agent(), input.origin)?;
    // Local callers share the receipts of the other local methods.
    let caller = match input.origin {
        InputOrigin::LocalUser(_) => "host".to_owned(),
        InputOrigin::Device(id) => id.to_string(),
        InputOrigin::Host {} | InputOrigin::Session(_) => return Err(StoreError::Forbidden),
    };
    if input.idempotency_key.trim().is_empty()
        || input.content.trim().is_empty()
        || input.content.len() > group_commit::MAX_BATCH_BYTES / 2
    {
        return Err(StoreError::InvalidEvent);
    }
    let mut request = json!({
        "session_id": input.session_id.agent(), "content": input.content, "pass_env": input.pass_env,
    });
    // Added only when asked for, so older receipts keep their digest.
    if input.steer {
        request["steer"] = json!({ "turn": input.turn });
    }
    if !input.attach.is_empty() {
        if input.steer {
            return Err(StoreError::CannotRun(
                "files go with a message of their own, not with guidance for a running turn",
            ));
        }
        request["attach"] = json!(input.attach);
    }
    match about {
        // The words are in it already.
        About::Same | About::Named(_) => {}
        About::Nothing => request["about"] = json!("nothing"),
        About::Project(id) => request["about"] = json!(id),
        About::Goal(id) => request["about"] = json!(id),
        About::Turn(id) => request["about"] = json!(id),
    }
    let digest = canonical_content_sha256(&request)?;
    if let Some(json) =
        session::prior_receipt(tx, &caller, &input.idempotency_key, METHOD, &digest)?
    {
        let receipt: Value = serde_json::from_str(&json).map_err(|_| StoreError::Reconcile)?;
        let item = receipt["queue_item_id"].as_str().map(str::parse);
        return entry(tx, item.and_then(|v| v.ok()).ok_or(StoreError::Reconcile)?);
    }
    let agent = input.session_id.agent().to_string();
    check_open(tx, &agent)?;
    let running = running(tx, &agent)?;
    // It was meant for another turn, and possibly for another Task.
    if (input.turn).is_some_and(|turn| running != Some(turn.to_string())) {
        return Err(OVER);
    }
    // Guidance goes to the running turn, whatever waits behind that. That turn never gets to know of
    // another project.
    let steer = input.steer;
    if steer && running.is_none() {
        return Err(OVER);
    }
    let now = match running.as_deref().filter(|_| steer) {
        Some(turn) => scope::of_turn(tx, turn)?,
        None => None,
    };
    let within = scope::asked(tx, &agent, about, now.as_deref())?;
    if steer && now != within {
        return Err(StoreError::CannotRun(
            "the running turn is about something else and never gets to know of this; send it as a message of its own",
        ));
    }
    let held = !steer && held(tx, input.session_id.agent())?;
    // What a person says goes before what Sei has to say. That keeps its own order: two inputs in
    // one place would each wait for the other.
    tx.execute(
        "UPDATE agent_queue_items SET position=position+2
           +(SELECT max(position) FROM agent_queue_items WHERE agent_id=?1)
           -(SELECT min(position) FROM agent_queue_items WHERE agent_id=?1 AND origin_host=1 AND status='pending')
         WHERE agent_id=?1 AND origin_host=1 AND status='pending'",
        [&agent],
    )?;
    let from = match input.origin {
        InputOrigin::Device(id) => Some(id),
        _ => None,
    };
    let files = attachments::chosen(tx, from, &input.attach)?;
    let id: QueueItemId = new_id("que_");
    let (device, uid) = match input.origin {
        InputOrigin::Device(id) => (Some(id.to_string()), None),
        InputOrigin::LocalUser(uid) => (None, Some(uid)),
        InputOrigin::Host {} | InputOrigin::Session(_) => (None, None),
    };
    tx.execute(
        &format!(
            "INSERT INTO agent_queue_items(id,agent_id,position,channel,sender_ref,origin_device_id,
               origin_local_uid,content,pass_env_json,status,urgency,target_task_id,model_config_json,attended,attachments_json,scope_json,expected_turn_id,created_at,updated_at)
             VALUES(?1,?2,(SELECT coalesce(max(position),0)+1 FROM agent_queue_items WHERE agent_id=?2 AND NOT (origin_host=1 AND status='pending')),
               'cli',?3,?4,?5,?6,?7,?8,?9,(SELECT id FROM work_items WHERE active_agent_id=?2 AND ?9='steer'),?10,?11,?12,?13,?14,{NOW},{NOW})"
        ),
        (id.to_string(), &agent, sender, device, uid, &input.content, json!(input.pass_env).to_string(),
         if held { "paused" } else { "pending" }, if steer { "steer" } else { "queued" },
         // Fixed now: a later switch is for later inputs.
         serde_json::to_string(&handoff::choice(tx, &agent)?)?,
         input.attended && uid.is_some(), attachments::stored(&files)?, within, running.filter(|_| steer)),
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

/// Sei itself has something for this agent. `sender` says what it is about.
pub(super) fn by_host(
    tx: &Transaction<'_>,
    agent: &str,
    sender: &str,
    text: &str,
    within: Option<&str>,
) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO agent_queue_items(id,agent_id,position,channel,sender_ref,origin_host,content,status,urgency,model_config_json,scope_json,created_at,updated_at)
             VALUES(?1,?2,(SELECT coalesce(max(position),0)+1 FROM agent_queue_items WHERE agent_id=?2),'cli',?3,1,?4,'pending','queued',?5,?6,{NOW},{NOW})"
        ),
        (
            new_id::<QueueItemId>("que_").to_string(),
            agent,
            sender,
            text,
            serde_json::to_string(&handoff::choice(tx, agent)?)?,
            within,
        ),
    )?;
    Ok(())
}

/// Whether the answers still need an input of their own is decided where it is accepted: a turn can
/// take them along at any time.
fn enqueue_answers(
    tx: &Transaction<'_>,
    set: EffectId,
    input: &QueueInput,
) -> Result<Option<QueueItemId>> {
    let agent = input.session_id.agent().to_string();
    let open = calls::open(tx, &agent)?;
    let Some(first) = (open.first()).filter(|one| one.set == set) else {
        return Ok(None);
    };
    if !open.iter().all(ClientCall::settled) {
        return Ok(None);
    }
    let queue = entries(tx, input.session_id.agent())?;
    // The turn that asked cannot take them.
    let turn = running(tx, &agent)?.filter(|turn| *turn != first.turn.to_string());
    let with = queue.iter().find(|one| match &turn {
        Some(turn) => {
            one.urgency == QueueItemUrgency::Queued
                && (one.physical_session_id).is_some_and(|its| its.to_string() == *turn)
        }
        None => one.status == QueueItemStatus::Pending,
    });
    match with {
        None if turn.is_none() => Ok(Some(
            enqueue(tx, input, &About::Turn(first.turn))?.queue_item_id,
        )),
        with => Ok(with.map(|one| one.queue_item_id)),
    }
}

/// The turn the Session runs now, by its vendor session.
fn running(tx: &Transaction<'_>, agent: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT p.id FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
             WHERE a.id=? AND a.status='running' AND p.status='delivering'",
            [agent],
            |r| r.get(0),
        )
        .optional()?)
}

/// A Session whose native session is lost can only go on after an explicit rebuild. A Bot just
/// goes on: its conversation is the history, whichever native session it is in.
pub(super) fn check_open(tx: &Transaction<'_>, agent: &str) -> Result<()> {
    super::seal::not_archived(tx, agent)?;
    super::forest::known(tx, agent)?;
    super::bots::listens(tx, agent)?;
    super::followup::takes_input(tx, agent)?;
    let open: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents a LEFT JOIN workspaces w ON w.id=a.workspace_id
           AND w.archived_at IS NULL AND w.deleted_at IS NULL
         WHERE a.id=? AND (a.status IN ('idle','running') AND w.id IS NOT NULL
           OR a.kind='bot' AND a.status IN ('idle','running','error')) AND a.deleted_at IS NULL)",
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

/// Whether nothing is sent until somebody lets the queue go on. A draft of guidance holds nothing.
fn held(tx: &Transaction<'_>, agent: AgentId) -> Result<bool> {
    Ok(blocked(tx, agent)?
        || exists(
            tx,
            &agent.to_string(),
            "status='paused' AND urgency='queued'",
        )?)
}

/// Refuse a turn that would go past inputs that wait. After a lost turn was reviewed, a
/// rebuilt native session may start while the rest stays paused.
pub(super) fn check_bypass(tx: &Transaction<'_>, agent: AgentId, rebuild: bool) -> Result<()> {
    if blocked(tx, agent)?
        || (!rebuild
            && exists(
                tx,
                &agent.to_string(),
                "(status='pending' OR status='paused' AND urgency='queued')",
            )?)
    {
        return Err(StoreError::QueuePaused);
    }
    Ok(())
}

/// What a lead is told. What happened is not copied into it: the Bot reads that where it is, and
/// so does not see what was erased since.
const WAKE: &str = "Sei: something came back in work that you lead, or was changed in it. Call sei_board first: `waiting` \
in it says what, and what happened there since. Then either go on with it or tell the person what \
came of it, and name what you dealt with in sei_followed_up: all else comes back to you. If all \
that came are checks and none of them needs anything, name them and say nothing. Do not repeat work \
that it shows as done.";

/// Choose the same input for preparation and dispatch. Count turns that actually started,
/// including guidance that became a separate turn, even if it was queued before the wake.
fn due_wake(db: &rusqlite::Connection, agent: &str) -> Result<Option<String>> {
    Ok(db.prepare_cached(
        "SELECT q.id FROM agent_queue_items q
         WHERE q.agent_id=?1 AND q.status='pending' AND q.origin_host=1
           AND (q.sender_ref IS NULL OR EXISTS(SELECT 1 FROM coordination_duties d WHERE d.admitted_ref=q.id))
           AND (q.created_at<=strftime('%Y-%m-%dT%H:%M:%fZ','now','-10 minutes')
             OR EXISTS(SELECT 1 FROM agent_queue_items h JOIN timeline_events e ON e.id=h.input_event_id
                       WHERE h.agent_id=?1 AND h.status='dispatched' AND h.origin_host=0 AND h.urgency='queued'
                         AND julianday(e.occurred_at)>=julianday(q.created_at)
                       LIMIT 1 OFFSET 4))
         ORDER BY q.position,q.id LIMIT 1",
    )?.query_row([agent], |r| r.get(0)).optional()?)
}

const OVER: StoreError = StoreError::CannotRun(
    "nothing was sent: that turn is over, or none runs, and guidance goes to no other; send it without `steer` to open the next one",
);

/// Queue what wakes `lead`, or find what waits there already. Not when its queue is held, or it
/// could not take it. A turn of a specialist is only about `within`.
pub(super) fn wake(
    tx: &Transaction<'_>,
    lead: &str,
    within: Option<&str>,
) -> Result<Option<String>> {
    let agent: AgentId = lead.parse().map_err(|_| StoreError::Reconcile)?;
    // A Bot that nobody chose a harness for runs on nothing.
    let choice = match check_open(tx, lead).and_then(|()| handoff::choice(tx, lead)) {
        Err(StoreError::Conflict | StoreError::CannotRun(_)) => return Ok(None),
        choice => choice?,
    };
    if held(tx, agent)? {
        return Ok(None);
    }
    let waits = tx
        .prepare_cached("SELECT id FROM agent_queue_items WHERE agent_id=? AND origin_host=1 AND status='pending' AND sender_ref IS NULL AND scope_json IS ?")?
        .query_row((lead, within), |r| r.get(0))
        .optional()?;
    if waits.is_some() {
        return Ok(waits);
    }
    let id = new_id::<QueueItemId>("que_").to_string();
    tx.execute(
        &format!(
            "INSERT INTO agent_queue_items(id,agent_id,position,channel,origin_host,content,status,urgency,model_config_json,scope_json,created_at,updated_at)
             VALUES(?1,?2,(SELECT coalesce(max(position),0)+1 FROM agent_queue_items WHERE agent_id=?2),'cli',1,?3,'pending','queued',?4,?5,{NOW},{NOW})"
        ),
        (&id, lead, WAKE, serde_json::to_string(&choice)?, within),
    )?;
    Ok(Some(id))
}

/// Take back what Sei queued for `agent`, or only what nobody waits for any more. A duty that was
/// told of by it is told of again later.
fn unwake(tx: &Transaction<'_>, agent: &str, all: bool) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE agent_queue_items AS q SET status='cancelled',content=NULL,attachments_json=NULL,updated_at={NOW}
             WHERE agent_id=?1 AND origin_host=1 AND sender_ref IS NULL AND status='pending' AND (?2 OR NOT EXISTS(
               SELECT 1 FROM coordination_duties d WHERE d.admitted_ref=q.id AND d.lead_agent_id=q.agent_id
                 AND d.status='awaiting_fulfillment' AND d.id NOT IN (SELECT id FROM held_duties)))"
        ),
        (agent, all),
    )?;
    tx.execute(
        "UPDATE coordination_duties SET admitted_ref=NULL WHERE status='awaiting_fulfillment'
         AND admitted_ref IN (SELECT id FROM agent_queue_items WHERE agent_id=? AND origin_host=1 AND status='cancelled')",
        [agent],
    )?;
    Ok(())
}

pub(super) fn pause(tx: &Transaction<'_>, agent: AgentId) -> Result<()> {
    unwake(tx, &agent.to_string(), true)?;
    tx.execute(
        &format!("UPDATE agent_queue_items SET status='paused',updated_at={NOW} WHERE agent_id=? AND status='pending'"),
        [agent.to_string()],
    )?;
    Ok(())
}

/// The turn that guidance was meant for is over. What it did not take stays as a draft.
/// Nothing sends that by itself, and nothing waits for it.
pub(super) fn release_steers(tx: &Transaction<'_>, agent: AgentId) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE agent_queue_items SET status='paused',updated_at={NOW}
             WHERE agent_id=? AND urgency='steer' AND status='pending'"
        ),
        [agent.to_string()],
    )?;
    Ok(())
}

/// Send guidance that its turn did not take as a message of its own, because a person says so.
fn send_draft(tx: &Transaction<'_>, item: QueueItemId) -> Result<QueueEntry> {
    let found = entry(tx, item)?;
    let agent = found.session_id.agent();
    // Asked for again.
    if found.urgency == QueueItemUrgency::Queued && found.status == QueueItemStatus::Pending {
        return Ok(found);
    }
    let unsent =
        found.status == QueueItemStatus::Paused || found.steer == Some(SteerState::NotTaken);
    if found.urgency != QueueItemUrgency::Steer || !unsent {
        return Err(StoreError::Conflict);
    }
    check_open(tx, &agent.to_string())?;
    let status = if held(tx, agent)? {
        "paused"
    } else {
        "pending"
    };
    let changed = tx.execute(
        &format!(
            "UPDATE agent_queue_items SET status=?2,urgency='queued',expected_turn_id=NULL,target_task_id=NULL,updated_at={NOW},
               content=coalesce(content,(SELECT e.payload_json->>'$.text' FROM timeline_events e WHERE e.id=input_event_id AND e.codec=0)),
               input_event_id=NULL,model_config_json=?4,
               position=(SELECT max(position)+1 FROM agent_queue_items WHERE agent_id=?3)
             WHERE id=?1 AND (content IS NOT NULL
               OR EXISTS(SELECT 1 FROM timeline_events e WHERE e.id=input_event_id AND e.codec=0 AND e.payload_json->>'$.text'<>''))"
        ),
        (
            item.to_string(),
            status,
            agent.to_string(),
            serde_json::to_string(&handoff::choice(tx, &agent.to_string())?)?,
        ),
    )?;
    if changed != 1 {
        return Err(StoreError::Conflict);
    }
    entry(tx, item)
}

/// The running turn's ID on facts the host states: a queued turn has the host's own.
fn host_turn(tx: &Transaction<'_>, physical: PhysicalSessionId) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT turn_id FROM timeline_events
             WHERE physical_session_id=? AND kind='execution.observed' AND schema_version=3",
            [physical.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

fn host_event(
    physical: PhysicalSessionId,
    turn_id: Option<String>,
    cause: Option<EventId>,
    actor_kind: ActorKind,
    content: EventContent,
) -> NewEvent {
    NewEvent {
        id: new_id("evt_"),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id,
        causation_event_id: cause,
        trace_id: None,
        physical_session_id: Some(physical),
        raw_event_id: None,
        actor_kind,
        is_state_block: false,
        content,
        occurred_at: jiff::Timestamp::now().to_string(),
    }
}

fn steer(
    tx: &Transaction<'_>,
    item: QueueItemId,
    turn: Option<PhysicalSessionId>,
) -> Result<QueueEntry> {
    let found = entry(tx, item)?;
    let agent = found.session_id.agent().to_string();
    let running = running(tx, &agent)?.ok_or(StoreError::Fenced)?;
    if turn.is_some_and(|turn| turn.to_string() != *running) {
        return Err(StoreError::Fenced);
    }
    // Asked for again: it waits for this turn already, or went to it.
    if found.urgency == QueueItemUrgency::Steer
        && (found.status == QueueItemStatus::Pending
            || found.physical_session_id.map(|id| id.to_string()).as_ref() == Some(&running))
    {
        return Ok(found);
    }
    let changed = tx.execute(
        &format!(
            "UPDATE agent_queue_items SET urgency='steer',status='pending',expected_turn_id=?3,updated_at={NOW},
               target_task_id=(SELECT id FROM work_items WHERE active_agent_id=?2)
             WHERE id=?1 AND (status='pending' AND urgency='queued' OR status='paused' AND urgency='steer') AND input_event_id IS NULL AND origin_host=0
               AND scope_json IS (SELECT scope_json FROM physical_sessions WHERE id=?3)
               AND (model_config_json IS NULL OR EXISTS(SELECT 1 FROM physical_sessions p WHERE p.id=?3
                 AND p.provider=json_extract(model_config_json,'$.provider')
                 AND (json_extract(model_config_json,'$.model') IS NULL OR p.model=json_extract(model_config_json,'$.model'))))
               AND attachments_json IS NULL AND provider_switch_json IS NULL AND (target_task_id IS NULL
                 OR target_task_id=(SELECT id FROM work_items WHERE active_agent_id=?2))"
        ),
        (item.to_string(), &agent, &running),
    )?;
    if changed != 1 {
        return Err(StoreError::Conflict);
    }
    entry(tx, item)
}

fn take_steer(
    tx: &Transaction<'_>,
    agent: AgentId,
    physical: PhysicalSessionId,
) -> Result<Option<Steer>> {
    type Row = (String, String, Option<String>, Option<u32>);
    session::fenced(tx, physical, agent)?;
    // A Worker asks only when it has told what became of the last one. If nothing is known of
    // one, the answer that held it never arrived.
    let unanswered: Option<(String, String)> = tx
        .query_row(
            "SELECT q.id,json_extract(e.payload_json,'$.text') FROM agent_queue_items q
             JOIN timeline_events e ON e.id=q.input_event_id
             WHERE q.agent_id=? AND q.urgency='steer' AND q.status='dispatched' AND e.physical_session_id=? AND e.codec=0
               AND NOT EXISTS(SELECT 1 FROM timeline_events f WHERE f.causation_event_id=e.id)
             ORDER BY e.seq LIMIT 1",
            (agent.to_string(), physical.to_string()),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((id, content)) = unanswered {
        return Ok(Some(Steer {
            queue_item_id: id.parse().map_err(|_| StoreError::Reconcile)?,
            content,
            expected_end_seq: session::head(tx, agent)?.stream_seq,
        }));
    }
    loop {
        // An open approval is answered by its own reply only, so guidance waits behind it.
        let next: Option<Row> = tx
            .query_row(
                "SELECT q.id,q.content,q.origin_device_id,q.origin_local_uid FROM agent_queue_items q
                 JOIN space_state s ON s.singleton=1 AND s.estop_at IS NULL AND s.transfer_state='normal'
                 WHERE q.agent_id=?1 AND q.status='pending' AND q.urgency='steer' AND q.expected_turn_id=?2 AND q.content IS NOT NULL
                   AND q.target_task_id IS (SELECT id FROM work_items WHERE active_agent_id=?1)
                   AND NOT EXISTS (SELECT 1 FROM gates g WHERE g.status='pending' AND coalesce(g.payload_json->'$.conflict',g.payload_json->'$.stuck',g.payload_json->'$.look',g.payload_json->'$.plan',g.payload_json->'$.duty_id') IS NULL
                     AND (g.agent_id=q.agent_id OR g.work_item_id=q.target_task_id))
                   AND NOT EXISTS (SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND state='pending')
                 ORDER BY q.position,q.id LIMIT 1",
                (agent.to_string(), physical.to_string()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, content, device, uid)) = next else {
            return Ok(None);
        };
        match origin(device, uid, false, None)
            .and_then(|origin| authorization::input_origin(tx, agent, origin))
        {
            Ok(_) => {}
            Err(StoreError::Forbidden | StoreError::Revoked) => {
                tx.execute(
                    &format!(
                        "UPDATE agent_queue_items SET status='paused',updated_at={NOW} WHERE id=?"
                    ),
                    [id],
                )?;
                continue;
            }
            Err(e) => return Err(e),
        }
        let said = EventContent::User(Sourced {
            provenance: None,
            content: Message {
                text: content.clone(),
                content_blocks: vec![],
            },
        });
        let input = host_event(
            physical,
            host_turn(tx, physical)?,
            None,
            ActorKind::User,
            said,
        );
        // Committed before it is handed out: after a crash it counts as sent, never sent again.
        tx.execute(
            &format!("UPDATE agent_queue_items SET status='dispatched',input_event_id=?,content=NULL,updated_at={NOW} WHERE id=?"),
            (input.id.to_string(), &id),
        )?;
        let at = session::head(tx, agent)?;
        session::append(tx, at, vec![input])?;
        return Ok(Some(Steer {
            queue_item_id: id.parse().map_err(|_| StoreError::Reconcile)?,
            content,
            expected_end_seq: at.stream_seq + 1,
        }));
    }
}

fn note_steer(
    tx: &Transaction<'_>,
    agent: AgentId,
    physical: PhysicalSessionId,
    item: QueueItemId,
    state: SteerState,
    reason: String,
) -> Result<i64> {
    session::fenced(tx, physical, agent)?;
    let (input, segment, seq): (String, i64, i64) = tx
        .query_row(
            "SELECT e.id,e.segment_id,e.stream_seq FROM agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id
             WHERE q.id=? AND q.agent_id=? AND q.urgency='steer' AND q.status='dispatched' AND e.physical_session_id=?",
            (item.to_string(), agent.to_string(), physical.to_string()),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    let content = match state {
        SteerState::Read => {
            serde_json::from_value(json!({ "kind": "native.confirmed", "payload_json": {
            "evidence": "history_readback",
            "ranges": [{ "segment_id": segment, "from_stream_seq": seq, "to_stream_seq": seq,
                         "mode": "native" }] } }))?
        }
        _ => EventContent::ExecutionObserved(
            Observation {
                subject: Subject::Turn,
                phase: match state {
                    SteerState::HandedOver => Phase::Progress,
                    SteerState::NotTaken => Phase::Settled,
                    _ => Phase::ObservationLost,
                },
                capture: Capture {
                    source: Source::Harness,
                    completeness: Completeness::Complete,
                    losses: Vec::new(),
                },
                outcome: match state {
                    SteerState::HandedOver => None,
                    SteerState::NotTaken => Some(Outcome::NotRun),
                    _ => Some(Outcome::Unknown),
                },
                reason: Some(reason),
                content_blocks: Vec::new(),
            }
            .try_into()
            .map_err(|_| StoreError::InvalidEvent)?,
        ),
    };
    let at = session::head(tx, agent)?;
    let phase = match state {
        SteerState::Read => None,
        SteerState::HandedOver => Some("progress"),
        SteerState::NotTaken => Some("settled"),
        _ => Some("observation_lost"),
    };
    // Said again because the answer never arrived.
    let noted: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM timeline_events WHERE causation_event_id=? AND actor_kind='system'
           AND codec=0 AND json_extract(payload_json,'$.phase') IS ?)",
        (&input, phase),
        |r| r.get(0),
    )?;
    if noted {
        return Ok(at.stream_seq);
    }
    let fact = host_event(
        physical,
        host_turn(tx, physical)?,
        input.parse().ok(),
        ActorKind::System,
        content,
    );
    session::append(tx, at, vec![fact])?;
    Ok(at.stream_seq + 1)
}

/// Fill in what became of guidance that was sent, from the facts about it.
fn steered(tx: &rusqlite::Connection, input: &str, entry: &mut QueueEntry) -> Result<()> {
    let (physical, segment, seq, over): (String, i64, i64, bool) = tx.query_row(
        "SELECT p.id,e.segment_id,e.stream_seq,p.status<>'delivering' FROM timeline_events e
         JOIN physical_sessions p ON p.id=e.physical_session_id WHERE e.id=?",
        [input],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    entry.physical_session_id = physical.parse().ok();
    let mut facts = tx.prepare_cached(
        "SELECT stream_seq,kind,payload_json FROM timeline_events
         WHERE segment_id=? AND stream_seq>? AND causation_event_id=? AND actor_kind='system' AND codec=0
         ORDER BY stream_seq",
    )?;
    let mut read = None;
    for fact in facts.query_map((segment, seq, input), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })? {
        let (at, kind, payload) = fact?;
        let payload: Value = serde_json::from_str(&payload)?;
        let state = match (kind.as_str(), payload["phase"].as_str()) {
            ("native.confirmed", _) => {
                read.get_or_insert(at);
                SteerState::Read
            }
            (_, Some("progress")) => SteerState::HandedOver,
            (_, Some("settled")) => SteerState::NotTaken,
            _ => SteerState::Unknown,
        };
        if entry.steer.is_none_or(|known| known < state) {
            entry.steer = Some(state);
            entry.reason = payload["reason"].as_str().map(str::to_owned);
        }
    }
    entry.confirmed = read.is_some();
    if entry.steer.is_none() && over {
        entry.steer = Some(SteerState::Unknown);
    }
    let Some(read) = read else { return Ok(()) };
    entry.next = tx
        .query_row(
            "SELECT kind,payload_json FROM timeline_events WHERE segment_id=? AND stream_seq>? AND physical_session_id=?
               AND kind IN ('tool.call','message.assistant') AND codec=0 ORDER BY stream_seq LIMIT 1",
            (segment, read, &physical),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
        .map(|(kind, payload)| session::did(&kind, &payload))
        .transpose()?;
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
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = tx
        .query_row(
            "SELECT agent_id,position,status,content,input_event_id,pass_env_json,urgency,target_task_id,model_config_json,scope_json FROM agent_queue_items WHERE id=?",
            [item.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)),
        )
        .optional()?;
    let (agent, position, status, content, input, env, urgency, task, choice, within) =
        row.ok_or(StoreError::Conflict)?;
    let status: QueueItemStatus = serde_json::from_value(json!(status))?;
    let mut entry = QueueEntry {
        attachments: attachments::of_input(tx, &item.to_string())?,
        queue_item_id: item,
        session_id: session::of(&agent)?,
        position,
        status,
        choice: choice.map(|c| serde_json::from_str(&c)).transpose()?,
        content,
        pass_env: env.map_or(Ok(Vec::new()), |env| serde_json::from_str(&env))?,
        input_event_id: input.as_deref().and_then(|id| id.parse().ok()),
        physical_session_id: None,
        confirmed: false,
        outcome: None,
        reason: None,
        needs_review: false,
        urgency: serde_json::from_value(json!(urgency))?,
        target_task_id: task.as_deref().and_then(|id| id.parse().ok()),
        steer: None,
        next: None,
        projects: scope::read(within.as_deref())?,
    };
    let Some(input) = input else {
        return Ok(entry);
    };
    if entry.urgency == QueueItemUrgency::Steer {
        steered(tx, &input, &mut entry)?;
        return Ok(entry);
    }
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
    // Guidance shows until the next turn starts, so one that was not taken can be seen.
    let mut query = tx.prepare_cached(
        "SELECT q.id FROM agent_queue_items q LEFT JOIN timeline_events e ON e.id=q.input_event_id
         WHERE q.agent_id=?1 AND (q.status IN ('pending','paused') OR q.id=(
           SELECT d.id FROM agent_queue_items d JOIN timeline_events i ON i.id=d.input_event_id
           WHERE d.agent_id=?1 AND d.status='dispatched' AND d.urgency='queued' ORDER BY i.seq DESC LIMIT 1)
           OR (q.status='dispatched' AND q.urgency='steer' AND e.physical_session_id=(
             SELECT active_physical_session_id FROM agents WHERE id=?1)))
         ORDER BY e.seq IS NULL, q.id IS NOT ?2, q.position, q.id",
    )?;
    let agent = agent.to_string();
    let ids: Vec<String> = query
        .query_map((&agent, due_wake(tx, &agent)?), |r| r.get(0))?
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
            "UPDATE agent_queue_items SET status='recalled',content=NULL,attachments_json=NULL,updated_at={NOW}
             WHERE id=? AND status IN ('pending','paused') AND input_event_id IS NULL AND (origin_host=0 OR sender_ref IS NOT NULL)"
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
    let agent = entry(tx, item)?.session_id.agent();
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
        &format!("UPDATE agent_queue_items SET status='pending',updated_at={NOW} WHERE agent_id=? AND status='paused' AND urgency='queued'"),
        [agent.to_string()],
    )?;
    entries(tx, agent)
}

fn review(tx: &Transaction<'_>, item: QueueItemId) -> Result<QueueEntry> {
    let found = entry(tx, item)?;
    let (Some(input), true) = (found.input_event_id, found.needs_review) else {
        return Err(StoreError::Conflict);
    };
    if !blocked(tx, found.session_id.agent())? {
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
    session::append(tx, session::head(tx, found.session_id.agent())?, vec![fact])?;
    entry(tx, item)
}

/// Who queued it, if that is on record; nothing else is ever sent.
pub(super) fn origin(
    device: Option<String>,
    uid: Option<u32>,
    host: bool,
    sender: Option<&str>,
) -> Result<InputOrigin> {
    match (device, uid, host) {
        (Some(id), None, false) => id.parse().ok().map(InputOrigin::Device),
        (None, Some(uid), false) => Some(InputOrigin::LocalUser(uid)),
        (None, None, true) => match sender {
            Some(scope::GO | super::talk::WAKES) => Some(InputOrigin::Host {}),
            Some(sender) => super::links::origin(sender),
            None => Some(InputOrigin::Host {}),
        },
        _ => None,
    }
    .ok_or(StoreError::Forbidden)
}

fn dispatch(tx: &Transaction<'_>, item: QueueItemId) -> Result<Option<(DelegatedSession, String)>> {
    type Head = (String, Option<String>, Option<u32>, bool, Option<String>);
    let queued = entry(tx, item)?;
    let agent = queued.session_id.agent();
    unwake(tx, &agent.to_string(), false)?;
    // The final dispatch check also enforces physical queue order. Move only the due input
    // under this transaction, after any concurrent enqueue, reorder or steer conversion.
    if let Some(wake) = due_wake(tx, &agent.to_string())? {
        tx.execute(
            "WITH head AS (SELECT min(position) AS pos FROM agent_queue_items WHERE agent_id=?1 AND status='pending')
             UPDATE agent_queue_items SET position=(SELECT pos-1 FROM head)
             WHERE id=?2 AND position>(SELECT pos FROM head)",
            (agent.to_string(), wake),
        )?;
    }
    let head: Option<Head> = tx
        .query_row(
            "SELECT id,origin_device_id,origin_local_uid,origin_host,sender_ref FROM agent_queue_items
             WHERE agent_id=? AND status='pending' ORDER BY position,id LIMIT 1",
            [agent.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((_, device, uid, host, sender)) = head.filter(|(id, ..)| *id == item.to_string())
    else {
        return Ok(None);
    };
    let allowed = origin(device, uid, host, sender.as_deref()).and_then(|origin| {
        authorization::input_origin(tx, agent, origin)?;
        Ok(origin)
    });
    let from = match allowed {
        Ok(InputOrigin::Device(id)) => Some(id),
        _ => None,
    };
    let allowed = match allowed.is_ok() && !attachments::still(tx, from, &item.to_string())? {
        true => Err(StoreError::Forbidden),
        false => allowed,
    };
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
    // The Bot may not know of that any more, or the Goal is over. Of what came back it is told anew.
    let within = scope::text(&queued.projects)?;
    if let Some(within) = &within
        && !scope::still(tx, &agent.to_string(), within)?
    {
        let to = if host { "cancelled" } else { "paused" };
        tx.execute(
            &format!("UPDATE agent_queue_items SET status=?2,content=iif(?2='paused',content,NULL),updated_at={NOW} WHERE id=?1"),
            (item.to_string(), to),
        )?;
        unwake(tx, &agent.to_string(), false)?;
        return Ok(None);
    }
    // It goes on waiting until the stop is released.
    match super::estop::refuse(tx, &agent.to_string()) {
        Err(StoreError::CannotRun(_)) => return Ok(None),
        stopped => stopped?,
    }
    // Between two turns of a run the Session is only idle for a moment.
    if dispatch::unresolved(tx, &agent.to_string())? || super::runs::open(tx, agent)? {
        return Ok(None);
    }
    let bot = tx
        .prepare_cached("SELECT 1 FROM agents WHERE id=? AND kind='bot'")?
        .exists([agent.to_string()])?;
    let rebuild = (!bot).then_some(false);
    let opened = session::reopen(
        tx,
        agent,
        queued.choice.as_ref(),
        rebuild,
        within.as_deref(),
    );
    let mut session = match opened {
        // No machine can take it at the moment. It waits for one.
        Err(StoreError::Conflict | StoreError::CannotRun(_)) => return Ok(None),
        // Somebody else took the Session over since: it waits until that is settled.
        Err(StoreError::NotHeld) => {
            pause(tx, agent)?;
            return Ok(None);
        }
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
    pub(super) async fn queued<T: Send + 'static>(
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
        self.queued(move |tx| enqueue(tx, &input, &About::Same))
            .await
    }

    async fn enqueue_answers(
        &self,
        set: EffectId,
        input: &QueueInput,
    ) -> StoreResult<Option<QueueItemId>> {
        let input = input.clone();
        self.queued(move |tx| enqueue_answers(tx, set, &input))
            .await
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

    async fn queued_as(&self, key: &str) -> StoreResult<Option<QueueItemId>> {
        let (pool, key) = (self.clone(), key.to_owned());
        let find = move |db: &rusqlite::Connection| {
            let mut found = db.prepare_cached(
                "SELECT response_json->>'$.queue_item_id' FROM rpc_idempotency_receipts
                 WHERE kind='rpc' AND method=? AND idempotency_key=? AND response_json IS NOT NULL",
            )?;
            let found: Option<String> = found.query_row([METHOD, &key], |r| r.get(0)).optional()?;
            Ok(found.and_then(|id| id.parse().ok()))
        };
        blocking::unblock(move || pool.read(find))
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

    async fn pause_queue(
        &self,
        session: AgentId,
        turn: Option<PhysicalSessionId>,
    ) -> StoreResult<Option<PhysicalSessionId>> {
        self.queued(move |tx| {
            let running = running(tx, &session.to_string())?
                .map(|id| id.parse().map_err(|_| StoreError::Reconcile))
                .transpose()?;
            if turn.is_none() || turn == running {
                pause(tx, session)?;
            }
            Ok(running)
        })
        .await
    }

    async fn dispatch(&self, item: QueueItemId) -> StoreResult<Option<(DelegatedSession, String)>> {
        self.queued(move |tx| dispatch(tx, item)).await
    }

    async fn steer(
        &self,
        item: QueueItemId,
        turn: Option<PhysicalSessionId>,
    ) -> StoreResult<QueueEntry> {
        self.queued(move |tx| steer(tx, item, turn)).await
    }

    async fn send_draft(&self, item: QueueItemId) -> StoreResult<QueueEntry> {
        self.queued(move |tx| send_draft(tx, item)).await
    }

    async fn take_steer(&self, turn: &DelegatedSession) -> StoreResult<Option<Steer>> {
        let (agent, physical) = (turn.session_id.agent(), turn.physical_session_id);
        self.queued(move |tx| take_steer(tx, agent, physical)).await
    }

    async fn note_steer(
        &self,
        turn: &DelegatedSession,
        item: QueueItemId,
        state: SteerState,
        reason: String,
    ) -> StoreResult<i64> {
        let (agent, physical) = (turn.session_id.agent(), turn.physical_session_id);
        self.queued(move |tx| note_steer(tx, agent, physical, item, state, reason))
            .await
    }

    async fn progress(&self, session: AgentId) -> StoreResult<Option<TurnProgress>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| session::progress(db, session)))
            .await
            .map_err(Into::into)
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
