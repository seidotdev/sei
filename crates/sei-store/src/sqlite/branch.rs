//! Going on from an earlier point of a Session: as a new Session (fork) or in place (rewind).
//! Nothing is deleted. The Session moves to a new segment that inherits the history up to the
//! cut, and what came after stays readable and can be returned to. A reset moves nothing: it
//! sets the point from which on models are given the history.
use super::{
    Result, StoreError, StorePool,
    attachments::in_message,
    cold, dispatch, forest, handoff,
    project::{NOW, new_id},
    purge, queue, segment, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    event::EventContent,
    id::{AgentId, CheckpointId, EventId},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{
        BranchStore, ContextReset, Cut, CutPoint, DispatchTask, Forked, LeftMessage, NewEvent,
        OperationRecord, ResetDone, Rewound, SessionFork, SessionRewind, StoreCaller, StoreResult,
    },
};
use serde_json::{Value, json};

const FORK: &str = "agent.fork";
const REWIND: &str = "agent.rewind";
const RESET: &str = "agent.reset";

/// Events the Session shows now that the path up to (?2, ?3) does not have.
const LEAVING: &str = "FROM agent_events e WHERE e.agent_id=?1 AND NOT EXISTS(
    SELECT 1 FROM segment_paths t WHERE t.segment_id=?2 AND t.member_id=e.segment_id
      AND e.stream_seq<=coalesce(t.end_seq,?3))";

/// The events of the path up to (?1, ?2).
const KEPT: &str = "FROM segment_paths t JOIN timeline_events e ON e.segment_id=t.member_id
    AND e.stream_seq<=coalesce(t.end_seq,?2) WHERE t.segment_id=?1";

/// Where a cut lies: the segment that holds it, and the last position in it that is kept.
struct Place {
    segment: i64,
    stream_seq: i64,
    at_seq: i64,
    /// The path the cut was found on: the Session's own, or the one an undo returns to.
    path: i64,
    undoes: Option<(EventId, Value)>,
}

/// Whether an archive holds part of what the Session shows.
fn archived(tx: &Connection, agent: &str) -> Result<bool> {
    Ok(tx
        .prepare_cached(
            "SELECT 1 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
             JOIN session_seals s ON s.segment_id=p.member_id
             WHERE a.id=? AND (p.end_seq IS NULL OR p.end_seq>0)",
        )?
        .exists([agent])?)
}

