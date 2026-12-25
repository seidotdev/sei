mod pack;
use super::{Result, StoreError, StorePool};
pub(super) use pack::{address, columns};
use pack::{import, install_payload_reader, open_pack};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sei_types::id::{AgentId, EventId};
use std::path::Path;

#[derive(Clone, Copy)]
pub(super) enum Selection {
    Page {
        segment: i64,
        cursor: i64,
        end: i64,
        path_version: i64,
        limit: u32,
    },
    Event(EventId),
    Diary {
        reader: super::diary::Reader,
        task: Option<sei_types::id::WorkItemId>,
        path: Option<i64>,
        after: i64,
        before: Option<i64>,
        cursor: Option<(i64, i64)>,
    },
    /// The whole path of the Session, for whoever may already see all of it.
    All,
}

impl Selection {
    /// Whether payloads stay in their pack until they are asked for.
    fn wide(self) -> bool {
        matches!(self, Self::Diary { .. } | Self::All)
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Seal {
    pub owner: String,
    pub segment: i64,
    pub first: i64,
    pub last: i64,
    /// The last position in the segment.
    pub end: i64,
    pub events: i64,
    pub steps: i64,
    pub signals: i64,
    pub key: String,
    pub len: u64,
    pub hash: String,
    pub max_version: i64,
}

fn catalog(tx: &Transaction<'_>, agent: AgentId, selection: Selection) -> Result<Vec<Seal>> {
    if tx.prepare_cached("SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND state='pending' LIMIT 1")?.exists([])? {
        return Err(StoreError::Forbidden);
    }
    let reset = if let Selection::Diary {
        reader,
        task,
        path,
        after,
        ..
    } = selection
    {
        let (version, reset) = super::diary::scope(tx, reader, agent, task)?;
        if path.is_some_and(|v| v != version) {
            return Err(StoreError::Conflict);
        }
        Some(reset.max(after))
    } else {
        None
    };
    let agent = agent.to_string();
    let (segment, start, end, seq, frozen) = match selection {
        Selection::Page {
            segment,
            cursor,
            end,
            path_version,
            limit,
        } => {
            if cursor > end || !tx.prepare_cached("SELECT 1 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
                WHERE a.id=? AND a.deleted_at IS NULL AND a.path_version=? AND p.member_id=? AND (p.end_seq IS NULL OR p.end_seq>=?)")?
                .exists(params![agent,path_version,segment,end])? {
                return Err(StoreError::Conflict);
            }
            (
                Some(segment),
                // An archive that ends at the cursor holds nothing of the page.
                cursor + 1,
                end.min(cursor.saturating_add(i64::from(limit))),
                None,
                Some(end),
            )
        }
        Selection::Diary { .. } | Selection::All => (None, 1, i64::MAX, None, None),
        Selection::Event(id) => {
            let position = tx.query_row("SELECT e.segment_id,e.stream_seq,e.seq FROM main.agent_events e JOIN agents a ON a.id=e.agent_id
                WHERE a.id=? AND a.deleted_at IS NULL AND e.id=?", (&agent,id.to_string()), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            match position {
                Some((segment, position, seq)) => {
                    (Some(segment), position, position, Some(seq), None)
                }
                None => (None, 1, i64::MAX, None::<i64>, None),
            }
        }
    };
    let mut q=tx.prepare_cached("SELECT s.agent_id,s.segment_id,s.first_seq,s.last_seq,s.last_stream_seq,s.event_count,s.step_count,
        s.signal_count,s.blob_key,s.byte_len,s.sha256,s.max_schema_version,s.purged_at IS NOT NULL,s.schema_version,
        EXISTS(SELECT 1 FROM agents owner JOIN agents parent ON parent.id=owner.parent_agent_id
            WHERE owner.id=s.agent_id AND owner.kind='session' AND parent.kind='bot' AND owner.head_segment_id=s.segment_id)
        ,((?6 IS NULL OR s.last_seq>?6) AND (
            (s.last_stream_seq>=?3 AND s.last_stream_seq-s.event_count+1<=min(?4,coalesce(p.end_seq,?4)))
            OR (?5 IS NOT NULL AND ?5 BETWEEN s.first_seq AND s.last_seq)
            OR (?7 IS NOT NULL AND ?7 BETWEEN s.last_stream_seq-s.event_count+1 AND s.last_stream_seq-1)))
        FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id JOIN session_seals s ON s.segment_id=p.member_id
        WHERE a.id=?1 AND a.deleted_at IS NULL AND (?2 IS NULL OR s.segment_id=?2)
        ORDER BY s.segment_id,s.last_stream_seq")?;
    let mut rows = q.query(params![agent, segment, start, end, seq, reset, frozen])?;
    let mut candidates = Vec::new();
    // A dispatch input may depend on a later confirmation or superseding attempt.
    let mut needs_evidence = if let Selection::Diary { before, cursor, .. } = selection {
        tx.prepare_cached("SELECT 1 FROM main.agent_events i JOIN main.timeline_events d ON d.segment_id=i.segment_id
            AND d.stream_seq=i.batch_end_stream_seq AND d.causation_event_id=i.id
            WHERE i.agent_id=?1 AND i.kind='message.user' AND i.seq>?2 AND (?3 IS NULL OR i.seq<?3)
              AND (i.segment_id,i.stream_seq)<(?4,?5) AND d.kind='execution.observed' AND d.schema_version=3 LIMIT 1")?
            .exists(params![agent,reset,before,cursor.map_or(i64::MAX,|c|c.0),cursor.map_or(i64::MAX,|c|c.1)])?
            || tx
                .prepare_cached("SELECT 1 FROM main.agent_queue_items WHERE agent_id=? AND urgency='steer' AND status='dispatched' LIMIT 1")?
                .exists([&agent])?
    } else {
        false
    };
    let mut previous = None;
    while let Some(r) = rows.next()? {
        let seal = Seal {
            owner: r.get(0)?,
            segment: r.get(1)?,
            first: r.get(2)?,
            last: r.get(3)?,
            end: r.get(4)?,
            events: r.get(5)?,
            steps: r.get(6)?,
            signals: r.get(7)?,
            key: r.get(8)?,
            len: u64::try_from(r.get::<_, i64>(9)?).map_err(|_| StoreError::CorruptSeal)?,
            hash: r.get(10)?,
            max_version: r.get(11)?,
        };
        let purged = r.get::<_, bool>(12)?;
        let needed = r.get::<_, bool>(15)?;
        let malformed = seal.events <= 0
            || seal.end < seal.events
            || seal.first <= 0
            || seal.last - seal.first + 1 < seal.events
            || !valid_hot_bounds(tx, &seal)?
            || previous.is_some_and(|(segment, last, end)| {
                segment == seal.segment
                    && (last >= seal.first || end > seal.end.saturating_sub(seal.events))
            });
        if purged && malformed {
            return Err(StoreError::Purged);
        }
        if malformed {
            return Err(StoreError::CorruptSeal);
        }
        previous = Some((seal.segment, seal.last, seal.end));
        if needed {
            let following = if let Selection::Diary { before, cursor, .. } = selection {
                before.is_some_and(|b| seal.first >= b)
                    || cursor.is_some_and(|c| (seal.segment, seal.end - seal.events + 1) >= c)
            } else {
                false
            };
            if !following && seal.max_version >= 3 {
                needs_evidence = true;
            }
            let supported = r.get::<_, i64>(13)? == 1 && r.get::<_, bool>(14)?;
            candidates.push((seal, following, purged, supported));
        }
    }
    let mut selected = Vec::new();
    for (seal, following, purged, supported) in candidates {
        if following && !needs_evidence {
            continue;
        }
        if purged {
            return Err(StoreError::Purged);
        }
        if !supported {
            return Err(StoreError::CorruptSeal);
        }
        selected.push(seal);
    }
    Ok(selected)
}

fn valid_hot_bounds(tx: &Transaction<'_>, s: &Seal) -> Result<bool> {
    let first = s.end - s.events + 1;
    let invalid=tx.query_row("SELECT coalesce((SELECT seq>=?4 OR batch_end_stream_seq>=?2 FROM main.timeline_events
        WHERE segment_id=?1 AND stream_seq<?2 ORDER BY stream_seq DESC LIMIT 1),0) OR
        coalesce((SELECT seq<=?5 FROM main.timeline_events WHERE segment_id=?1 AND stream_seq>?3 ORDER BY stream_seq LIMIT 1),0)",
        params![s.segment,first,s.end,s.first,s.last],|r|r.get::<_,bool>(0))?;
    Ok(!invalid)
}

fn has_duplicates(tx: &Transaction<'_>, s: &Seal) -> Result<bool> {
    let first_stream = s.end - s.events + 1;
    let duplicates = tx
        .prepare_cached(
            "SELECT 1 FROM temp.cold_positions c JOIN main.timeline_events h
        ON h.seq=c.seq OR h.id=c.id OR (h.segment_id=c.segment_id AND h.stream_seq=c.stream_seq)
        WHERE c.segment_id=? AND c.stream_seq BETWEEN ? AND ? LIMIT 1",
        )?
        .exists((s.segment, first_stream, s.end))?;
    Ok(duplicates)
}

fn check_overlap(tx: &Transaction<'_>, home: &Path, s: &Seal) -> Result<bool> {
    if !has_duplicates(tx, s)? {
        return Ok(false);
    }
    // Compare raw stored values, before dropping proofs or decoding the projection.
    let pack = open_pack(home, s)?;
    let mut q = pack.prepare("SELECT * FROM timeline_events")?;
    let width = q.column_count();
    let mut rows = q.query([])?;
    let mut hot = tx.prepare_cached(
        "SELECT * FROM main.timeline_events WHERE seq=? OR id=? OR (segment_id=? AND stream_seq=?)",
    )?;
    while let Some(cold) = rows.next()? {
        let mut matching = hot.query(params![
            cold.get::<_, i64>("seq")?,
            cold.get::<_, String>("id")?,
            s.segment,
            cold.get::<_, i64>("stream_seq")?
        ])?;
        while let Some(row) = matching.next()? {
            for i in 0..width {
                if row.get_ref(i)? != cold.get_ref(i)? {
                    return Err(StoreError::CorruptSeal);
                }
            }
        }
    }
    Ok(true)
}

fn data_version(db: &Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA main.data_version", [], |r| r.get(0))?)
}

// History envelopes cannot change. Capture the selected hot positions and their
// erasure state so unrelated commits never invalidate a frozen timeline page.
fn hot_positions(
    db: &Connection,
    agent: AgentId,
    selection: Selection,
) -> Result<Vec<(i64, String, i64)>> {
    let collect = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
    match selection {
        Selection::Page {
            segment,
            cursor,
            end,
            limit,
            ..
        } => {
            let mut q=db.prepare_cached("SELECT seq,id,codec FROM main.timeline_events WHERE segment_id=?1 AND stream_seq>?2
                AND stream_seq<=min(?3,coalesce((SELECT batch_end_stream_seq FROM main.timeline_events WHERE segment_id=?1 AND stream_seq=?4),?4))
                ORDER BY stream_seq")?;
            Ok(q.query_map(
                params![
                    segment,
                    cursor,
                    end,
                    cursor.saturating_add(i64::from(limit))
                ],
                collect,
            )?
            .collect::<rusqlite::Result<_>>()?)
        }
        Selection::Event(id) => {
            let mut q=db.prepare_cached("SELECT e.seq,e.id,e.codec FROM main.agent_events e JOIN agents a ON e.agent_id=a.id
                WHERE a.id=? AND a.deleted_at IS NULL AND e.id=?")?;
            Ok(q.query_map((agent.to_string(), id.to_string()), collect)?
                .collect::<rusqlite::Result<_>>()?)
        }
        Selection::Diary { .. } | Selection::All => Ok(Vec::new()),
    }
}

fn deliver<'db, T>(
    home: &Path,
    db: &'db Connection,
    mut tx: Transaction<'db>,
    agent: AgentId,
    selection: Selection,
    seals: &[Seal],
    project: &impl Fn(&Transaction<'_>, bool) -> Result<T>,
) -> Result<T> {
    for _ in 0..3 {
        let version = data_version(&tx)?;
        let mut overlapped = false;
        for s in seals {
            overlapped |= check_overlap(&tx, home, s)?;
        }
        let positions = hot_positions(&tx, agent, selection)?;
        let result = project(&tx, !seals.is_empty())?;
        tx.rollback()?;
        tx = db.unchecked_transaction()?;
        if version == data_version(&tx)? {
            return Ok(result);
        }
        if catalog(&tx, agent, selection)? != seals {
            return Err(StoreError::Conflict);
        }
        if !overlapped && !selection.wide() && positions == hot_positions(&tx, agent, selection)? {
            let mut identical = true;
            for seal in seals {
                if has_duplicates(&tx, seal)? {
                    identical = false;
                    break;
                }
            }
            if identical {
                return Ok(result);
            }
        }
        // A diary grant, Task attribution, confirmation, or surviving duplicate may
        // have changed. Re-evaluate under the new snapshot before releasing content.
    }
    Err(StoreError::ReadChanged)
}

pub(super) fn read<T>(
    pool: &StorePool,
    agent: AgentId,
    selection: Selection,
    project: impl Fn(&Transaction<'_>, bool) -> Result<T>,
) -> Result<T> {
    pool.read_in_own_transaction(|conn| {
        let tx = conn.unchecked_transaction()?;
        let seals = catalog(&tx, agent, selection)?;
        if seals.is_empty() {
            return deliver(
                pool.path.parent().unwrap(),
                conn,
                tx,
                agent,
                selection,
                &seals,
                &project,
            );
        }
        drop(tx);

        read_archives(&pool.path, agent, selection, &seals, &project)
    })
}

/// The archive as a reader takes it, after every check a reader makes.
pub(super) fn open_verified(pool: &StorePool, seal: &Seal) -> Result<Connection> {
    let home = pool.path.parent().ok_or(StoreError::ForeignDatabase)?;
    let db = super::migrate::read_only(&pool.path)?;
    let stage = db.unchecked_transaction()?;
    let names = columns(&stage, "timeline_events")?.join(",");
    stage_tables(&stage, &names)?;
    let pack = open_pack(home, seal)?;
    import(&stage, &pack, seal, Selection::All, 0)?;
    Ok(pack)
}

fn stage_tables(stage: &Transaction<'_>, names: &str) -> Result<()> {
    Ok(stage.execute_batch(&format!("CREATE TEMP TABLE cold_positions(seq INTEGER PRIMARY KEY,id TEXT UNIQUE,segment_id INTEGER,stream_seq INTEGER,UNIQUE(segment_id,stream_seq));
            CREATE TEMP TABLE cold_rows({names},archive);
            CREATE UNIQUE INDEX temp.cold_seq ON cold_rows(seq);
            CREATE UNIQUE INDEX temp.cold_id ON cold_rows(id);
            CREATE UNIQUE INDEX temp.cold_position ON cold_rows(segment_id,stream_seq);"))?)
}

fn read_archives<T>(
    path: &Path,
    agent: AgentId,
    selection: Selection,
    seals: &[Seal],
    project: &impl Fn(&Transaction<'_>, bool) -> Result<T>,
) -> Result<T> {
    let home = path.parent().ok_or(StoreError::ForeignDatabase)?;
    // Each pack is read-only. Only this connection can see its in-memory projection.
    let db = super::migrate::read_only(path)?;
    super::migrate::configure(&db, false)?;
    db.execute_batch(
        "PRAGMA temp_store=MEMORY; PRAGMA temp.page_size=4096;
            PRAGMA temp.max_page_count=65536;",
    )?;
    let stage = db.unchecked_transaction()?;
    let columns = columns(&stage, "timeline_events")?;
    let names = columns.join(",");
    let mut projection = columns;
    let i = projection
        .iter()
        .position(|c| c == "payload_json")
        .ok_or(StoreError::ForeignDatabase)?;
    projection[i]="CASE WHEN archive IS NULL THEN payload_json ELSE sei_pack_payload(archive,payload_json) END AS payload_json".into();
    let projection = projection.join(",");
    let failure = install_payload_reader(&db, home, seals)?;
    stage_tables(&stage, &names)?;
    let imported = seals.iter().enumerate().try_for_each(|(index, seal)| {
        let pack = open_pack(home, seal)?;
        import(&stage, &pack, seal, selection, index).map_err(|e| match e {
            StoreError::Sqlite(ref err)
                if matches!(
                    err.sqlite_error_code(),
                    Some(
                        rusqlite::ErrorCode::DiskFull
                            | rusqlite::ErrorCode::OutOfMemory
                            | rusqlite::ErrorCode::TooBig
                    )
                ) =>
            {
                StoreError::SealedHistoryUnavailable
            }
            _ => StoreError::CorruptSeal,
        })
    });
    stage.execute_batch(&format!("CREATE TEMP VIEW timeline_events AS SELECT {projection} FROM temp.cold_rows UNION ALL
            SELECT h.* FROM main.timeline_events h WHERE NOT EXISTS(SELECT 1 FROM temp.cold_positions c WHERE c.seq=h.seq)"))?;
    let view: String = stage.query_row(
        "SELECT sql FROM main.sqlite_schema WHERE type='view' AND name='agent_events'",
        [],
        |r| r.get(0),
    )?;
    stage.execute_batch(&view.replacen("CREATE VIEW", "CREATE TEMP VIEW", 1))?;
    stage.commit()?;

    let tx = db.unchecked_transaction()?;
    if seals != catalog(&tx, agent, selection)? {
        return Err(StoreError::Conflict);
    }
    imported?;
    let result = deliver(home, &db, tx, agent, selection, seals, project);
    if result.is_err()
        && let Some(err) = failure.lock().unwrap().take()
    {
        return Err(err);
    }
    result
}

#[cfg(test)]
#[path = "../../tests/fixtures/seal.rs"]
mod fixtures;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_observes_purge_or_revocation_after_the_projection() {
        let home = tempfile::tempdir().unwrap();
        let space = home.path().join("space");
        let pool = StorePool::open(&space).unwrap();
        let writer = Connection::open(&pool.path).unwrap();
        writer
            .execute_batch(include_str!("../../tests/fixtures/session_history.sql"))
            .unwrap();
        writer.execute_batch("INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_fixture','local','local','now');
            INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at)
            VALUES('prj_01ARZ3NDEKTSV4RRFFQ69G5FAV','p','folder','p','now','now')").unwrap();
        let owner = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
        fixtures::create_delegated_session(&writer, owner);
        writer.execute("INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
            VALUES('evt_01ARZ3NDEKTSV4RRFFQ69G5FAX',3,1,1,?,'cli','owner','user','message.user','{}','digest','now')",[owner]).unwrap();
        fixtures::register_pack(&writer, &space, "", true);
        let selection = Selection::Page {
            segment: 3,
            cursor: 0,
            end: 1,
            path_version: 0,
            limit: 1,
        };
        let read_then = |change: &str| {
            let changed = std::cell::Cell::new(false);
            read(&pool, owner.parse().unwrap(), selection, |tx, _| {
                let payload: String = tx.query_row(
                    "SELECT payload_json FROM timeline_events WHERE segment_id=3",
                    [],
                    |r| r.get(0),
                )?;
                if !changed.replace(true) {
                    writer.execute_batch(change)?;
                }
                Ok(payload)
            })
        };
        assert_eq!(
            read_then("UPDATE agents SET title='updated' WHERE head_segment_id=1").unwrap(),
            "{}"
        );
        assert!(matches!(
            read_then("UPDATE agents SET deleted_at='now' WHERE head_segment_id=3"),
            Err(StoreError::Conflict)
        ));
        writer
            .execute(
                "UPDATE agents SET deleted_at=NULL WHERE head_segment_id=3",
                [],
            )
            .unwrap();
        assert!(matches!(
            read_then("UPDATE session_seals SET title='',purged_at='now'"),
            Err(StoreError::Purged)
        ));
    }
}
