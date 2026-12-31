//! Sessions a project's coordinator delegates a turn to.
use super::{
    Result, StoreError, StorePool, attachments, authorization, duties, estop, forest, gates,
    group_commit, handoff, hosts,
    project::{NOW, new_id},
    seal, steps,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    event::{
        Capture, Completeness, EventContent, Message, Observation, Outcome, Phase, Source, Subject,
    },
    id::{AgentId, EventId, PhysicalSessionId, SessionId, WorkspaceId},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, DiaryChannel, GrantTarget, Permission, TrustRole},
    store::{
        Attachment, Cause, Choice, CommitReceipt, DelegatedSession, ExpectedHead, Handover,
        HandoverState, Made, MadeAt, NewEvent, NextStep, Opened, RunState, SessionDelegation,
        SessionResumption, SessionStore, SessionSummary, StorageWrite, StoreCaller, StoreResult,
        ToolProgress, TurnProgress, TurnSettlement,
    },
    transcript::Sourced,
};
use serde_json::json;

const METHOD: &str = "session.exec";
const RESUME: &str = "session.resume";
const SWITCH: &str = "session.switch";

pub(super) fn caller_key(tx: &Transaction<'_>, caller: &StoreCaller) -> Result<String> {
    Ok(match caller {
        StoreCaller::Host => "host".to_owned(),
        StoreCaller::Local { .. } => return Err(StoreError::Forbidden),
        StoreCaller::Device { id, member_id } => {
            let auth = authorization::device_authority(tx, *id, member_id)?;
            auth.require(Permission::WorkspaceManage, GrantTarget::Space(auth.space))?;
            id.to_string()
        }
    })
}

/// The original turn for a key seen before, which is never run or sent again.
fn replayed(
    tx: &Transaction<'_>,
    caller_key: &str,
    key: &str,
    method: &str,
    digest: &str,
) -> Result<Option<DelegatedSession>> {
    let Some(json) = prior_receipt(tx, caller_key, key, method, digest)? else {
        return Ok(None);
    };
    let mut original: DelegatedSession =
        serde_json::from_str(&json).map_err(|_| StoreError::Reconcile)?;
    original.fresh = false;
    original.status = tx.query_row(
        "SELECT status FROM agents WHERE id=?",
        [original.session_id.agent().to_string()],
        |r| r.get(0),
    )?;
    Ok(Some(original))
}

/// The response stored for a key that is still remembered.
pub(super) fn prior_receipt(
    db: &Connection,
    caller_key: &str,
    key: &str,
    method: &str,
    digest: &str,
) -> Result<Option<String>> {
    let prior: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT method,payload_sha256,response_json FROM rpc_idempotency_receipts
             WHERE kind='rpc' AND caller_key=? AND idempotency_key=? AND julianday(expires_at)>julianday('now')",
            (caller_key, key),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((stored, hash, json)) = prior else {
        return Ok(None);
    };
    if stored != method || hash != digest {
        return Err(StoreError::KeyConflict);
    }
    json.map(Some).ok_or(StoreError::Reconcile)
}