/// Look at what the Session shows, with its archives if it has any.
fn look<T>(
    pool: &StorePool,
    agent: AgentId,
    at: impl Fn(&Transaction<'_>) -> Result<T>,
) -> Result<Option<T>> {
    if !pool.read(|db| archived(db, &agent.to_string()))? {
        return Ok(None);
    }
    cold::read(pool, agent, cold::Selection::All, |tx, _| at(tx)).map(Some)
}

fn locate(tx: &Transaction<'_>, agent: AgentId, point: CutPoint) -> Result<Place> {
    let id = agent.to_string();
    let head = session::head(tx, agent)?;
    let point = match point {
        CutPoint::Latest => CutPoint::At(tx.query_row(
            "SELECT coalesce(max(seq),0) FROM agent_events WHERE agent_id=?",
            [&id],
            |r| r.get(0),
        )?),
        point => point,
    };
    match point {
        CutPoint::Latest => unreachable!("replaced above"),
        CutPoint::At(0) => Ok(Place {
            segment: tx.query_row(
                "SELECT min(member_id) FROM segment_paths WHERE segment_id=?",
                [head.head_segment_id],
                |r| r.get(0),
            )?,
            stream_seq: 0,
            at_seq: 0,
            path: head.head_segment_id,
            undoes: None,
        }),
        CutPoint::At(at_seq) => {
            let found = tx
                .query_row(
                    "SELECT segment_id,stream_seq FROM agent_events
                     WHERE agent_id=? AND seq=? AND stream_seq=batch_end_stream_seq",
                    (&id, at_seq),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((segment, stream_seq)) = found else {
                return Err(StoreError::NotACut(tx.query_row(
                    "SELECT coalesce(max(seq),0) FROM agent_events
                     WHERE agent_id=? AND seq<? AND stream_seq=batch_end_stream_seq",
                    (&id, at_seq),
                    |r| r.get(0),
                )?));
            };
            Ok(Place {
                segment,
                stream_seq,
                at_seq,
                path: head.head_segment_id,
                undoes: None,
            })
        }
        CutPoint::Undo => {
            // Only the rewind that made the path the Session is on. An older one comes after it.
            let last: Option<(String, String)> = tx
                .query_row(
                    "SELECT e.id,e.payload_json FROM timeline_events e JOIN segments s ON s.segment_id=e.segment_id
                     WHERE e.agent_id=? AND e.segment_id=? AND e.kind='branch.created' AND e.codec=0
                       AND json_extract(e.payload_json,'$.action')='rewind'
                       AND json_extract(e.payload_json,'$.to.segment')=s.segment_uuid",
                    (&id, head.head_segment_id),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (op, fields) = last.ok_or(StoreError::Conflict)?;
            let fields: Value = serde_json::from_str(&fields)?;
            let from = |key: &str| fields["from"][key].as_i64().ok_or(StoreError::Reconcile);
            let (stream_seq, at_seq) = (from("stream_seq")?, from("seq")?);
            let segment = tx.query_row(
                "SELECT segment_id FROM segments WHERE segment_uuid=?",
                [fields["from"]["segment"].as_str()],
                |r| r.get(0),
            )?;
            Ok(Place {
                segment,
                stream_seq,
                at_seq,
                path: segment,
                undoes: Some((op.parse().map_err(|_| StoreError::Reconcile)?, fields)),
            })
        }
    }
}

/// Tool calls that had started at the cut without a result there, in the turn it cuts through.
fn open_tools(tx: &Transaction<'_>, place: &Place) -> Result<Vec<String>> {
    const OBSERVED: &str = session::OBSERVED;
    type Row = (String, Option<String>, Option<String>, Option<String>);
    let mut query = tx.prepare(&format!(
        "SELECT e.kind,e.physical_session_id,json_extract(e.payload_json,'$.tool_call_id'),
           CASE WHEN e.kind='tool.call' THEN e.payload_json END
         {KEPT} AND e.codec=0 AND (e.kind IN ('tool.call','tool.result')
           OR (e.kind='execution.observed' AND e.actor_kind='system' AND e.subagent_key IS NULL
             AND {OBSERVED}->>'$.scope'='turn'
             AND {OBSERVED}->>'$.phase' IN ('settled','observation_lost','reconciled')))
         ORDER BY e.seq"
    ))?;
    let rows = query.query_map((place.segment, place.stream_seq), |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    let mut open: Vec<(Option<String>, Option<String>, String)> = Vec::new();
    for row in rows {
        let (kind, physical, call, payload): Row = row?;
        match payload {
            Some(payload) => open.push((physical, call, session::did(&kind, &payload)?)),
            None if kind == "tool.result" => {
                open.retain(|(p, c, _)| (p, c) != (&physical, &call));
            }
            // The turn's end is on the kept path, so its own record already says what is unknown.
            None => open.clear(),
        }
    }
    Ok(open.into_iter().map(|(_, _, line)| line).collect())
}

/// The snapshot of `workspace` that holds the code as it was at the cut: one with no act of a
/// model or tool between it and the cut.
fn code_at(
    tx: &Transaction<'_>,
    agent: AgentId,
    workspace: &str,
    place: &Place,
) -> Result<Option<CheckpointId>> {
    let mut query = tx.prepare(
        "SELECT id,json_extract(refs_json,'$.at.segment_id'),json_extract(refs_json,'$.at.stream_seq'),
           json_extract(refs_json,'$.at.seq') FROM checkpoints
         WHERE workspace_id=?1 AND status='ready' AND kind IN ('baseline','turn_end')
           AND json_extract(refs_json,'$.at.seq') IS NOT NULL
         ORDER BY json_extract(refs_json,'$.at.seq')>?2, abs(json_extract(refs_json,'$.at.seq')-?2)",
    )?;
    let rows = query.query_map((workspace, place.at_seq), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    const ACTS: &str = "e.actor_kind IN ('agent','bot','tool') AND e.seq>?3 AND e.seq<=?4";
    for row in rows {
        let (id, segment, stream_seq, seq) = row?;
        // Before the cut it must lie on the path that is kept, after it on the one shown now.
        let matches: bool = if seq <= place.at_seq {
            tx.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM segment_paths WHERE segment_id=?1 AND member_id=?5
                       AND ?6<=coalesce(end_seq,?2)) AND NOT EXISTS(SELECT 1 {KEPT} AND {ACTS})"
                ),
                (
                    place.segment,
                    place.stream_seq,
                    seq,
                    place.at_seq,
                    segment,
                    stream_seq,
                ),
                |r| r.get(0),
            )?
        } else {
            tx.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
                       WHERE a.id=?1 AND p.member_id=?2 AND (p.end_seq IS NULL OR ?5<=p.end_seq))
                     AND NOT EXISTS(SELECT 1 FROM agent_events e WHERE e.agent_id=?1 AND {ACTS})"
                ),
                (agent.to_string(), segment, place.at_seq, seq, stream_seq),
                |r| r.get(0),
            )?
        };
        if matches {
            return Ok(Some(id.parse().map_err(|_| StoreError::Reconcile)?));
        }
    }
    Ok(None)
}

