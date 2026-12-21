//! Model reads project only bounded, authorized content from a single SQLite snapshot.
use super::{Result, StoreError, StorePool, writer::Writer};
use rusqlite::{OptionalExtension, named_params};
use sei_types::{
    schema::{DiaryChannel, TrustRole},
    store::{DiaryEntry, DiaryPage, DiaryQuery, ModelDiaryReader},
};
use std::{
    num::NonZeroU32,
    sync::{Arc, Weak},
};

/// A continuation belongs to this open store. It cannot be constructed from tool arguments.
#[derive(Clone, Debug)]
pub struct DiaryCursor {
    store: Weak<Writer>,
    reader: ModelDiaryReader,
    query: DiaryQuery,
    path_version: i64,
    segment: i64,
    stream_seq: i64,
}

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
        || reader.bot != query.source
        || query.task.is_some()
    {
        return Err(StoreError::Forbidden);
    }
    let store = Arc::downgrade(&pool.writer);
    if cursor
        .as_ref()
        .is_some_and(|c| !store.ptr_eq(&c.store) || reader != c.reader || query != c.query)
    {
        return Err(StoreError::Forbidden);
    }
    pool.read(|db| {
        let tx = db.unchecked_transaction()?;
        read_snapshot(&tx, store, reader, query, cursor, limit)
    })
}

fn read_snapshot(
    tx: &rusqlite::Transaction<'_>,
    store: Weak<Writer>,
    reader: ModelDiaryReader,
    query: DiaryQuery,
    cursor: Option<DiaryCursor>,
    limit: NonZeroU32,
) -> Result<DiaryPage<DiaryCursor>> {
    let bot = reader.bot.to_string();
    let (path_version, reset): (i64, i64) = tx
        .query_row(
            "SELECT b.path_version,b.context_reset_seq FROM agents b LEFT JOIN projects p ON p.id=b.project_id
             WHERE b.id=?1 AND b.kind='bot' AND b.deleted_at IS NULL AND b.status<>'archived'
             AND NOT EXISTS(SELECT 1 FROM rpc_idempotency_receipts
                 WHERE kind='purge_outbox' AND state='pending')
             AND ((b.bot_role='project_coordinator' AND p.id IS NOT NULL
                 AND p.archived_at IS NULL AND p.deleted_at IS NULL AND (?2 IS NULL OR p.id=?2))
               OR (b.bot_role='specialist' AND ?2 IS NULL))",
            (&bot, reader.project.map(|p| p.to_string())),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(StoreError::Forbidden)?;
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
    let sql = format!(
        "SELECT e.seq,e.id,substr(e.occurred_at,1,64),e.kind,
             CASE e.kind WHEN 'tool.call' THEN substr(json_extract(e.payload_json,'$.tool_name'),1,161)
                WHEN 'tool.result' THEN CASE json_extract(e.payload_json,'$.is_error') WHEN 1 THEN 'failed' ELSE 'finished' END
                ELSE substr(json_extract(e.payload_json,'$.text'),1,1025) END,
             e.channel,e.acts_for_role,e.actor_kind,e.stream_seq
         FROM timeline_events e INDEXED BY {index}
         WHERE e.segment_id=:segment AND e.stream_seq BETWEEN :first AND :end_seq AND e.agent_id=:bot
           AND e.seq>:after AND (:before IS NULL OR e.seq<:before)
           AND e.codec=0 AND e.schema_version=1 AND {stream}
           AND e.kind IN ('message.user','message.assistant','tool.call','tool.result')
           AND (:start IS NULL OR unixepoch(e.occurred_at)>=:start)
           AND (:end IS NULL OR unixepoch(e.occurred_at)<:end)
           AND NOT EXISTS(SELECT 1 FROM agent_queue_items q WHERE q.agent_id=:bot
               AND q.input_event_id=e.id AND q.status IN ('cancelled','recalled'))
         ORDER BY e.stream_seq DESC LIMIT :limit"
    );
    let mut stmt = tx.prepare_cached(&sql)?;
    // A fork fixes its ancestor prefix before creating its new segment. Visit newest first.
    let mut path = tx.prepare_cached(
        "SELECT p.member_id,p.end_seq FROM agents b JOIN segment_paths p ON p.segment_id=b.head_segment_id
         WHERE b.id=?1 AND p.member_id<=?2 ORDER BY p.member_id DESC"
    )?;
    let mut segments = path.query((&bot, cursor.as_ref().map_or(i64::MAX, |c| c.segment)))?;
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
            ":bot": bot, ":segment": segment, ":end_seq": end_seq,
            ":first": first, ":after": after, ":before": query.before_seq,
            ":subagent": query.subagent_key, ":start": query.from_unix_seconds,
            ":end": query.until_unix_seconds, ":limit": count + 1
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
