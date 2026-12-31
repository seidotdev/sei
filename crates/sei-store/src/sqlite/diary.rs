//! Model reads project only bounded, authorized content from a single SQLite snapshot.
use super::{Result, StoreError, StorePool, scope, writer::Writer};
use rusqlite::{OptionalExtension, named_params};
use sei_types::{
    id::{AgentId, ProjectId},
    policy::{DiaryReadGrant, DiaryReadPolicy},
    schema::{DiaryChannel, ReadEvent, TrustRole},
    store::{DiaryEntry, DiaryPage, DiaryQuery, DiarySlice, ModelDiaryReader, SliceReader},
};
use std::{
    num::NonZeroU32,
    sync::{Arc, Weak},
};

/// A continuation belongs to this open store. It cannot be constructed from tool arguments.
#[derive(Clone, Debug)]
pub struct DiaryCursor {
    store: Weak<Writer>,
    reader: Reader,
    query: DiaryQuery,
    path_version: i64,
    segment: i64,
    stream_seq: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reader {
    Model(ModelDiaryReader),
    Slice(SliceReader),
}

pub(super) fn slice(
    pool: &StorePool,
    reader: SliceReader,
    mut query: DiaryQuery,
    limit: NonZeroU32,
) -> Result<DiarySlice> {
    if let SliceReader::Task { task, .. } = reader {
        query.task = Some(task);
    }
    // It goes back to the newest archive that was purged.
    let purged: Option<i64> = pool.read_in_own_transaction(|db| {
        let tx = db.unchecked_transaction()?;
        let (_, reset) = scope(&tx, Reader::Slice(reader), query.source, query.task)?;
        Ok(tx.query_row(
            "SELECT max(s.last_seq) FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
             JOIN session_seals s ON s.segment_id=p.member_id
             WHERE a.id=?1 AND s.purged_at IS NOT NULL AND s.last_seq>?2 AND (?3 IS NULL OR s.first_seq<?3)
               AND (p.end_seq IS NULL OR p.end_seq>s.last_stream_seq-s.event_count)",
            (
                query.source.to_string(),
                reset.max(query.after_seq.unwrap_or(0)),
                query.before_seq,
            ),
            |r| r.get(0),
        )?)
    })?;
    query.after_seq = query.after_seq.max(purged);
    let page = read(pool, Reader::Slice(reader), query, None, limit)?;
    Ok(DiarySlice {
        entries: page.entries,
        more: page.earlier.is_some(),
        purged: purged.is_some(),
    })
}

pub(super) fn event(
    pool: &StorePool,
    reader: SliceReader,
    source: AgentId,
    event: sei_types::id::EventId,
) -> Result<ReadEvent> {
    let found = pool.read_event(source, event)?;
    let found = found.ok_or(StoreError::Forbidden)?;
    if reader != SliceReader::Owner {
        let task = match reader {
            SliceReader::Task { task, .. } => Some(task),
            _ => None,
        };
        let ReadEvent::Current(current) = &found else {
            return Err(StoreError::Forbidden);
        };
        let here = DiaryQuery {
            source,
            task,
            subagent_key: None,
            after_seq: Some(current.seq - 1),
            before_seq: Some(current.seq + 1),
            from_unix_seconds: None,
            until_unix_seconds: None,
            words: Vec::new(),
        };
        // A model can open what the list shows it, and nothing else. Asked after the read, so
        // what was erased or reset meanwhile is not given out.
        let listed = read(pool, Reader::Slice(reader), here, None, NonZeroU32::MIN)?;
        if !listed.entries.iter().any(|entry| entry.id == event) {
            return Err(StoreError::Forbidden);
        }
    }
    Ok(found)
}

/// What a model can be shown at all.
const SPEAKS: &str = "e.kind IN ('message.user','message.assistant','tool.call','tool.result')";
/// An input nobody saw the end of may still be worked on. It is not shown to another model.
pub(super) const SETTLED: &str =
    "NOT (e.kind='message.user' AND EXISTS(SELECT 1 FROM timeline_events s
    WHERE s.segment_id=e.segment_id AND s.stream_seq>e.stream_seq AND s.causation_event_id=e.id
      AND s.kind='execution.observed' AND s.actor_kind='system' AND s.codec=0
      AND json_extract(s.payload_json,'$.outcome') IN ('unknown','not_run')))";