/// Why the Session cannot go back there itself, if it cannot.
fn fork_only(tx: &Transaction<'_>, agent: AgentId, place: &Place) -> Result<Option<&'static str>> {
    let id = agent.to_string();
    if archived(tx, &id)? {
        return Ok(Some("part of its history was archived"));
    }
    if super::forest::isolated(tx, &id)? {
        return Ok(Some("nothing says which Agent made this Session"));
    }
    match handoff::controlled(tx, &id) {
        Err(StoreError::NotHeld) => {
            return Ok(Some("a Task runs this Session for somebody else"));
        }
        other => other?,
    }
    if place.at_seq < handoff::reset(tx, &id)? {
        return Ok(Some("that point is from before a context reset"));
    }
    let another_run: bool = tx.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 {LEAVING} AND EXISTS(SELECT 1 FROM run_attempts ra JOIN runs r ON r.id=ra.run_id
               WHERE ra.physical_session_id=e.physical_session_id AND r.id IS NOT (
                 SELECT c.id FROM runs c JOIN work_items w ON w.id=c.task_id
                 WHERE w.active_agent_id=?1 AND c.agent_id=?1 ORDER BY c.admitted_at DESC,c.id DESC LIMIT 1)))"
        ),
        (&id, place.segment, place.stream_seq),
        |r| r.get(0),
    )?;
    Ok(another_run.then_some("that point is in an earlier run or Task"))
}