pub(super) fn receipt(
    tx: &Transaction<'_>,
    caller_key: &str,
    key: &str,
    method: &str,
    digest: &str,
    response: &impl serde::Serialize,
) -> Result<()> {
    tx.execute(
        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
         VALUES('rpc',?,?,?,?,'completed',?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'))
         ON CONFLICT(kind,caller_key,idempotency_key) DO UPDATE SET method=excluded.method,
           payload_sha256=excluded.payload_sha256,response_json=excluded.response_json,expires_at=excluded.expires_at",
        (caller_key, key, method, digest, serde_json::to_string(response)?),
    )?;
    Ok(())
}

/// The turn's input, committed once with the vendor session that will receive it.
pub(super) fn prompt(
    tx: &Transaction<'_>,
    agent: AgentId,
    physical: PhysicalSessionId,
    text: &str,
    files: &[Attachment],
    author: ActorKind,
) -> Result<EventId> {
    let event = NewEvent {
        id: new_id("evt_"),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: None,
        causation_event_id: None,
        trace_id: None,
        physical_session_id: Some(physical),
        raw_event_id: None,
        actor_kind: author,
        is_state_block: false,
        content: EventContent::User(Sourced {
            provenance: None,
            content: Message {
                text: text.to_owned(),
                content_blocks: attachments::blocks(files),
            },
        }),
        occurred_at: jiff::Timestamp::now().to_string(),
    };
    let id = event.id;
    append(tx, head(tx, agent)?, vec![event])?;
    Ok(id)
}

fn delegate(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &SessionDelegation,
) -> Result<DelegatedSession> {
    let caller_key = caller_key(tx, caller)?;
    if req.idempotency_key.trim().is_empty()
        || req.title.trim().is_empty()
        || req.provider.is_empty()
        || req.prompt.trim().is_empty()
    {
        return Err(StoreError::InvalidEvent);
    }
    let mut request = json!({
        "workspace_id": req.workspace_id, "title": req.title, "provider": req.provider,
        "prompt": req.prompt,
    });
    // Added only when asked for, so receipts written without a check keep their digest.
    if let Some(verify) = &req.verify {
        request["verify"] = verify.clone();
    }
    if !req.attach.is_empty() {
        request["attach"] = json!(req.attach);
    }
    if let Some(model) = &req.model {
        request["model"] = json!(model);
    }
    if let Some(effort) = &req.effort {
        request["effort"] = json!(effort);
    }
    let digest = canonical_content_sha256(&request)?;
    if let Some(original) = replayed(tx, &caller_key, &req.idempotency_key, METHOD, &digest)? {
        return Ok(original);
    }
    let choice = Choice {
        provider: req.provider.clone(),
        model: req.model.clone(),
        effort: req.effort.clone(),
    };
    let mut delegated = create(tx, req.workspace_id, &req.title, &choice, None, None, None)?;
    let physical = delegated.physical_session_id;
    let input = prompt(
        tx,
        delegated.session_id.agent(),
        physical,
        &req.prompt,
        &attachments::chosen(tx, None, &req.attach)?,
        ActorKind::User,
    )?;
    delegated.prompt_event_id = Some(input);
    receipt(
        tx,
        &caller_key,
        &req.idempotency_key,
        METHOD,
        &digest,
        &delegated,
    )?;
    Ok(delegated)
}

/// A new Session of the workspace's project, with its first turn open and no input yet. `task` is what
/// it is made for, and the batch that this went out in.
pub(super) fn create(
    tx: &Transaction<'_>,
    workspace: WorkspaceId,
    title: &str,
    choice: &Choice,
    goal: Option<&str>,
    lead: Option<&str>,
    task: Option<(&str, Option<&str>)>,
) -> Result<DelegatedSession> {
    estop::refuse_new(tx, goal)?;
    // The workspace must be live and its project active. The Bot in charge of the Task delegates,
    // and else the project's coordinator.
    let (project, coordinator): (String, String) = tx
        .query_row(
            "SELECT w.project_id, coalesce(?2,a.id)
             FROM workspaces w JOIN projects p ON p.id=w.project_id AND p.deleted_at IS NULL
             JOIN agents a ON a.project_id=p.id AND a.bot_role='project_coordinator'
             WHERE w.id=?1 AND w.archived_at IS NULL AND w.deleted_at IS NULL",
            (workspace.to_string(), lead),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    estop::refuse_in(tx, &project)?;
    let host = hosts::place(tx, Some(&workspace.to_string()), &choice.provider)?;
    let place = match task {
        Some((task, batch)) => forest::of_task(tx, task, batch, &coordinator)?,
        None => forest::new(tx, &coordinator, json!({}))?,
    };
    let session: AgentId = new_id("agt_");
    let physical: PhysicalSessionId = new_id("psn_");
    let segment: i64 = tx.query_row(
        &format!("INSERT INTO segments(segment_uuid,created_at) VALUES(lower(hex(randomblob(16))),{NOW}) RETURNING segment_id"),
        [],
        |r| r.get(0),
    )?;
    tx.execute("INSERT INTO segment_paths VALUES(?1,?1,NULL)", [segment])?;
    tx.execute(
        &format!("INSERT INTO agents(id,kind,workspace_id,project_id,head_segment_id,parent_agent_id,title,status,active_physical_session_id,model_config_json,goal_id,
           origin_event_id,origin_seq,origin_ordinal,created_at,updated_at)
         VALUES(?,'session',?,?,?,?,?,'running',?,?,?,?,?,?,{NOW},{NOW})"),
        (session.to_string(), workspace.to_string(), &project, segment, &place.parent, title.trim(), physical.to_string(),
         serde_json::to_string(choice)?, goal, &place.event, place.seq, place.ordinal),
    )?;
    tx.execute(
        &format!("INSERT INTO physical_sessions(id,agent_id,ordinal,provider,model,host_id,status,created_at,updated_at)
         VALUES(?,?,1,?,?,?,'delivering',{NOW},{NOW})"),
        (physical.to_string(), session.to_string(), &choice.provider, &choice.model, host),
    )?;
    Ok(DelegatedSession {
        session_id: session.into(),
        physical_session_id: physical,
        coordinator_id: coordinator.parse().map_err(|_| StoreError::Reconcile)?,
        workspace_id: Some(workspace),
        fresh: true,
        status: "running".into(),
        prompt_event_id: None,
        resume_native_session_id: None,
        last_turn_id: None,
        model: choice.model.clone(),
        returning_to: None,
        previous: None,
        previous_choice: None,
    })
}

fn resume(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &SessionResumption,
) -> Result<DelegatedSession> {
    let caller_key = caller_key(tx, caller)?;
    if req.idempotency_key.trim().is_empty()
        || req.provider.is_empty()
        || req.prompt.as_deref().is_some_and(|p| p.trim().is_empty())
    {
        return Err(StoreError::InvalidEvent);
    }
    let mut request = json!({
        "session_id": req.session_id.agent(), "provider": req.provider, "prompt": req.prompt,
    });
    // Added only when asked for, so older receipts keep their digest.
    if req.rebuild {
        request["rebuild"] = json!(true);
    }
    if !req.attach.is_empty() {
        request["attach"] = json!(req.attach);
    }
    if let Some(model) = &req.model {
        request["model"] = json!(model);
    }
    if let Some(effort) = &req.effort {
        request["effort"] = json!(effort);
    }
    if req.switch {
        request["switch"] = json!(true);
    }
    let digest = canonical_content_sha256(&request)?;
    if let Some(original) = replayed(tx, &caller_key, &req.idempotency_key, RESUME, &digest)? {
        return Ok(original);
    }
    seal::not_archived(tx, &req.session_id.agent().to_string())?;
    if req.author == ActorKind::User {
        if super::runs::open(tx, req.session_id.agent())? {
            return Err(StoreError::Conflict);
        }
        super::queue::check_bypass(tx, req.session_id.agent(), req.rebuild)?;
    }
    let choice = Choice {
        provider: req.provider.clone(),
        model: req.model.clone(),
        effort: req.effort.clone(),
    };
    super::followup::takes_input(tx, &req.session_id.agent().to_string())?;
    let before = handoff::choice(tx, &req.session_id.agent().to_string())?;
    let within = super::scope::next(tx, &req.session_id.agent().to_string())?;
    let mut resumed = reopen(
        tx,
        req.session_id.agent(),
        Some(&choice),
        Some(req.rebuild),
        within.as_deref(),
    )?;
    if req.switch && before != choice {
        choose(tx, req.session_id.agent(), &choice)?;
        resumed.previous_choice = Some(before);
    }
    if let Some(text) = &req.prompt {
        let physical = resumed.physical_session_id;
        let files = attachments::chosen(tx, None, &req.attach)?;
        resumed.prompt_event_id = Some(prompt(
            tx,
            req.session_id.agent(),
            physical,
            text,
            &files,
            req.author,
        )?);
    }
    receipt(
        tx,
        &caller_key,
        &req.idempotency_key,
        RESUME,
        &digest,
        &resumed,
    )?;
    Ok(resumed)
}

/// What the next inputs run on, as a person says. The turn that runs and inputs that wait keep their
/// own. Whoever is in charge of the Task stays that, but leaves this as it is from now on.
fn choose(tx: &Transaction<'_>, session: AgentId, choice: &Choice) -> Result<()> {
    let id = session.to_string();
    seal::not_archived(tx, &id)?;
    if handoff::choice(tx, &id)? == *choice {
        return Ok(());
    }
    let held: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_items WHERE (active_agent_id=?1 OR (bound_agent_id=?1 AND lifecycle='open'))
           AND held_by_member_id<>?2)",
        (&id, handoff::LOCAL_OWNER),
        |r| r.get(0),
    )?;
    if held {
        return Err(StoreError::NotHeld);
    }
    tx.execute(
        "UPDATE work_items SET way_json=json_set(coalesce(way_json,'{}'),'$.fixed',json('true'))
         WHERE bound_agent_id=? AND lifecycle IN ('open','completing')",
        [&id],
    )?;
    moved(tx, &id, choice)
}

/// Its next input runs on this. The caller made sure that this is not somebody else's to say.
pub(super) fn moved(tx: &Transaction<'_>, id: &str, choice: &Choice) -> Result<()> {
    tx.execute(
        &format!("UPDATE agents SET model_config_json=?,updated_at={NOW} WHERE id=?"),
        (serde_json::to_string(choice)?, id),
    )?;
    Ok(())
}

impl StorePool {
    /// Whether this request of the host chose already. What was done because of it is not done again.
    pub async fn chose(&self, key: &str) -> StoreResult<bool> {
        let (pool, key) = (self.clone(), key.to_owned());
        let of = "SELECT 1 FROM rpc_idempotency_receipts
                  WHERE kind='rpc' AND method=? AND idempotency_key=? AND julianday(expires_at)>julianday('now')";
        blocking::unblock(move || {
            pool.read(|db| Ok(db.prepare_cached(of)?.exists((SWITCH, &key))?))
        })
        .await
        .map_err(Into::into)
    }
}

fn switch(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    key: &str,
    session: AgentId,
    choice: &Choice,
) -> Result<SessionSummary> {
    let caller = caller_key(tx, caller)?;
    if key.trim().is_empty() || choice.provider.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&json!({ "session_id": session, "choice": choice }))?;
    // A retry of an older switch must not undo a newer one.
    if prior_receipt(tx, &caller, key, SWITCH, &digest)?.is_none() {
        choose(tx, session, choice)?;
        receipt(tx, &caller, key, SWITCH, &digest, choice)?;
    }
    let found = list(tx, "kind='session' AND id=?", &session.to_string())?.pop();
    found.ok_or(StoreError::Conflict)
}