pub(super) const NOT_RECALLED: &str =
    "NOT EXISTS(SELECT 1 FROM agent_queue_items q WHERE q.agent_id=:source
    AND q.input_event_id=e.id AND q.status IN ('cancelled','recalled'))";

pub(super) fn page(
    pool: &StorePool,
    reader: ModelDiaryReader,
    query: DiaryQuery,
    cursor: Option<DiaryCursor>,
    limit: NonZeroU32,
) -> Result<DiaryPage<DiaryCursor>> {
    if reader.patrol
        || reader.role != TrustRole::Owner
        || !matches!(reader.channel, DiaryChannel::Cli | DiaryChannel::SeiUi)
    {
        return Err(StoreError::Forbidden);
    }
    read(pool, Reader::Model(reader), query, cursor, limit)
}

fn read(
    pool: &StorePool,
    reader: Reader,
    query: DiaryQuery,
    cursor: Option<DiaryCursor>,
    limit: NonZeroU32,
) -> Result<DiaryPage<DiaryCursor>> {
    let store = Arc::downgrade(&pool.writer.writer);
    if cursor
        .as_ref()
        .is_some_and(|c| !store.ptr_eq(&c.store) || reader != c.reader || query != c.query)
    {
        return Err(StoreError::Forbidden);
    }
    let lower = query.after_seq.unwrap_or(0);
    let ceilings = pool.read_in_own_transaction(|db|{
        let tx=db.unchecked_transaction()?;
        let (_,reset)=scope(&tx,reader,query.source,query.task)?;
        let mut q=tx.prepare_cached("SELECT DISTINCT s.last_seq FROM agents a
            JOIN segment_paths p ON p.segment_id=a.head_segment_id JOIN session_seals s ON s.segment_id=p.member_id
            WHERE a.id=?1 AND s.last_seq>?2 AND (?3 IS NULL OR s.first_seq<?3)
            AND (p.end_seq IS NULL OR p.end_seq>=s.last_stream_seq-s.event_count+1)
            ORDER BY s.last_seq DESC")?;
        Ok(q.query_map((query.source.to_string(),lower.max(reset),query.before_seq),|r|r.get::<_,i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    // Start with the hot suffix. Widen geometrically only while the page still
    // needs older entries. Each probe checks the current reader and reset again.
    let mut index = 0_usize;
    loop {
        let floor = ceilings.get(index).copied().unwrap_or(lower);
        let mut window = query.clone();
        window.after_seq = Some(floor);
        let selection = super::cold::Selection::Diary {
            reader,
            task: query.task,
            after: floor,
            before: query.before_seq,
            cursor: cursor.as_ref().map(|c| (c.segment, c.stream_seq)),
            path: cursor.as_ref().map(|c| c.path_version),
        };
        let mut page = super::cold::read(pool, query.source, selection, |tx, sealed| {
            read_snapshot(
                tx,
                store.clone(),
                reader,
                window.clone(),
                cursor.clone(),
                limit,
                sealed,
            )
        })?;
        if let Some(earlier) = page.earlier.as_mut() {
            earlier.query = query;
            return Ok(page);
        }
        if floor == lower {
            return Ok(page);
        }
        index = index.saturating_mul(2).saturating_add(1);
    }
}

pub(super) fn scope(
    tx: &rusqlite::Transaction<'_>,
    reader: Reader,
    source: AgentId,
    task: Option<sei_types::id::WorkItemId>,
) -> Result<(i64, i64)> {
    let reader = match reader {
        Reader::Model(reader) => reader,
        Reader::Slice(slice) => {
            let id = source.to_string();
            let reset = match slice {
                SliceReader::Owner => 0,
                SliceReader::Turn(turn) => {
                    super::session::fenced(tx, turn, source)?;
                    super::handoff::reset(tx, &id)?
                }
                SliceReader::Task { turn, task: about } => {
                    let turn = turn.to_string();
                    let bot = super::bots::speaking(tx, &turn)?;
                    let within = scope::of_turn(tx, &turn)?;
                    if !scope::shows(tx, within.as_deref(), &about.to_string())? {
                        return Err(StoreError::Forbidden);
                    }
                    let bot = bot.parse().map_err(|_| StoreError::Reconcile)?;
                    if task != Some(about) {
                        return Err(StoreError::Forbidden);
                    }
                    return granted(tx, bot, None, source, about);
                }
            };
            let version = tx
                .query_row(
                    "SELECT path_version FROM agents WHERE id=? AND deleted_at IS NULL",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            return match (version, task) {
                (Some(version), None) => Ok((version, reset)),
                _ => Err(StoreError::Forbidden),
            };
        }
    };
    match (reader.bot == source, task) {
        (true, None) => self_scope(tx, reader),
        (false, Some(task)) => granted(tx, reader.bot, reader.project, source, task),
        _ => Err(StoreError::Forbidden),
    }
}

fn granted(
    tx: &rusqlite::Transaction<'_>,
    bot: AgentId,
    project: Option<ProjectId>,
    source_session_id: AgentId,
    task_id: sei_types::id::WorkItemId,
) -> Result<(i64, i64)> {
    let grant = DiaryReadGrant {
        source_session_id,
        task_id,
    };
    // Whoever leads several that are asked the same could pass it on.
    if super::ways::hidden(tx, "")?.contains(&task_id.to_string()) {
        return Err(StoreError::Forbidden);
    }
    let scope = task_scope(tx, bot, project, grant)?;
    if !policy(tx, bot)?.diary_read_grants.contains(&grant) {
        return Err(StoreError::Forbidden);
    }
    Ok(scope)
}

/// Turns that runs of the Task took, and of no other. A Session can serve several Tasks.
fn turns_of(tx: &rusqlite::Transaction<'_>, task: &str) -> Result<String> {
    const TURNS: &str = "SELECT t.physical_session_id AS turn,r.task_id FROM runs r JOIN run_attempts t ON t.run_id=r.id
        UNION SELECT s.result_json->>'$.turn',r.task_id FROM runs r JOIN run_steps s ON s.run_id=r.id";
    Ok(tx.query_row(
        &format!(
            "WITH its(id) AS (SELECT id FROM work_items WHERE bound_agent_id=(SELECT bound_agent_id FROM work_items WHERE id=?1)),
               turns(turn,task) AS (SELECT * FROM ({TURNS}) WHERE task_id IN (SELECT id FROM its))
             SELECT json_group_array(turn) FROM (SELECT turn FROM turns WHERE turn IS NOT NULL
               GROUP BY turn HAVING min(task)=?1 AND max(task)=?1)"
        ),
        [task],
        |r| r.get(0),
    )?)
}

fn read_snapshot(
    tx: &rusqlite::Transaction<'_>,
    store: Weak<Writer>,
    reader: Reader,
    query: DiaryQuery,
    cursor: Option<DiaryCursor>,
    limit: NonZeroU32,
    sealed: bool,
) -> Result<DiaryPage<DiaryCursor>> {
    let (path_version, reset) = scope(tx, reader, query.source, query.task)?;
    let source = query.source.to_string();
    if cursor
        .as_ref()
        .is_some_and(|c| c.path_version != path_version)
    {
        return Err(StoreError::Conflict);
    }
    let count = limit.get().min(32);
    // Each form uses its matching partial index, even when most events are on subagent streams.
    let (index, stream) = if query.subagent_key.is_some() {
        ("idx_timeline_subagent_events", "e.subagent_key=:subagent")
    } else {
        (
            "idx_timeline_root_events",
            "e.subagent_key IS NULL AND :subagent IS NULL",
        )
    };
    let index = if sealed {
        String::new()
    } else {
        format!("INDEXED BY {index}")
    };
    // A dispatched input records the exact event ID. A turn or physical Session can span Tasks.
    let turns = match query.task {
        Some(task) => turns_of(tx, &task.to_string())?,
        None => "[]".into(),
    };
    let attribution = if query.task.is_some() {
        "e.physical_session_id IN (SELECT value FROM json_each(:turns))
           AND NOT EXISTS(SELECT 1 FROM agent_queue_items q WHERE q.input_event_id=e.id)
         OR e.kind='message.user' AND e.actor_kind='user' AND e.acts_for_role<>'unknown'
         AND EXISTS(SELECT 1 FROM agent_queue_items q WHERE q.input_event_id=e.id
             AND q.agent_id=:source AND q.target_task_id=:task AND q.status='dispatched')
         AND NOT EXISTS(SELECT 1 FROM agent_queue_items q WHERE q.input_event_id=e.id
             AND (q.agent_id<>:source OR q.target_task_id IS NOT :task OR q.status<>'dispatched'))"
    } else {
        ":task IS NULL AND :turns='[]'"
    };
    // A Session that was forked owns none of the events before the fork; its path bounds them.
    let (whose, settled) = match reader {
        Reader::Model(_) => ("e.agent_id=:source", "1"),
        Reader::Slice(SliceReader::Owner) => ("1", "1"),
        Reader::Slice(SliceReader::Turn(_)) => ("1", SETTLED),
        Reader::Slice(SliceReader::Task { .. }) => ("e.agent_id=:source", SETTLED),
    };
    // Only what the Bot said and heard about the same.
    let within = match reader {
        Reader::Slice(SliceReader::Turn(turn)) => scope::of_turn(tx, &turn.to_string())?,
        _ => None,
    };
    let held = scope::held("e.physical_session_id", ":within");
    let words = serde_json::to_string(&query.words)?;
    let unconfirmed = super::dispatch::UNCONFIRMED_INPUT;
    let positions = super::dispatch::retry_positions("SELECT :segment");
    let sql = format!(
        "{positions} SELECT e.seq,e.id,substr(e.occurred_at,1,64),e.kind,
             CASE e.kind WHEN 'tool.call' THEN substr(rtrim(json_extract(e.payload_json,'$.tool_name')||' '
                  ||coalesce(json_extract(e.payload_json,'$.input.command'),json_extract(e.payload_json,'$.input.file_path'),
                    json_extract(e.payload_json,'$.input.path'),'')),1,161)
                WHEN 'tool.result' THEN CASE json_extract(e.payload_json,'$.is_error') WHEN 1 THEN 'failed' ELSE 'finished' END
                  ||coalesce(', exit code '||json_extract(e.payload_json,'$.exit_code'),'')
                  ||coalesce(', '||json_extract(e.payload_json,'$.byte_length')||' bytes','')
                ELSE substr(json_extract(e.payload_json,'$.text'),1,1025) END,
             e.channel,e.acts_for_role,e.actor_kind,e.stream_seq
         FROM timeline_events e {index}
         WHERE e.segment_id=:segment AND e.stream_seq BETWEEN :first AND :end_seq AND {whose}
           AND ({attribution}) AND NOT ({unconfirmed}) AND {settled} AND e.seq>:after AND (:before IS NULL OR e.seq<:before)
           AND e.codec=0 AND e.schema_version=1 AND {stream}
           AND {SPEAKS} AND {held}
           AND NOT EXISTS(SELECT 1 FROM json_each(:words) w WHERE e.kind LIKE 'tool.%'
               OR instr(lower(json_extract(e.payload_json,'$.text')),lower(w.value))=0)
           AND (:start IS NULL OR unixepoch(e.occurred_at)>=:start)
           AND (:end IS NULL OR unixepoch(e.occurred_at)<:end)
           AND {NOT_RECALLED}
         ORDER BY e.stream_seq DESC LIMIT :limit"
    );
    let mut stmt = tx.prepare_cached(&sql)?;
    // A fork fixes its ancestor prefix before creating its new segment. Visit newest first.
    let mut path = tx.prepare_cached(
        "SELECT p.member_id,p.end_seq FROM agents b JOIN segment_paths p ON p.segment_id=b.head_segment_id
         WHERE b.id=?1 AND p.member_id<=?2 ORDER BY p.member_id DESC"
    )?;
    let mut segments = path.query((&source, cursor.as_ref().map_or(i64::MAX, |c| c.segment)))?;
    let mut bytes = 2; // JSON array delimiters
    let mut entries = Vec::new();
    let mut has_more = false;
    let mut last = None;
    'path: while let Some(bounds) = segments.next()? {
        let segment = bounds.get::<_, i64>(0)?;
        let mut end_seq = bounds.get::<_, Option<i64>>(1)?.unwrap_or(i64::MAX);
        if let Some(c) = cursor.as_ref().filter(|c| c.segment == segment) {
            end_seq = end_seq.min(c.stream_seq - 1);
        }
        let after = reset.max(query.after_seq.unwrap_or(0));
        let Some(first) = first_after(tx, segment, end_seq, after)? else {
            continue;
        };
        let mut rows = stmt.query(named_params! {
            ":source": source, ":task":query.task.map(|id| id.to_string()), ":segment": segment, ":end_seq": end_seq,
            ":first": first, ":after": after, ":before": query.before_seq,
            ":subagent": query.subagent_key, ":start": query.from_unix_seconds,
            ":end": query.until_unix_seconds, ":words": words, ":limit": count + 1, ":turns": turns, ":within": within
        })?;
        while let Some(row) = rows.next()? {
            if entries.len() == count as usize {
                has_more = true;
                break 'path;
            }
            let kind: String = row.get(3)?;
            let mut text: String = row.get(4)?;
            let chars = if kind == "tool.call" {
                text = text.replace(char::is_control, " ");
                160
            } else {
                1024
            };
            let cut = text.char_indices().nth(chars).map(|(index, _)| index);
            if let Some(index) = cut {
                text.truncate(index);
            }
            let tag = |column| -> rusqlite::Result<serde_json::Value> {
                Ok(serde_json::Value::String(row.get(column)?))
            };
            let entry = DiaryEntry {
                seq: row.get(0)?,
                id: row
                    .get::<_, String>(1)?
                    .parse()
                    .map_err(|_| StoreError::InvalidEvent)?,
                occurred_at: row.get(2)?,
                kind,
                channel: serde_json::from_value(tag(5)?)?,
                acts_for_role: serde_json::from_value(tag(6)?)?,
                actor_kind: serde_json::from_value(tag(7)?)?,
                text,
                truncated: cut.is_some(),
            };
            bytes += serde_json::to_vec(&entry)?.len() + usize::from(!entries.is_empty());
            if bytes > 16 * 1024 {
                has_more = true;
                break 'path;
            }
            last = Some((segment, row.get::<_, i64>(8)?));
            entries.push(entry);
        }
    }
    let earlier = last
        .filter(|_| has_more)
        .map(|(segment, stream_seq)| DiaryCursor {
            store,
            reader,
            query,
            path_version,
            segment,
            stream_seq,
        });
    Ok(DiaryPage { entries, earlier })
}

/// Global sequence increases with stream position. Find the first position above the reset
/// without scanning old rows. A missing position can occur when a cold range leaves SQLite.
fn first_after(
    tx: &rusqlite::Transaction<'_>,
    segment: i64,
    end: i64,
    after: i64,
) -> Result<Option<i64>> {
    if after == 0 {
        return Ok(Some(1));
    }
    let mut probe = tx.prepare_cached(
        "SELECT stream_seq,seq FROM timeline_events WHERE segment_id=? AND stream_seq<=?
         ORDER BY stream_seq DESC LIMIT 1",
    )?;
    let mut at = |position: i64| {
        probe
            .query_row((segment, position), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .optional()
    };
    let Some((mut high, newest)) = at(end)? else {
        return Ok(None);
    };
    if newest <= after {
        return Ok(None);
    }
    let mut low = 1;
    while low < high {
        let mid = low + (high - low) / 2;
        if at(mid)?.is_some_and(|(_, seq)| seq > after) {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    Ok(Some(low))
}

fn self_scope(tx: &rusqlite::Transaction<'_>, reader: ModelDiaryReader) -> Result<(i64, i64)> {
    tx.query_row(
        "SELECT b.path_version,b.context_reset_seq FROM agents b
        LEFT JOIN projects p ON p.id=b.project_id
        WHERE b.id=?1 AND b.kind='bot' AND b.deleted_at IS NULL AND b.status<>'archived'
        AND ((b.bot_role='project_coordinator' AND p.id IS NOT NULL AND p.archived_at IS NULL
          AND p.deleted_at IS NULL AND (?2 IS NULL OR p.id=?2))
          OR (b.bot_role='specialist' AND ?2 IS NULL))",
        (
            reader.bot.to_string(),
            reader.project.map(|p| p.to_string()),
        ),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or(StoreError::Forbidden)
}

fn task_scope(
    tx: &rusqlite::Transaction<'_>,
    reader: AgentId,
    project: Option<ProjectId>,
    grant: DiaryReadGrant,
) -> Result<(i64, i64)> {
    tx.query_row(&format!("SELECT s.path_version,max(t.context_reset_seq,b.context_reset_seq,s.fork_reset_seq)
        FROM agents s JOIN workspaces w ON w.id=s.workspace_id JOIN projects p ON p.id=w.project_id
        JOIN work_items t ON t.bound_agent_id=s.id JOIN agents b ON b.id=t.owner_agent_id
        WHERE s.id=?1 AND s.kind='session' AND s.deleted_at IS NULL
          AND (s.project_id IS NULL OR s.project_id=p.id) AND w.deleted_at IS NULL
          AND p.deleted_at IS NULL AND p.archived_at IS NULL AND (?2 IS NULL OR p.id=?2)
          AND t.id=?3 AND t.kind='task' AND t.project_id=p.id AND t.goal_id IS s.goal_id
          AND (t.workspace_id IS NULL OR t.workspace_id=w.id) AND s.legacy_isolated=0 AND b.id={}
          AND b.id=?4 AND b.kind='bot' AND b.deleted_at IS NULL AND b.status<>'archived'
          AND ((b.bot_role='project_coordinator' AND b.project_id=p.id) OR
            (b.bot_role='specialist' AND EXISTS(SELECT 1 FROM bot_projects m WHERE m.bot_id=b.id AND m.project_id=p.id)))", super::forest::root("s")),
        (grant.source_session_id.to_string(),project.map(|p|p.to_string()),grant.task_id.to_string(),reader.to_string()),
        |row| Ok((row.get(0)?,row.get(1)?))).optional()?.ok_or(StoreError::Forbidden)
}

pub(super) fn policy(tx: &rusqlite::Transaction<'_>, reader: AgentId) -> Result<DiaryReadPolicy> {
    let json: Option<String> = tx.query_row(
        "SELECT diary_read_grants_json FROM agents WHERE id=? AND kind='bot' AND deleted_at IS NULL
         AND bot_role IN ('project_coordinator','specialist')",
        [reader.to_string()], |r| r.get(0)).optional()?.ok_or(StoreError::Forbidden)?;
    let Some(json) = json else {
        return Ok(DiaryReadPolicy::default());
    };
    let policy: DiaryReadPolicy = serde_json::from_str(&json).map_err(|_| StoreError::Forbidden)?;
    let unique: std::collections::HashSet<_> = policy.diary_read_grants.iter().collect();
    if policy.revision == 0 || unique.len() != policy.diary_read_grants.len() {
        return Err(StoreError::Forbidden);
    }
    Ok(policy)
}

pub(super) fn set_grants(
    tx: &rusqlite::Transaction<'_>,
    reader: AgentId,
    expected: u64,
    grants: &[DiaryReadGrant],
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for grant in grants {
        if !seen.insert(*grant) {
            return Err(StoreError::InvalidEvent);
        }
        task_scope(tx, reader, None, *grant)?;
    }
    let previous = policy(tx, reader)?;
    if previous.revision != expected {
        return Err(StoreError::Conflict);
    }
    // Keep the revision after revocation, so an old issuance cannot recreate a removed grant.
    let next = DiaryReadPolicy {
        revision: expected.checked_add(1).ok_or(StoreError::Conflict)?,
        diary_read_grants: grants.to_vec(),
    };
    let changed = tx.execute(
        "UPDATE agents SET diary_read_grants_json=?1
        WHERE id=?2 AND deleted_at IS NULL AND status<>'archived'",
        (serde_json::to_string(&next)?, reader.to_string()),
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(StoreError::Conflict)
    }
}