fn preview(tx: &Transaction<'_>, agent: AgentId, point: CutPoint) -> Result<Cut> {
    let place = locate(tx, agent, point)?;
    let id = agent.to_string();
    let at = (&id, place.segment, place.stream_seq);
    let messages = tx
        .prepare(&format!(
            "SELECT e.seq,coalesce(json_extract(e.payload_json,'$.text'),''),e.id,e.payload_json->'$.content_blocks' {LEAVING}
               AND e.kind='message.user' AND e.actor_kind='user' ORDER BY e.seq"
        ))?
        .query_map(at, |r| {
            Ok(LeftMessage {
                seq: r.get(0)?,
                text: r.get(1)?,
                event_id: r.get::<_, String>(2)?.parse().ok(),
                attachments: in_message(&json!({ "content_blocks":
                    r.get::<_, Option<String>>(3)?.and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok()) })),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let tool_calls: i64 = tx.query_row(
        &format!("SELECT count(*) {LEAVING} AND e.kind='tool.call'"),
        at,
        |r| r.get(0),
    )?;
    let (path_version, last_seq, workspace): (i64, i64, Option<String>) = tx.query_row(
        "SELECT path_version,(SELECT coalesce(max(seq),0) FROM agent_events WHERE agent_id=a.id),workspace_id
         FROM agents a WHERE id=?",
        [&id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let checkpoint = match &place.undoes {
        // Undoing a rewind of the code brings back what that rewind saved first.
        Some((_, op)) => {
            (op["code"]["protection_checkpoint_id"].as_str()).and_then(|id| id.parse().ok())
        }
        // A Bot has no files of its own: only its conversation goes back.
        None => match &workspace {
            Some(workspace) => code_at(tx, agent, workspace, &place)?,
            None => None,
        },
    };
    Ok(Cut {
        session_id: agent.into(),
        at_seq: place.at_seq,
        path_version,
        last_seq,
        messages,
        tool_calls: tool_calls as u64,
        open_tools: open_tools(tx, &place)?,
        checkpoint_id: checkpoint,
        fork_only: fork_only(tx, agent, &place)?.map(str::to_owned),
    })
}

pub(super) fn fact(id: EventId, actor_kind: ActorKind, content: Value) -> Result<NewEvent> {
    Ok(NewEvent {
        id,
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: None,
        causation_event_id: None,
        trace_id: None,
        physical_session_id: None,
        raw_event_id: None,
        actor_kind,
        is_state_block: content["kind"] == "context",
        content: serde_json::from_value::<EventContent>(content)?,
        occurred_at: jiff::Timestamp::now().to_string(),
    })
}

/// The operation, first on the new path, and a note about tools the cut left open.
fn record(
    tx: &Transaction<'_>,
    agent: AgentId,
    mut operation: Value,
    open: &[String],
) -> Result<EventId> {
    let id: EventId = new_id("evt_");
    operation["operator"] = json!(handoff::LOCAL_OWNER);
    let mut facts = Vec::new();
    if !open.is_empty() {
        operation["open_tools"] = json!({ "cause": "forked", "calls": open });
        facts.push(fact(
            new_id("evt_"),
            ActorKind::System,
            json!({ "kind": "context", "payload_json": {
                "source": "sei", "privileged": false,
                "state_key": { "name": format!("open-tools/{}", operation["at_seq"]), "use": "live" },
                "content_blocks": [{ "type": "text", "text": format!(
                    "This conversation continues from a point where these tool calls had started and \
                     had no result yet: {}. They may have taken effect. Check before you run any of \
                     them again.", open.join("; ")) }],
            }}),
        )?);
    }
    // The person who asked is its author, and thereby the one who controls a forked Session.
    let op = json!({ "kind": "branch.created", "payload_json": operation });
    facts.insert(0, fact(id, ActorKind::User, op)?);
    session::append(tx, session::head(tx, agent)?, facts)?;
    Ok(id)
}

fn uuid(tx: &Transaction<'_>, segment: i64) -> Result<String> {
    Ok(tx.query_row(
        "SELECT segment_uuid FROM segments WHERE segment_id=?",
        [segment],
        |r| r.get(0),
    )?)
}

/// What the key's request already did. It is never done again.
pub(super) fn done<T: serde::de::DeserializeOwned>(
    tx: &Transaction<'_>,
    caller: &str,
    key: &str,
    method: &str,
    request: &Value,
) -> Result<(String, Option<T>)> {
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(request)?;
    let prior = session::prior_receipt(tx, caller, key, method, &digest)?;
    let prior = prior.map(|json| serde_json::from_str(&json)).transpose();
    Ok((digest, prior.map_err(|_| StoreError::Reconcile)?))
}

/// `found` is where the cut lies and the tools it leaves open, looked up in the archives.
fn fork(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &SessionFork,
    found: Result<Option<(Place, Vec<String>)>>,
) -> Result<Forked> {
    let caller = session::caller_key(tx, caller)?;
    let (digest, prior) = done(tx, &caller, &req.idempotency_key, FORK, &req.identity())?;
    if let Some(original) = prior {
        return Ok(original);
    }
    let source = req.session_id.agent().to_string();
    let (place, mut open, read) = match found? {
        Some((place, open)) => (place, open, segment::Archives::Read),
        None => {
            let place = locate(tx, req.session_id.agent(), CutPoint::At(req.at_seq))?;
            let open = open_tools(tx, &place)?;
            (place, open, segment::Archives::Unread)
        }
    };
    // Moved since it was looked up. `segment::branch` refuses what was archived or purged since.
    let head = session::head(tx, req.session_id.agent())?;
    if place.path != head.head_segment_id {
        return Err(StoreError::Conflict);
    }
    if place.at_seq == 0 {
        return Err(StoreError::Conflict);
    }
    let workspace: String = tx
        .query_row(
            "SELECT w.id FROM agents a JOIN projects p ON p.id=a.project_id AND p.deleted_at IS NULL
             JOIN workspaces w ON w.id=coalesce(?2,a.workspace_id) AND w.project_id=a.project_id
               AND w.archived_at IS NULL AND w.deleted_at IS NULL
             WHERE a.id=?1 AND a.kind='session' AND a.deleted_at IS NULL",
            (&source, req.workspace_id.map(|id| id.to_string())),
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    // They matter only to a cut inside the turn that runs them.
    let inside: bool = tx.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 {KEPT} AND e.physical_session_id=(
               SELECT active_physical_session_id FROM agents WHERE id=?3 AND status='running'))"
        ),
        (place.segment, place.stream_seq, &source),
        |r| r.get(0),
    )?;
    if inside {
        open.extend(
            req.running
                .iter()
                .filter(|t| !open.contains(t))
                .cloned()
                .collect::<Vec<_>>(),
        );
    }
    let lead: String = tx.query_row(
        &format!("SELECT {} FROM agents a WHERE a.id=?", forest::lead("a")),
        [&source],
        |r| r.get(0),
    )?;
    let place_of = forest::new(tx, &lead, json!({ "fork_of": source }))?;
    let child: AgentId = new_id("agt_");
    let root: i64 = tx.query_row(
        &format!("INSERT INTO segments(segment_uuid,created_at) VALUES(lower(hex(randomblob(16))),{NOW}) RETURNING segment_id"),
        [],
        |r| r.get(0),
    )?;
    tx.execute("INSERT INTO segment_paths VALUES(?1,?1,NULL)", [root])?;
    let choice = serde_json::to_string(&handoff::choice(tx, &source)?)?;
    tx.execute(
        &format!(
            "INSERT INTO agents(id,kind,workspace_id,project_id,head_segment_id,parent_agent_id,title,status,
               fork_from_agent_id,fork_at_seq,fork_reset_seq,model_config_json,
               origin_event_id,origin_seq,origin_ordinal,created_at,updated_at)
             SELECT ?1,'session',?2,project_id,?3,?8,title||' (fork)','idle',id,?4,?7,?5,?9,?10,?11,{NOW},{NOW}
             FROM agents WHERE id=?6"
        ),
        (
            child.to_string(),
            &workspace,
            root,
            req.at_seq,
            choice,
            &source,
            handoff::reset(tx, &source)?,
            &place_of.parent,
            &place_of.event,
            place_of.seq,
            place_of.ordinal,
        ),
    )?;
    let made = segment::fork(
        tx,
        &head,
        child,
        Some(place.segment),
        place.stream_seq,
        read,
    )?;
    // On the new Session only: a turn may be running on the source, whose stream stays as it is.
    let operation = record(
        tx,
        child,
        json!({
            "action": "fork", "at_seq": req.at_seq, "source_agent_id": req.session_id.agent(),
            "from": { "segment": made.source_segment, "stream_seq": made.through_stream_seq, "seq": req.at_seq },
            "to": { "segment": made.child_segment, "agent_id": child }, "code": req.code,
        }),
        &open,
    )?;
    let forked = Forked {
        session_id: child.into(),
        source_session_id: req.session_id,
        workspace_id: workspace.parse().map_err(|_| StoreError::Reconcile)?,
        operation_id: operation,
        at_seq: req.at_seq,
        open_tools: open,
        code: req.code.clone(),
    };
    session::receipt(tx, &caller, &req.idempotency_key, FORK, &digest, &forked)?;
    Ok(forked)
}

fn rewind(tx: &Transaction<'_>, caller: &StoreCaller, req: &SessionRewind) -> Result<Rewound> {
    let caller = session::caller_key(tx, caller)?;
    let (digest, prior) = done(tx, &caller, &req.idempotency_key, REWIND, &req.identity())?;
    if let Some(original) = prior {
        return Ok(original);
    }
    let id = req.session_id.agent().to_string();
    if archived(tx, &id)? {
        return Err(StoreError::ForkOnly(
            "part of its history was archived".into(),
        ));
    }
    let cut = preview(tx, req.session_id.agent(), req.point)?;
    let still: bool = tx.query_row(
        "SELECT status IN ('idle','error') AND path_version=? FROM agents WHERE id=? AND deleted_at IS NULL",
        (req.path_version, &id),
        |r| r.get(0),
    )?;
    if !still || cut.last_seq != req.last_seq {
        return Err(StoreError::Conflict);
    }
    if let Some(why) = cut.fork_only {
        return Err(StoreError::ForkOnly(why));
    }
    let mut operation = None;
    if req.chat {
        let place = locate(tx, req.session_id.agent(), req.point)?;
        let from = session::head(tx, req.session_id.agent())?;
        let new = segment::branch(
            tx,
            place.path,
            place.segment,
            place.stream_seq,
            segment::Archives::Unread,
        )?;
        let moved = tx.execute(
            &format!(
                "UPDATE agents SET head_segment_id=?,path_version=path_version+1,status='idle',updated_at={NOW}
                 WHERE id=? AND head_segment_id=? AND path_version=?"
            ),
            (new, &id, from.head_segment_id, from.path_version),
        )?;
        if moved != 1 {
            return Err(StoreError::Conflict);
        }
        // Every native session it had knows more than the Session now shows, so none is returned to.
        purge::invalidate_bindings(tx, &[req.session_id.agent()])?;
        queue::pause(tx, req.session_id.agent())?;
        let mut fields = json!({
            "action": "rewind", "at_seq": cut.at_seq,
            "from": { "segment": uuid(tx, from.head_segment_id)?, "stream_seq": from.stream_seq, "seq": cut.last_seq },
            "to": { "segment": uuid(tx, new)?, "source": uuid(tx, place.segment)?, "stream_seq": place.stream_seq },
            "code": req.code,
        });
        if let Some((undone, _)) = &place.undoes {
            fields["undoes"] = json!(undone);
        }
        operation = Some(record(tx, req.session_id.agent(), fields, &cut.open_tools)?);
    }
    let rewound = Rewound {
        session_id: req.session_id,
        operation_id: operation,
        at_seq: cut.at_seq,
        messages: cut.messages,
        open_tools: cut.open_tools,
        code: req.code.clone(),
    };
    session::receipt(tx, &caller, &req.idempotency_key, REWIND, &digest, &rewound)?;
    Ok(rewound)
}

/// The model starts over: from here on nothing older reaches it, and the same Task, Session and
/// run go on. Whatever was spent or tried so far still counts.
pub(super) fn reset(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &ContextReset,
) -> Result<ResetDone> {
    let caller = session::caller_key(tx, caller)?;
    let request = serde_json::to_value(req)?;
    let (digest, prior) = done(tx, &caller, &req.idempotency_key, RESET, &request)?;
    if let Some(original) = prior {
        return Ok(original);
    }
    if req.reason.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let id = req.agent_id.to_string();
    let task = req.task.as_ref();
    // A Bot has a boundary of its own; a delegated Session has only that of the Task bound to it.
    let at_rest: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id=?1 AND deleted_at IS NULL AND status IN ('idle','error')
           AND kind=CASE WHEN ?2 THEN 'session' ELSE 'bot' END)
         AND NOT EXISTS(SELECT 1 FROM physical_sessions WHERE agent_id=?1 AND status='delivering')",
        (&id, task.is_some()),
        |r| r.get(0),
    )?;
    if !at_rest {
        return Err(StoreError::Conflict);
    }
    if unseen(tx, &id)? || dispatch::unresolved(tx, &id)? {
        return Err(StoreError::Reconcile);
    }
    super::retry::effects_settled(tx, &id, task)?;
    let next = task.map(|t| next_attempt(tx, &id, t)).transpose()?;
    let (event, seq) = restart(
        tx,
        req.agent_id,
        next.as_ref(),
        req.previous_seq,
        &req.reason,
    )?;
    let reset = ResetDone {
        event_id: event,
        context_reset_seq: seq,
        task: next,
    };
    session::receipt(tx, &caller, &req.idempotency_key, RESET, &digest, &reset)?;
    Ok(reset)
}