/// Open a new vendor session on a Session at rest and mark it running. Its input is still to
/// be written. A new run of its Task says nothing about `rebuild`: it goes on in the native session there
/// is, or starts one, and on any harness.
pub(super) fn reopen(
    tx: &Transaction<'_>,
    session: AgentId,
    choice: Option<&Choice>,
    rebuild: Option<bool>,
    within: Option<&str>,
) -> Result<DelegatedSession> {
    estop::refuse(tx, &session.to_string())?;
    let choice = match choice {
        Some(choice) => choice.clone(),
        None => handoff::choice(tx, &session.to_string())?,
    };
    // An idle Session whose latest vendor session closed with a native session continues it. One without
    // any, after a fork, a rewind or a purge, starts one: that was the point. Any other Session
    // at rest needs a new one, and only when that was asked for.
    // On another harness or model its native session does not matter, only that its last turn did end. The
    // same goes for a turn of a specialist that is about something else.
    type Last = (
        Option<String>,
        String,
        i64,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
        Option<String>,
        bool,
    );
    let (workspace, coordinator, ordinal, native_session, was, same, last, account, goes_on): Last = tx
        .query_row(
            &format!("SELECT a.workspace_id,{},
               (SELECT coalesce(max(ordinal),0) FROM physical_sessions WHERE agent_id=a.id),p.native_session_id,
               p.host_id,
               coalesce(p.provider=?2 AND (?3 IS NULL OR p.model IS ?3) AND p.scope_json IS ?4,0),p.id,p.account_ref,
               a.status='idle' AND (p.id IS NULL OR (p.status='closed' AND p.native_session_id IS NOT NULL)
                 OR NOT (p.provider=?2 AND (?3 IS NULL OR p.model IS ?3) AND p.scope_json IS ?4))
             FROM agents a LEFT JOIN physical_sessions p ON p.id=a.active_physical_session_id
             LEFT JOIN workspaces w ON w.id=a.workspace_id AND w.archived_at IS NULL AND w.deleted_at IS NULL
             WHERE a.id=?1 AND iif(a.kind='bot',a.paused_at IS NULL,w.id IS NOT NULL) AND a.status IN ('idle','error') AND a.deleted_at IS NULL", forest::lead("a")),
            (session.to_string(), &choice.provider, &choice.model, within),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    // It would be told what goes at this moment.
    if super::purge::publishing(tx)? {
        return Err(StoreError::Conflict);
    }
    if rebuild.is_some_and(|asked| asked == goes_on && !(asked && last.is_none())) {
        return Err(StoreError::Conflict);
    }
    let host = hosts::place(tx, workspace.as_deref(), &choice.provider)?;
    // Its native session stayed on the machine it was on.
    let stayed = last.is_some() && was.is_some() && was != host;
    let by_run = rebuild.is_none();
    // Without a native session there is nothing to come back to on any harness either.
    let rebuild = rebuild.unwrap_or(!goes_on) || last.is_none();
    if !by_run && (!same || rebuild) {
        handoff::controlled(tx, &session.to_string())?;
    }
    let left = match same || rebuild {
        true => None,
        false => handoff::left(tx, session, &choice, host.as_deref(), within)?,
    };
    let native_session = match &left {
        Some(left) => Some(left.native_session.clone()),
        None => match native_session.filter(|_| same && !rebuild && !stayed) {
            Some(old)
                if handoff::lacks_tools(tx, &session.to_string(), &choice.provider, &old)? =>
            {
                None
            }
            native_session => native_session,
        },
    };
    // A native session it comes back to goes on with the model it has.
    let model = (left.as_ref().map(|left| left.model.clone())).or(choice.model);
    let provider = choice.provider;
    let account = match &left {
        Some(left) => Some(left.account.clone()),
        None => account.filter(|_| native_session.is_some()),
    };
    let physical: PhysicalSessionId = new_id("psn_");
    tx.execute(
        &format!("INSERT INTO physical_sessions(id,agent_id,ordinal,provider,model,account_ref,host_id,scope_json,status,created_at,updated_at)
         VALUES(?,?,?,?,?,?,?,?,'delivering',{NOW},{NOW})"),
        (physical.to_string(), session.to_string(), ordinal + 1, &provider, &model, account, host, within),
    )?;
    tx.execute(
        &format!("UPDATE agents SET status='running',active_physical_session_id=?,updated_at={NOW} WHERE id=?"),
        (physical.to_string(), session.to_string()),
    )?;
    // A queued turn has the host's ID; the vendor's is beside it when the native session kept the turn.
    let last_turn_id = tx
        .query_row(
            "SELECT coalesce(e.raw_event_id,e.turn_id) FROM timeline_events e JOIN physical_sessions p ON p.id=e.physical_session_id
             WHERE p.agent_id=? AND p.provider=? AND p.native_session_id=? AND e.kind='native.confirmed'
               AND json_extract(e.payload_json,'$.evidence')='turn_ack'
               AND (e.raw_event_id IS NOT NULL OR NOT EXISTS(SELECT 1 FROM timeline_events i
                 WHERE i.segment_id=e.segment_id AND i.physical_session_id=p.id AND i.schema_version=3 AND i.kind='execution.observed'))
             ORDER BY e.seq DESC LIMIT 1",
            (session.to_string(), &provider, &native_session),
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(DelegatedSession {
        session_id: session.into(),
        physical_session_id: physical,
        coordinator_id: coordinator.parse().map_err(|_| StoreError::Reconcile)?,
        workspace_id: (workspace.map(|id| id.parse()).transpose())
            .map_err(|_| StoreError::Reconcile)?,
        fresh: true,
        status: "running".into(),
        prompt_event_id: None,
        resume_native_session_id: native_session,
        last_turn_id,
        model,
        returning_to: left.map(|left| left.account),
        previous: (last.filter(|_| !same && !rebuild))
            .map(|id| id.parse().map_err(|_| StoreError::Reconcile))
            .transpose()?,
        previous_choice: None,
    })
}

/// One line about an agent's own fact.
pub(super) fn did(kind: &str, payload: &str) -> Result<String> {
    let payload: serde_json::Value = serde_json::from_str(payload)?;
    let text = payload["text"].as_str().unwrap_or_default();
    Ok(match kind {
        "tool.call" => ToolProgress::line(
            payload["tool_name"].as_str().unwrap_or("a tool"),
            &payload["input"],
        ),
        _ => ToolProgress::line(text, &json!(null)),
    })
}

pub(super) fn progress(
    db: &rusqlite::Connection,
    session: AgentId,
) -> Result<Option<TurnProgress>> {
    let running: Option<(String, String)> = db
        .query_row(
            "SELECT p.id,p.created_at FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
             WHERE a.id=? AND a.status='running' AND p.status='delivering' AND a.deleted_at IS NULL",
            [session.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((physical, started_at)) = running else {
        return Ok(None);
    };
    let last: Option<(String, String, String)> = db
        .query_row(
            "SELECT kind,payload_json,occurred_at FROM timeline_events WHERE physical_session_id=? AND codec=0
               AND kind IN ('tool.call','message.assistant') ORDER BY seq DESC LIMIT 1",
            [&physical],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (last, last_at) = match last {
        Some((kind, payload, at)) => (Some(did(&kind, &payload)?), at),
        None => (None, started_at.clone()),
    };
    Ok(Some(TurnProgress {
        turn: physical.parse().map_err(|_| StoreError::Reconcile)?,
        started_at,
        last,
        last_at,
    }))
}

/// What was observed, in the event `e`. The queue wraps the end of the turns that it started.
pub(super) const OBSERVED: &str = "coalesce(e.payload_json->'$.observation',e.payload_json)";

/// The Session of the Agent that a column names.
pub(super) fn of(agent: &str) -> Result<SessionId> {
    named(agent).ok_or(StoreError::Reconcile)
}

pub(super) fn named(agent: &str) -> Option<SessionId> {
    agent.parse::<AgentId>().ok().map(SessionId::from)
}

/// Columns 9 to 13 of `list`.
fn made(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Made>> {
    let Some(parent) = r.get::<_, Option<String>>(9)? else {
        return Ok(None);
    };
    let bad = |_| rusqlite::Error::InvalidQuery;
    let parent: AgentId = parent.parse().map_err(bad)?;
    let parent = (!r.get::<_, bool>(10)?).then_some(parent);
    let at = match r.get::<_, Option<String>>(11)? {
        Some(event) => Some(MadeAt {
            event_id: event.parse().map_err(bad)?,
            seq: r.get(12)?,
            ordinal: r.get(13)?,
        }),
        None => None,
    };
    Ok(Some(Made {
        parent_agent_id: parent,
        parent_session_id: parent.map(SessionId::from),
        at,
    }))
}

/// `which` says what is compared with `value`.
fn list(db: &rusqlite::Connection, which: &str, value: &str) -> Result<Vec<SessionSummary>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT id,title,status,project_id,workspace_id,updated_at,
           (SELECT provider FROM physical_sessions p WHERE p.agent_id=agents.id ORDER BY ordinal DESC LIMIT 1),
           model_config_json,CASE kind WHEN 'bot' THEN slug END,parent_agent_id,legacy_isolated,origin_event_id,origin_seq,origin_ordinal
         FROM agents
         WHERE {which} AND deleted_at IS NULL ORDER BY updated_at DESC, id DESC"
    ))?;
    let rows = query.query_map([value], |r| {
        let text = |i: usize| r.get::<_, Option<String>>(i);
        Ok((
            r.get::<_, String>(0)?,
            text(1)?.unwrap_or_default(),
            r.get::<_, String>(2)?,
            text(3)?,
            text(4)?,
            r.get::<_, String>(5)?,
            text(6)?,
            r.get::<_, String>(7)?,
            text(8)?,
            made(r)?,
        ))
    })?;
    rows.map(|row| {
        let (id, title, status, project, workspace, updated_at, ran_on, choice, bot, made) = row?;
        let next: Option<Choice> = serde_json::from_str(&choice).ok();
        // A fork that has not run yet has only the choice.
        let provider = match (ran_on, &next) {
            (Some(ran_on), _) => ran_on,
            (None, Some(next)) => next.provider.clone(),
            (None, None) => String::new(),
        };
        Ok(SessionSummary {
            session_id: of(&id)?,
            made,
            bot,
            title,
            status,
            // Sessions from before there was a choice stay on the harness they ran on.
            next: next.unwrap_or_else(|| Choice {
                provider: provider.clone(),
                model: None,
                effort: None,
            }),
            provider,
            project_id: project.and_then(|v| v.parse().ok()),
            workspace_id: workspace.and_then(|v| v.parse().ok()),
            updated_at,
        })
    })
    .collect()
}

pub(super) fn head(tx: &Transaction<'_>, agent: AgentId) -> Result<ExpectedHead> {
    Ok(tx.query_row(
        &format!(
            "SELECT head_segment_id,path_version,{} FROM agents a WHERE id=? AND deleted_at IS NULL",
            seal::end_of("a.head_segment_id")
        ),
        [agent.to_string()],
        |r| {
            Ok(ExpectedHead {
                agent_id: agent,
                head_segment_id: r.get(0)?,
                path_version: r.get(1)?,
                stream_seq: r.get(2)?,
            })
        },
    )?)
}

/// Commit one append batch as the host, through the same checks as `ControlStore::commit`.
pub(super) fn append(
    tx: &Transaction<'_>,
    expected: ExpectedHead,
    mut events: Vec<NewEvent>,
) -> Result<CommitReceipt> {
    for event in &mut events {
        // Only the host knows where in the history a vendor's own compaction fell.
        if let EventContent::Compaction(c) = &mut event.content {
            c.content.boundary_stream_seq = expected.stream_seq as _;
        }
    }
    let batch = vec![StorageWrite::Append { expected, events }];
    let digest = group_commit::batch_digest(&StoreCaller::Host, &batch)?;
    group_commit::apply(tx, &StoreCaller::Host, batch, &digest, None)
}

pub(super) fn fenced(tx: &Transaction<'_>, fence: PhysicalSessionId, agent: AgentId) -> Result<()> {
    let open: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM physical_sessions p JOIN agents a ON a.active_physical_session_id=p.id
         WHERE p.id=? AND p.agent_id=? AND p.status='delivering' AND a.deleted_at IS NULL)",
        (fence.to_string(), agent.to_string()),
        |r| r.get(0),
    )?;
    if open {
        Ok(())
    } else {
        Err(StoreError::Fenced)
    }
}

/// Settle a turn and, in the same transaction, the step of the run it is of. `before` is the
/// turn as it was opened, when that is known.
fn finish(
    tx: &Transaction<'_>,
    session: AgentId,
    physical: PhysicalSessionId,
    before: Option<&DelegatedSession>,
    end: &TurnSettlement,
    next: Option<NextStep>,
) -> Result<Option<RunState>> {
    settle(tx, session, physical, before, end)?;
    steps::settle(tx, session, physical, end, end.outcome, next)
}

/// Settle a turn that nothing reports on. `step` is what that means for the run it is of.
pub(super) fn settle_unseen(
    tx: &Transaction<'_>,
    turn: &DelegatedSession,
    outcome: Outcome,
    step: Outcome,
    reason: &str,
) -> Result<Option<RunState>> {
    let end = TurnSettlement {
        outcome,
        reason: reason.to_owned(),
        // One that was never sent left its native session as it was.
        native_session_id: (turn.resume_native_session_id.clone())
            .filter(|_| outcome == Outcome::NotRun),
        turn_id: None,
        model: None,
        verification: None,
        usage: None,
        cause: None,
    };
    let (session, physical) = (turn.session_id.agent(), turn.physical_session_id);
    settle(tx, session, physical, Some(turn), &end)?;
    steps::settle(tx, session, physical, &end, step, None)
}

/// The commands that were last seen going on in a Session without a turn, each as the fact that
/// nobody saw it end.
fn open_commands(tx: &Transaction<'_>, of: Option<AgentId>) -> Result<Vec<(AgentId, NewEvent)>> {
    let later = OBSERVED.replace("e.", "l.");
    let mut open = tx.prepare(&format!(
        "SELECT a.id,e.physical_session_id,{OBSERVED}->>'$.tool_call_id',max(e.id),e.turn_id,e.subagent_key
         FROM agents a JOIN timeline_events e ON e.physical_session_id=a.active_physical_session_id
         WHERE a.deleted_at IS NULL AND a.status<>'running' AND (?1 IS NULL OR a.id=?1)
           AND e.kind='execution.observed' AND e.codec=0
           AND {OBSERVED}->>'$.scope'='tool' AND {OBSERVED}->>'$.phase'='progress'
           AND NOT EXISTS(SELECT 1 FROM timeline_events l WHERE l.physical_session_id=e.physical_session_id
             AND l.kind='execution.observed' AND l.codec=0 AND l.seq>e.seq AND {later}->>'$.scope'='tool'
             AND {later}->>'$.phase'<>'progress' AND {later}->>'$.tool_call_id'={OBSERVED}->>'$.tool_call_id')
         GROUP BY a.id,{OBSERVED}->>'$.tool_call_id'"
    ))?;
    let rows = open.query_map([of.map(|id| id.to_string())], |r| {
        let of: (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let seen: (String, Option<String>, Option<String>) = (r.get(3)?, r.get(4)?, r.get(5)?);
        Ok((of, seen))
    })?;
    rows.map(|row| {
        let ((session, physical, tool_call_id), (seen, turn_id, subagent_key)) = row?;
        let lost = NewEvent {
            id: new_id("evt_"),
            channel: DiaryChannel::Cli,
            subagent_key,
            acts_for_role: TrustRole::Owner,
            turn_id,
            causation_event_id: seen.parse().ok(),
            trace_id: None,
            physical_session_id: physical.parse().ok(),
            raw_event_id: None,
            actor_kind: ActorKind::System,
            is_state_block: false,
            content: EventContent::ExecutionObserved(
                Observation {
                    subject: Subject::Tool { tool_call_id },
                    phase: Phase::ObservationLost,
                    capture: Capture {
                        source: Source::Host,
                        completeness: Completeness::Unknown,
                        losses: Vec::new(),
                    },
                    outcome: Some(Outcome::Unknown),
                    reason: Some("the process that ran it is gone".into()),
                    content_blocks: Vec::new(),
                }
                .try_into()
                .map_err(|_| StoreError::InvalidEvent)?,
            ),
            occurred_at: jiff::Timestamp::now().to_string(),
        };
        let session = session.parse().map_err(|_| StoreError::Reconcile)?;
        Ok((session, lost))
    })
    .collect()
}

fn settle(
    tx: &Transaction<'_>,
    session: AgentId,
    physical: PhysicalSessionId,
    before: Option<&DelegatedSession>,
    end: &TurnSettlement,
) -> Result<()> {
    // Only the turn's own vendor session settles it, once.
    fenced(tx, physical, session)?;
    let lost = end.outcome == Outcome::Unknown;
    let input: Option<(String, i64, i64)> = tx
        .query_row(
            "SELECT id,segment_id,stream_seq FROM timeline_events
             WHERE physical_session_id=? AND kind='message.user' ORDER BY seq LIMIT 1",
            [physical.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    // A queued input was dispatched under an intent and the host's own turn ID.
    let queued: Option<(String, String)> = tx
        .query_row(
            "SELECT id,turn_id FROM timeline_events
             WHERE physical_session_id=? AND kind='execution.observed' AND schema_version=3",
            [physical.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let turn_id = match &queued {
        Some((_, turn)) => Some(turn.clone()),
        None => end.turn_id.clone(),
    };
    let unsent = end.outcome == Outcome::NotRun;
    let fact = NewEvent {
        id: new_id("evt_"),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: turn_id.clone(),
        // The settlement answers the input this vendor session was given.
        causation_event_id: (queued.as_ref().map(|(id, _)| id))
            .or(input.as_ref().map(|(id, ..)| id))
            .and_then(|id| id.parse().ok()),
        trace_id: None,
        physical_session_id: Some(physical),
        raw_event_id: None,
        actor_kind: ActorKind::System,
        is_state_block: false,
        content: EventContent::ExecutionObserved(
            Observation {
                subject: Subject::Turn,
                phase: if lost {
                    Phase::ObservationLost
                } else if unsent && queued.is_some() {
                    // The host never sent the input, which leaves nothing to check.
                    Phase::Reconciled
                } else {
                    Phase::Settled
                },
                capture: Capture {
                    source: Source::Host,
                    completeness: Completeness::Complete,
                    losses: Vec::new(),
                },
                outcome: Some(end.outcome),
                reason: Some(end.reason.clone()),
                content_blocks: Vec::new(),
            }
            .try_into()
            .map_err(|_| StoreError::InvalidEvent)?,
        ),
        occurred_at: jiff::Timestamp::now().to_string(),
    };
    let settled = fact.id;
    let mut facts = vec![fact];
    if let Some(v) = &end.verification {
        facts.push(NewEvent {
            id: new_id("evt_"),
            channel: DiaryChannel::Cli,
            subagent_key: None,
            acts_for_role: TrustRole::Owner,
            turn_id: end.turn_id.clone(),
            // The check judges the candidate this settled turn left behind.
            causation_event_id: Some(settled),
            trace_id: None,
            physical_session_id: Some(physical),
            raw_event_id: None,
            actor_kind: ActorKind::System,
            is_state_block: false,
            content: EventContent::ExecutionObserved(
                Observation {
                    subject: Subject::Verification {
                        candidate_revision: v.candidate_revision.clone(),
                        check_id: v.check_id.clone(),
                    },
                    phase: Phase::Settled,
                    capture: Capture {
                        source: Source::Verifier,
                        completeness: Completeness::Complete,
                        losses: Vec::new(),
                    },
                    outcome: Some(v.outcome),
                    reason: Some(v.reason.clone()),
                    content_blocks: vec![v.detail.clone()],
                }
                .try_into()
                .map_err(|_| StoreError::InvalidEvent)?,
            ),
            occurred_at: jiff::Timestamp::now().to_string(),
        });
    }
    let at = head(tx, session)?;
    if let (Some(vendor), Some((_, segment, from))) = (&end.turn_id, input) {
        let kept = end.outcome == Outcome::Succeeded;
        let held_to = match &queued {
            _ if kept => (segment == at.head_segment_id).then_some(at.stream_seq),
            // It took the input into a turn. How much of the rest it kept is unknown.
            Some(_) if !lost && !unsent => Some(from),
            _ => None,
        };
        if let Some(to) = held_to {
            let turn = queued.as_ref().map_or(vendor, |(_, turn)| turn);
            let mut seen = confirmed(tx, physical, turn, (from, to), segment)?;
            if let (true, Some(seen), Some(_)) = (kept, &mut seen, &queued) {
                seen.raw_event_id = Some(vendor.clone());
            }
            // First, so that the settlement stays the last word on the turn.
            facts.splice(..0, seen);
        }
    }
    append(tx, at, facts)?;
    // Text in front of the prompt went the way the prompt did.
    let delivered = match end.outcome {
        Outcome::NotRun => HandoverState::Unsent,
        Outcome::Unknown => HandoverState::Unknown,
        _ if end.turn_id.is_some() => HandoverState::Delivered,
        _ => HandoverState::Unknown,
    };
    let native = end.native_session_id.as_deref();
    handoff::close(tx, session, physical, delivered, native)?;
    let quarantined = handoff::lost(tx, physical)?;
    if end.outcome != Outcome::Succeeded {
        super::queue::pause(tx, session)?;
    }
    super::queue::release_steers(tx, session)?;
    // A cancelled or interrupted native session can still be resumed, and so can one a prompt
    // never reached unless the vendor said it is gone, or whose model failed for a reason that
    // is not in the native session. Any other lost or failed one cannot.
    let model_only = end.cause.is_some_and(|cause| cause != Cause::ContextFull);
    let resumable = !quarantined
        && match end.outcome {
            Outcome::Succeeded | Outcome::Cancelled | Outcome::Interrupted => true,
            Outcome::Failed => model_only,
            _ => unsent && end.native_session_id.is_some(),
        };
    let ended = match (resumable, unsent) {
        (true, _) => "closed",
        (false, true) => "expired",
        (false, false) => "failed",
    };
    tx.execute(
        &format!("UPDATE physical_sessions SET native_session_id=coalesce(?,native_session_id),model=coalesce(model,?),status=?,updated_at={NOW} WHERE id=?"),
        (native, end.model.as_deref(), ended, physical.to_string()),
    )?;
    if end.outcome == Outcome::Succeeded {
        gates::unstuck(tx, &session.to_string())?;
    } else if (end.outcome, ended) == (Outcome::Failed, "failed") {
        gates::stuck(tx, &session.to_string(), &settled.to_string())?;
    }
    if !unsent {
        super::usage::record(tx, session, physical, end.usage.as_ref())?;
        tx.execute(
            "UPDATE agents SET timeouts=iif(?,timeouts+1,0) WHERE id=?",
            (end.cause == Some(Cause::TimedOut), session.to_string()),
        )?;
    }
    // A native session the harness could still open would have been kept.
    let gone = before.and_then(|turn| turn.resume_native_session_id.as_ref());
    if let Some(gone) = gone.filter(|_| unsent && end.native_session_id.is_none()) {
        handoff::expire(tx, physical, Some(gone))?;
    }
    // The target of a switch never got the input, so the Session has not moved.
    let before = before.filter(|_| unsent);
    let kept = before.and_then(|turn| turn.previous);
    if let Some(choice) = before.and_then(|turn| turn.previous_choice.as_ref()) {
        // Unless it was switched again meanwhile.
        tx.execute(
            "UPDATE agents SET model_config_json=?1 WHERE id=?2 AND json_extract(model_config_json,'$.provider')
               =(SELECT provider FROM physical_sessions WHERE id=?3)",
            (serde_json::to_string(choice)?, session.to_string(), physical.to_string()),
        )?;
    }
    tx.execute(
        &format!("UPDATE agents SET status=?,active_physical_session_id=coalesce(?,active_physical_session_id),updated_at={NOW} WHERE id=? AND status='running'"),
        (
            if resumable || kept.is_some() { "idle" } else { "error" },
            kept.map(|id| id.to_string()),
            session.to_string(),
        ),
    )?;
    duties::turn_ended(tx, session, physical, end.outcome)?;
    super::upkeep::turn_ended(tx, &session.to_string(), end.outcome == Outcome::Succeeded)
}

/// What the native session holds word for word now that it confirmed `turn`: the positions
/// given, but nothing from before a compaction on the way.
fn confirmed(
    tx: &Transaction<'_>,
    physical: PhysicalSessionId,
    turn: &str,
    (input, to): (i64, i64),
    segment: i64,
) -> Result<Option<NewEvent>> {
    let compacted: Option<i64> = tx.query_row(
        "SELECT max(batch_end_stream_seq) FROM timeline_events
         WHERE physical_session_id=? AND segment_id=? AND kind='compaction'",
        (physical.to_string(), segment),
        |r| r.get(0),
    )?;
    let from = compacted.map_or(input, |end| input.max(end + 1));
    // Guidance the vendor never showed it read is not known to be in its native session.
    let unread: Vec<i64> = tx
        .prepare(&format!(
            "SELECT e.stream_seq FROM timeline_events e WHERE e.physical_session_id=? AND e.segment_id=?
             AND e.stream_seq BETWEEN ? AND ? AND {} ORDER BY e.stream_seq",
            super::dispatch::UNREAD_STEER
        ))?
        .query_map((physical.to_string(), segment, from, to), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut ranges = Vec::new();
    let mut start = from;
    for stop in unread.into_iter().chain([to + 1]) {
        if start < stop {
            ranges.push(json!({ "segment_id": segment, "from_stream_seq": start,
                "to_stream_seq": stop - 1, "mode": "native" }));
        }
        start = stop + 1;
    }
    if ranges.is_empty() {
        return Ok(None);
    }
    Ok(Some(NewEvent {
        id: new_id("evt_"),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: Some(turn.to_owned()),
        causation_event_id: None,
        trace_id: None,
        physical_session_id: Some(physical),
        raw_event_id: None,
        actor_kind: ActorKind::System,
        is_state_block: false,
        content: serde_json::from_value(json!({ "kind": "native.confirmed", "payload_json": {
            "evidence": "turn_ack", "ranges": ranges } }))?,
        occurred_at: jiff::Timestamp::now().to_string(),
    }))
}

/// Settle every turn that was sent and that no Worker still has. One that a run opened and never
/// sent is still to be carried out.
fn reconcile(tx: &Transaction<'_>, adopted: &[PhysicalSessionId]) -> Result<Vec<AgentId>> {
    let open: Vec<(String, String)> = tx
        .prepare(
            "SELECT a.id,p.id FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
             WHERE a.status='running' AND p.status='delivering' AND a.deleted_at IS NULL
               AND NOT EXISTS(SELECT 1 FROM run_steps s WHERE s.agent_id=a.id AND s.phase='pending')",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let lost = TurnSettlement {
        outcome: Outcome::Unknown,
        reason: "the daemon stopped during the turn; nothing was run again".into(),
        native_session_id: None,
        turn_id: None,
        model: None,
        verification: None,
        usage: None,
        cause: None,
    };
    let mut settled = Vec::new();
    for (agent, physical) in open {
        let agent: AgentId = agent.parse().map_err(|_| StoreError::Reconcile)?;
        let physical = physical.parse().map_err(|_| StoreError::Reconcile)?;
        if !adopted.contains(&physical) {
            finish(tx, agent, physical, None, &lost, None)?;
            settled.push(agent);
        }
    }
    Ok(settled)
}

impl StorePool {
    pub(super) async fn step_finished(
        &self,
        turn: &DelegatedSession,
        end: TurnSettlement,
        next: Option<NextStep>,
    ) -> StoreResult<Option<RunState>> {
        let (writer, turn) = (self.writer.clone(), turn.clone());
        blocking::unblock(move || {
            writer.ending(move |tx| {
                let physical = turn.physical_session_id;
                finish(
                    tx,
                    turn.session_id.agent(),
                    physical,
                    Some(&turn),
                    &end,
                    next,
                )
            })
        })
        .await
        .map_err(Into::into)
    }
}

impl SessionStore for StorePool {
    async fn delegate_session(
        &self,
        caller: &StoreCaller,
        request: &SessionDelegation,
    ) -> StoreResult<DelegatedSession> {
        let (writer, caller, request) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| delegate(tx, &caller, &request))
        })
        .await
        .map_err(Into::into)
    }

    async fn finish_session(
        &self,
        session: &DelegatedSession,
        settlement: TurnSettlement,
    ) -> StoreResult<()> {
        let (writer, turn) = (self.writer.clone(), session.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                let physical = turn.physical_session_id;
                finish(
                    tx,
                    turn.session_id.agent(),
                    physical,
                    Some(&turn),
                    &settlement,
                    None,
                )
                .map(drop)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn native_session(&self, agent: AgentId) -> StoreResult<Option<(String, String)>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                let native_session = "SELECT p.provider,p.native_session_id FROM agents a
                    JOIN physical_sessions p ON p.id=a.active_physical_session_id
                    WHERE a.id=? AND p.status='closed' AND p.native_session_id IS NOT NULL";
                let found = db.query_row(native_session, [agent.to_string()], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                });
                Ok(found.optional()?)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn stream_head(&self, agent: AgentId) -> StoreResult<ExpectedHead> {
        let writer = self.writer.clone();
        blocking::unblock(move || writer.transaction(None, move |tx| head(tx, agent)))
            .await
            .map_err(Into::into)
    }

    async fn append_turn(
        &self,
        fence: PhysicalSessionId,
        expected: ExpectedHead,
        events: Vec<NewEvent>,
    ) -> StoreResult<(CommitReceipt, i64)> {
        let writer = self.writer.clone();
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                fenced(tx, fence, expected.agent_id)?;
                let receipt = append(tx, forest::behind(tx, expected)?, events)?;
                Ok((receipt, head(tx, expected.agent_id)?.stream_seq))
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn reconcile_sessions(&self, adopted: &[PhysicalSessionId]) -> StoreResult<Vec<AgentId>> {
        let (writer, adopted) = (self.writer.clone(), adopted.to_vec());
        blocking::unblock(move || writer.transaction(None, move |tx| reconcile(tx, &adopted)))
            .await
            .map_err(Into::into)
    }

    async fn resume_session(
        &self,
        caller: &StoreCaller,
        request: &SessionResumption,
    ) -> StoreResult<DelegatedSession> {
        let (writer, caller, request) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || writer.transaction(None, move |tx| resume(tx, &caller, &request)))
            .await
            .map_err(Into::into)
    }

    async fn append_late(
        &self,
        session: &DelegatedSession,
        mut events: Vec<NewEvent>,
    ) -> StoreResult<()> {
        let writer = self.writer.clone();
        let (agent, physical) = (session.session_id.agent(), session.physical_session_id);
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                // While a turn is delivering, only that turn's Worker appends.
                let settled: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM physical_sessions p JOIN agents a ON a.id=p.agent_id
                     WHERE p.id=? AND a.id=? AND p.status<>'delivering' AND a.deleted_at IS NULL
                       AND a.status<>'running')",
                    (physical.to_string(), agent.to_string()),
                    |r| r.get(0),
                )?;
                if !settled {
                    return Err(StoreError::Fenced);
                }
                // A Worker says again what it does not know to be stored.
                let mut stored = tx.prepare("SELECT EXISTS(SELECT 1 FROM timeline_events WHERE id=?)")?;
                let mut fresh = Vec::new();
                for event in events.drain(..) {
                    if !stored.query_row([event.id.to_string()], |r| r.get::<_, bool>(0))? {
                        fresh.push(event);
                    }
                }
                if fresh.is_empty() {
                    return Ok(());
                }
                append(tx, head(tx, agent)?, fresh).map(drop)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn lose_commands(&self, of: Option<AgentId>, kept: Vec<AgentId>) -> StoreResult<()> {
        let writer = self.writer.clone();
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                for (session, call) in open_commands(tx, of)? {
                    if !kept.contains(&session) {
                        append(tx, head(tx, session)?, vec![call])?;
                    }
                }
                Ok(())
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn choose(
        &self,
        caller: &StoreCaller,
        idempotency_key: &str,
        session: AgentId,
        choice: &Choice,
    ) -> StoreResult<SessionSummary> {
        let (writer, caller) = (self.writer.clone(), caller.clone());
        let (key, choice) = (idempotency_key.to_owned(), choice.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| switch(tx, &caller, &key, session, &choice))
        })
        .await
        .map_err(Into::into)
    }

    async fn usage(
        &self,
        query: sei_types::store::UsageQuery,
    ) -> StoreResult<Vec<sei_types::store::UsageTotal>> {
        self.reading(move |db| super::usage::totals(db, &query))
            .await
    }

    async fn context_use(
        &self,
        session: AgentId,
    ) -> StoreResult<Option<sei_types::store::ContextUse>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| super::usage::context(db, session)))
            .await
            .map_err(Into::into)
    }

    async fn over_context(
        &self,
        turn: &DelegatedSession,
        limit: Option<i64>,
    ) -> StoreResult<Option<bool>> {
        let (writer, turn) = (self.writer.clone(), turn.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| super::usage::over(tx, &turn, limit))
        })
        .await
        .map_err(Into::into)
    }

    async fn hand_over(&self, turn: &DelegatedSession, opened: &Opened) -> StoreResult<Handover> {
        let (writer, turn, opened) = (self.writer.clone(), turn.clone(), opened.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| handoff::hand_over(tx, &turn, &opened))
        })
        .await
        .map_err(Into::into)
    }

    async fn note_handover(
        &self,
        turn: &DelegatedSession,
        state: HandoverState,
        native_session_id: &str,
    ) -> StoreResult<Handover> {
        let (writer, turn) = (self.writer.clone(), turn.clone());
        let native = native_session_id.to_owned();
        let noted = blocking::unblock(move || {
            writer.transaction(None, move |tx| handoff::note(tx, &turn, state, &native))
        });
        // The refusal comes after the commit: what became of the messages is on record.
        noted.await?.ok_or(StoreError::Conflict).map_err(Into::into)
    }

    async fn list_sessions(&self) -> StoreResult<Vec<SessionSummary>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| list(db, "kind=?", "session")))
            .await
            .map_err(Into::into)
    }

    async fn find(&self, target: &str, bots: bool) -> StoreResult<Vec<SessionSummary>> {
        let target = target.to_owned();
        self.reading(move |db| {
            // By its own ID, or by that of its Agent.
            let agent = (target.parse::<SessionId>().map(SessionId::agent)).or(target.parse());
            if let Ok(agent) = agent {
                let target = agent.to_string();
                let kinds = match bots {
                    true => "id=? AND kind IN ('session','bot')",
                    false => "id=? AND kind='session'",
                };
                return list(db, kinds, &target);
            }
            if let Some(slug) = target.strip_prefix('@').filter(|_| bots) {
                let found = list(db, "slug=? AND kind='bot'", slug)?;
                if !found.is_empty() {
                    return Ok(found);
                }
            }
            list(db, "title=? AND kind='session'", &target)
        })
        .await
    }
}
