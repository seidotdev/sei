//! Conversations that come from, or go to, a vendor CLI's own session file.
use super::{
    Result, StoreError, StorePool, branch, cold, diary, dispatch, forest, group_commit, handoff,
    project::{NOW, new_id},
    session, upcast,
};
use rusqlite::{OptionalExtension, Transaction, named_params};
use sei_types::{
    event::EventContent,
    id::{AgentId, EventId},
    schema::{ActorKind, ReadEvent, TrustRole},
    store::{
        Conversation, Imported, NativeStore, NewEvent, SessionImport, SliceReader, StoreCaller,
        StoreResult,
    },
    transcript::{self, Provenance, Target},
};
use serde_json::{Value, json};

const IMPORT: &str = "agent.import_native";
/// One transaction writes a whole import, and other writes wait for it.
const MAX_EVENTS: usize = 50_000;
/// Most stored text read for one export.
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// An imported record says what happened elsewhere. It speaks for nobody here.
fn record(event: transcript::Event) -> Result<NewEvent> {
    let at = (event.provenance.as_ref()).and_then(|p| p.timestamp.as_deref()?.parse().ok());
    let at: jiff::Timestamp = at.unwrap_or_else(jiff::Timestamp::now);
    let content = transcript::import(event).map_err(|_| StoreError::InvalidEvent)?;
    let fact = branch::fact(
        new_id("evt_"),
        ActorKind::External,
        serde_json::to_value(content)?,
    )?;
    Ok(NewEvent {
        acts_for_role: TrustRole::Unknown,
        occurred_at: at.to_string(),
        ..fact
    })
}