/// Whether nobody saw how the Session's last turn ended. One that came through no queue leaves
/// nothing there to review.
pub(super) fn unseen(tx: &Connection, agent: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents a JOIN timeline_events s ON s.physical_session_id=a.active_physical_session_id
           JOIN timeline_events i ON i.id=s.causation_event_id AND i.kind='message.user'
           WHERE a.id=?1 AND a.status='error' AND s.kind='execution.observed' AND s.actor_kind='system' AND s.codec=0
             AND json_extract(s.payload_json,'$.outcome')='unknown')",
        [agent],
        |r| r.get(0),
    )?)
}

/// Write the boundary, for the attempt of the Task that goes on after it, and give up every
/// native session that knows what came before.
pub(super) fn restart(
    tx: &Transaction<'_>,
    agent: AgentId,
    task: Option<&DispatchTask>,
    previous_seq: i64,
    reason: &str,
) -> Result<(EventId, i64)> {
    let id = agent.to_string();
    let event: EventId = new_id("evt_");
    let what = json!({ "kind": "context.reset", "payload_json": {
        "reason": reason, "task": task, "previous_seq": previous_seq,
    }});
    let head = session::head(tx, agent)?;
    session::append(tx, head, vec![fact(event, ActorKind::System, what)?])?;
    let seq: i64 = tx.query_row(
        "SELECT seq FROM timeline_events WHERE id=?",
        [event.to_string()],
        |r| r.get(0),
    )?;
    let moved = match task {
        Some(t) => tx.execute(
            &format!("UPDATE work_items SET context_reset_seq=?1,updated_at={NOW} WHERE id=?2 AND bound_agent_id=?3 AND context_reset_seq=?4"),
            (seq, t.task_id.to_string(), &id, previous_seq),
        )?,
        None => tx.execute(
            &format!("UPDATE agents SET context_reset_seq=?1,updated_at={NOW} WHERE id=?2 AND context_reset_seq=?3"),
            (seq, &id, previous_seq),
        )?,
    };
    if moved != 1 {
        return Err(StoreError::Conflict);
    }
    // Every native session it had knows what came before, so none is returned to.
    purge::invalidate_bindings(tx, &[agent])?;
    tx.execute("UPDATE agents SET status='idle' WHERE id=?", [&id])?;
    queue::pause(tx, agent)?;
    super::gates::unstuck(tx, &id)?;
    Ok((event, seq))
}

/// End the attempt that `now` names and open the next one of the same run. Whoever still holds
/// the old one can no longer act for the run.
fn next_attempt(tx: &Transaction<'_>, agent: &str, now: &DispatchTask) -> Result<DispatchTask> {
    let number = |n: std::num::NonZeroU64| i64::try_from(n.get()).map_err(|_| StoreError::Conflict);
    let (generation, attempt) = (number(now.generation)?, number(now.attempt_no)?);
    let ended = tx.execute(
        &format!(
            "UPDATE run_attempts SET ended_at={NOW} WHERE run_id=?1 AND generation=?2 AND attempt_no=?3 AND ended_at IS NULL
             AND EXISTS(SELECT 1 FROM runs r JOIN work_items w ON w.id=r.task_id
               WHERE r.id=?1 AND r.generation=?2 AND r.attempt_no=?3 AND r.outcome IS NULL AND r.agent_id=?5
                 AND w.id=?4 AND w.bound_agent_id=?5 AND w.lifecycle IN ('open','completing'))"
        ),
        (&now.run_id, generation, attempt, now.task_id.to_string(), agent),
    )?;
    if ended != 1 {
        return Err(StoreError::Conflict);
    }
    let used_up: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_steps WHERE run_id=? AND kind='agent_turn' AND ended_at IS NULL AND attempts>=max_attempts)",
        [&now.run_id],
        |r| r.get(0),
    )?;
    if used_up {
        return Err(StoreError::BudgetExceeded);
    }
    let host: Option<String> = tx.query_row(
        "SELECT execution_host_id FROM run_attempts WHERE run_id=? AND attempt_no=?",
        (&now.run_id, attempt),
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE runs SET generation=generation+1,attempt_no=attempt_no+1 WHERE id=?",
        [&now.run_id],
    )?;
    // Its vendor session is the engine's to open, and nothing is sent before that.
    tx.execute(
        &format!("INSERT INTO run_attempts(run_id,attempt_no,execution_host_id,generation,reason,started_at) VALUES(?,?,?,?,'context_reset',{NOW})"),
        (&now.run_id, attempt + 1, host, generation + 1),
    )?;
    Ok(DispatchTask {
        generation: now.generation.saturating_add(1),
        attempt_no: now.attempt_no.saturating_add(1),
        ..now.clone()
    })
}