fn import(tx: &Transaction<'_>, caller: &StoreCaller, new: SessionImport) -> Result<Imported> {
    let caller = session::caller_key(tx, caller)?;
    let (digest, prior) = branch::done(tx, &caller, &new.idempotency_key, IMPORT, &new.request)?;
    if let Some(original) = prior {
        return Ok(original);
    }
    if new.events.is_empty() || new.title.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    if new.events.len() > MAX_EVENTS {
        return Err(StoreError::ConversationTooLarge);
    }
    // The vendor's file of a Session Sei runs still holds what was erased here.
    let here: Option<String> = tx
        .query_row(
            "SELECT agent_id FROM physical_sessions WHERE native_session_id=?1 LIMIT 1",
            [&new.native_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(here) = here {
        return Err(StoreError::AlreadyHere(session::of(&here)?.to_string()));
    }
    let bot: String = tx
        .query_row(
            "SELECT b.id FROM workspaces w JOIN projects p ON p.id=w.project_id AND p.deleted_at IS NULL
             JOIN agents b ON b.kind='bot' AND b.deleted_at IS NULL AND b.status<>'archived'
               AND CASE WHEN ?2 IS NULL THEN b.project_id=p.id AND b.bot_role='project_coordinator'
                 ELSE b.id=?2 AND (b.project_id=p.id OR EXISTS(SELECT 1 FROM bot_projects m WHERE m.bot_id=b.id AND m.project_id=p.id)) END
             WHERE w.id=?1 AND w.archived_at IS NULL AND w.deleted_at IS NULL",
            (new.workspace_id.to_string(), new.bot.map(|b| b.to_string())),
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    let place = forest::new(tx, &bot, json!({}))?;
    let child: AgentId = new_id("agt_");
    let root: i64 = tx.query_row(
        &format!("INSERT INTO segments(segment_uuid,created_at) VALUES(lower(hex(randomblob(16))),{NOW}) RETURNING segment_id"),
        [],
        |r| r.get(0),
    )?;
    tx.execute("INSERT INTO segment_paths VALUES(?1,?1,NULL)", [root])?;
    tx.execute(
        &format!(
            "INSERT INTO agents(id,kind,workspace_id,project_id,head_segment_id,parent_agent_id,title,status,
               model_config_json,origin_event_id,origin_seq,origin_ordinal,created_at,updated_at)
             SELECT ?1,'session',w.id,w.project_id,?2,?6,?3,'idle',?4,?7,?8,?9,{NOW},{NOW} FROM workspaces w WHERE w.id=?5"
        ),
        (
            child.to_string(),
            root,
            new.title.trim(),
            serde_json::to_string(&new.choice)?,
            new.workspace_id.to_string(),
            &place.parent,
            &place.event,
            place.seq,
            place.ordinal,
        ),
    )?;
    let operation: EventId = new_id("evt_");
    let events = new.events.len() as u64;
    // The person who asked is its author, and thereby the one who controls the Session.
    let asked = json!({ "kind": "branch.created", "payload_json": {
        "action": "import", "operator": handoff::LOCAL_OWNER, "source": new.source, "events": events,
    } });
    let mut batch = vec![branch::fact(operation, ActorKind::User, asked)?];
    let mut bytes = 0;
    for event in new.events {
        let event = record(event)?;
        let size = serde_json::to_vec(&event)?.len();
        // A result stays with its call, unless both together are more than a batch may hold.
        let most = match event.content {
            EventContent::ToolResult { .. } => (group_commit::MAX_BATCH_EVENTS, 15),
            _ => (group_commit::MAX_BATCH_EVENTS - 1, 8),
        };
        if batch.len() >= most.0 || bytes + size > group_commit::MAX_BATCH_BYTES / 16 * most.1 {
            session::append(tx, session::head(tx, child)?, std::mem::take(&mut batch))?;
            bytes = 0;
        }
        bytes += size;
        batch.push(event);
    }
    session::append(tx, session::head(tx, child)?, batch)?;
    let imported = Imported {
        session_id: child.into(),
        workspace_id: new.workspace_id,
        operation_id: operation,
        events,
        source: new.source,
    };
    session::receipt(
        tx,
        &caller,
        &new.idempotency_key,
        IMPORT,
        &digest,
        &imported,
    )?;
    Ok(imported)
}

fn count(conversation: &mut Conversation, what: &str, n: u64) {
    if n > 0 {
        *(conversation.loss.dropped.entry(what.to_owned())).or_default() += n;
    }
}

fn conversation(tx: &Transaction<'_>, agent: AgentId) -> Result<Conversation> {
    let id = agent.to_string();
    let own = format!(
        "FROM agent_events e WHERE e.agent_id=:source AND e.segment_id=:segment AND e.stream_seq<=:end AND {}
        AND e.subagent_key IS NULL AND (e.kind LIKE 'message.%'
          OR e.kind IN ('tool.call','tool.result','compaction','context','provider.unhandled'))",
        handoff::after_reset("e")
    );
    let shown = format!(
        "NOT ({}) AND {} AND {}",
        dispatch::UNCONFIRMED_INPUT,
        diary::SETTLED,
        diary::NOT_RECALLED
    );
    let positions = dispatch::retry_positions("SELECT :segment");
    let mut shown_ones = tx.prepare(&format!(
        "{positions} SELECT * {own} AND {shown} ORDER BY e.stream_seq"
    ))?;
    let mut hidden = tx.prepare(&format!(
        "{positions} SELECT count(*) {own} AND NOT ({shown})"
    ))?;
    let path = tx
        .prepare(
            "SELECT p.member_id,coalesce(p.end_seq,9223372036854775807) FROM agents a
             JOIN segment_paths p ON p.segment_id=a.head_segment_id WHERE a.id=? ORDER BY p.member_id",
        )?
        .query_map([&id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, i64)>>>()?;
    let mut all = Conversation::default();
    let mut bytes = 0;
    for (segment, end) in path {
        let of = named_params! { ":segment": segment, ":end": end, ":source": id };
        let left: i64 = hidden.query_row(of, |r| r.get(0))?;
        count(&mut all, "unsettled_input", left as u64);
        let mut rows = shown_ones.query(of)?;
        while let Some(row) = rows.next()? {
            bytes += row.get_ref("payload_json")?.as_str().map_or(0, str::len);
            if bytes > MAX_BYTES {
                return Err(StoreError::ConversationTooLarge);
            }
            let ReadEvent::Current(event) = upcast::decode(row)? else {
                count(&mut all, "from_a_newer_version", 1);
                continue;
            };
            if event.codec != 0 {
                count(&mut all, "erased", 1);
                continue;
            }
            let content: EventContent = serde_json::from_value(
                json!({ "kind": event.kind, "payload_json": event.payload_json }),
            )?;
            match transcript::project(&content, Target::Archive) {
                Ok(mut said) => {
                    let from = said.provenance.get_or_insert(Provenance {
                        record_index: 0,
                        block_index: None,
                        source_id: None,
                        record_type: None,
                        harness: None,
                        source_session: None,
                        message_group: None,
                        protocol: None,
                        timestamp: None,
                    });
                    from.timestamp.get_or_insert(event.occurred_at);
                    all.events.push(said);
                }
                Err(loss) => {
                    for (what, n) in loss.dropped {
                        count(&mut all, &what, n);
                    }
                }
            }
        }
    }
    Ok(all)
}

impl NativeStore for StorePool {
    async fn imported(
        &self,
        caller: &StoreCaller,
        key: &str,
        request: &Value,
    ) -> StoreResult<Option<Imported>> {
        let (writer, caller) = (self.writer.clone(), caller.clone());
        let (key, request) = (key.to_owned(), request.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                let caller = session::caller_key(tx, &caller)?;
                Ok(branch::done(tx, &caller, &key, IMPORT, &request)?.1)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn import_session(
        &self,
        caller: &StoreCaller,
        new: SessionImport,
    ) -> StoreResult<Imported> {
        let (writer, caller) = (self.writer.clone(), caller.clone());
        blocking::unblock(move || writer.transaction(None, move |tx| import(tx, &caller, new)))
            .await
            .map_err(Into::into)
    }

    async fn conversation(&self, session: AgentId) -> StoreResult<Conversation> {
        let pool = self.clone();
        blocking::unblock(move || {
            let all = cold::Selection::Diary {
                reader: diary::Reader::Slice(SliceReader::Owner),
                task: None,
                path: None,
                after: 0,
                before: None,
                cursor: None,
            };
            cold::read(&pool, session, all, |tx, _| conversation(tx, session))
        })
        .await
        .map_err(Into::into)
    }
}