fn operations(db: &rusqlite::Connection, agent: AgentId) -> Result<Vec<OperationRecord>> {
    // By who it affected, not by the path shown now, or a rewind would hide what it undid.
    let mut query = db.prepare(
        "SELECT e.id,e.seq,e.agent_id,e.occurred_at,e.payload_json FROM timeline_events e
         WHERE e.agent_id IN (SELECT id FROM agents WHERE id=?1 OR fork_from_agent_id=?1)
           AND (e.kind='branch.created' OR e.kind='checkpoint') AND e.codec=0 AND e.payload_json->>'$.action' IS NOT 'dispatch'
           AND (e.agent_id=?1 OR json_extract(e.payload_json,'$.source_agent_id')=?1) ORDER BY e.seq",
    )?;
    let rows = query.query_map([agent.to_string()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get(1)?,
            r.get::<_, String>(2)?,
            r.get(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;
    rows.map(|row| {
        let (id, seq, agent, occurred_at, fields) = row?;
        Ok(OperationRecord {
            id: id.parse().map_err(|_| StoreError::Reconcile)?,
            seq,
            session_id: session::of(&agent)?,
            occurred_at,
            operation: serde_json::from_str(&fields)?,
        })
    })
    .collect()
}

impl BranchStore for StorePool {
    async fn preview_cut(&self, session: AgentId, point: CutPoint) -> StoreResult<Cut> {
        let pool = self.clone();
        blocking::unblock(move || {
            if let Some(cut) = look(&pool, session, |tx| preview(tx, session, point))? {
                return Ok(cut);
            }
            (pool.writer).transaction(None, move |tx| preview(tx, session, point))
        })
        .await
        .map_err(Into::into)
    }

    async fn forked(
        &self,
        caller: &StoreCaller,
        request: &SessionFork,
    ) -> StoreResult<Option<Forked>> {
        let (writer, caller, req) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                let caller = session::caller_key(tx, &caller)?;
                Ok(done(tx, &caller, &req.idempotency_key, FORK, &req.identity())?.1)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn rewound(
        &self,
        caller: &StoreCaller,
        request: &SessionRewind,
    ) -> StoreResult<Option<Rewound>> {
        let (writer, caller, req) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                let caller = session::caller_key(tx, &caller)?;
                Ok(done(tx, &caller, &req.idempotency_key, REWIND, &req.identity())?.1)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn fork_session(
        &self,
        caller: &StoreCaller,
        request: &SessionFork,
    ) -> StoreResult<Forked> {
        let (pool, caller, req) = (self.clone(), caller.clone(), request.clone());
        blocking::unblock(move || {
            let found = look(&pool, req.session_id.agent(), |tx| {
                let place = locate(tx, req.session_id.agent(), CutPoint::At(req.at_seq))?;
                let open = open_tools(tx, &place)?;
                Ok((place, open))
            });
            (pool.writer).transaction(None, move |tx| fork(tx, &caller, &req, found))
        })
        .await
        .map_err(Into::into)
    }

    async fn rewind_session(
        &self,
        caller: &StoreCaller,
        request: &SessionRewind,
    ) -> StoreResult<Rewound> {
        let (writer, caller, req) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || writer.transaction(None, move |tx| rewind(tx, &caller, &req)))
            .await
            .map_err(Into::into)
    }

    async fn reset_context(
        &self,
        caller: &StoreCaller,
        request: &ContextReset,
    ) -> StoreResult<ResetDone> {
        let (writer, caller, req) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || writer.transaction(None, move |tx| reset(tx, &caller, &req)))
            .await
            .map_err(Into::into)
    }

    async fn operations(&self, session: AgentId) -> StoreResult<Vec<OperationRecord>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| operations(db, session)))
            .await
            .map_err(Into::into)
    }
}
