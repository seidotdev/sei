use super::{Result, StoreError, StorePool, blob_fs};
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};
use sei_types::id::{AgentId, EventId};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path};

const PACK_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Selection {
    Page {
        segment: i64,
        cursor: i64,
        end: i64,
        path_version: i64,
    },
    Event(EventId),
    Diary {
        reader: sei_types::store::ModelDiaryReader,
        task: Option<sei_types::id::WorkItemId>,
        path: Option<i64>,
    },
}

#[derive(PartialEq)]
struct Seal {
    owner: String,
    segment: i64,
    first: i64,
    last: i64,
    end: i64,
    events: i64,
    steps: i64,
    signals: i64,
    key: String,
    len: u64,
    hash: String,
    max_version: i64,
}

fn catalog(tx: &Transaction<'_>, agent: AgentId, selection: Selection) -> Result<Vec<Seal>> {
    if tx.prepare_cached("SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND state='pending' LIMIT 1")?.exists([])? {
        return Err(StoreError::Forbidden);
    }
    let reset = if let Selection::Diary { reader, task, path } = selection {
        let (version, reset) = super::diary::scope(tx, reader, agent, task)?;
        if path.is_some_and(|v| v != version) {
            return Err(StoreError::Conflict);
        }
        Some(reset)
    } else {
        None
    };
    let agent = agent.to_string();
    let (segment, start, end, seq) = match selection {
        Selection::Page {
            segment,
            cursor,
            end,
            path_version,
        } => {
            if cursor > end || !tx.prepare_cached("SELECT 1 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
                WHERE a.id=? AND a.deleted_at IS NULL AND a.path_version=? AND p.member_id=? AND (p.end_seq IS NULL OR p.end_seq>=?)")?
                .exists(params![agent,path_version,segment,end])? {
                return Err(StoreError::Conflict);
            }
            (Some(segment), cursor.max(1), end, None)
        }
        Selection::Diary { .. } => (None, 1, i64::MAX, None),
        Selection::Event(id) => {
            let position = tx.query_row("SELECT e.segment_id,e.stream_seq,e.seq FROM agent_events e JOIN agents a ON a.id=e.agent_id
                WHERE a.id=? AND a.deleted_at IS NULL AND e.id=?", (&agent,id.to_string()), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            match position {
                Some((segment, position, seq)) => (Some(segment), position, position, Some(seq)),
                None => (None, 1, i64::MAX, None::<i64>),
            }
        }
    };
    let mut q=tx.prepare_cached("SELECT s.agent_id,s.segment_id,s.first_seq,s.last_seq,s.last_stream_seq,s.event_count,s.step_count,
        s.signal_count,s.blob_key,s.byte_len,s.sha256,s.max_schema_version,s.purged_at IS NOT NULL,s.schema_version,
        EXISTS(SELECT 1 FROM agents owner JOIN agents parent ON parent.id=owner.parent_agent_id
            WHERE owner.id=s.agent_id AND owner.kind='session' AND parent.kind='bot' AND owner.head_segment_id=s.segment_id)
        FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id JOIN session_seals s ON s.segment_id=p.member_id
        WHERE a.id=?1 AND a.deleted_at IS NULL AND (?6 IS NULL OR s.last_seq>?6) AND (?2 IS NULL OR s.segment_id=?2)
          AND ((s.last_stream_seq>=?3 AND s.last_stream_seq-s.event_count+1<=min(?4,coalesce(p.end_seq,?4)))
             OR (?5 BETWEEN s.first_seq AND s.last_seq)) ORDER BY s.segment_id,s.last_stream_seq")?;
    let rows = q.query_and_then(params![agent, segment, start, end, seq, reset], |r| {
        if r.get::<_, bool>(12)? {
            return Err(StoreError::Forbidden);
        }
        if r.get::<_, i64>(13)? != 1 || !r.get::<_, bool>(14)? {
            return Err(StoreError::CorruptSeal);
        }
        Ok(Seal {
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
        })
    })?;
    rows.collect()
}

fn open_pack(home: &Path, s: &Seal) -> Result<Connection> {
    if s.hash.len() != 64
        || !s
            .hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || s.key != format!("seals/{}/{}/{}.zst", &s.hash[..2], &s.hash[2..4], s.hash)
        || !(1..=PACK_BYTES).contains(&s.len)
    {
        return Err(StoreError::CorruptSeal);
    }
    let missing = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound {
            StoreError::SealedHistoryUnavailable
        } else {
            StoreError::Io(e)
        }
    };
    let mut path = home.to_owned();
    for part in ["blobs", "seals", &s.hash[..2], &s.hash[2..4]] {
        path.push(part);
        if !fs::symlink_metadata(&path).map_err(missing)?.is_dir() {
            return Err(StoreError::CorruptSeal);
        }
    }
    let file = blob_fs::open_private(&path.join(format!("{}.zst", s.hash))).map_err(missing)?;
    if file.metadata()?.len() != s.len {
        return Err(StoreError::CorruptSeal);
    }
    let mut bytes = Vec::new();
    file.take(s.len + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != s.len || format!("{:x}", Sha256::digest(&bytes)) != s.hash {
        return Err(StoreError::CorruptSeal);
    }
    let mut reader = zstd::Decoder::new(bytes.as_slice())?;
    reader.window_log_max(28)?;
    let mut header = [0u8; 100];
    reader.read_exact(&mut header)?;
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65536,
        n => u64::from(n),
    };
    let size = page_size * u64::from(u32::from_be_bytes(header[28..32].try_into().unwrap()));
    if &header[..16] != b"SQLite format 3\0"
        || !page_size.is_power_of_two()
        || page_size < 512
        || !(512..=PACK_BYTES).contains(&size)
    {
        return Err(StoreError::CorruptSeal);
    }
    let mut db = Connection::open_in_memory()?;
    db.deserialize_read_exact(
        "main",
        header.as_slice().chain(&mut reader),
        size as usize,
        true,
    )?;
    if reader.read(&mut [0])? != 0 {
        return Err(StoreError::CorruptSeal);
    }
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    Ok(db)
}

fn columns(db: &Connection, table: &str) -> Result<Vec<String>> {
    Ok(db
        .prepare("SELECT name FROM pragma_table_xinfo(?) ORDER BY cid")?
        .query_map([table], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn validate_columns(hot: &Connection, pack: &Connection, table: &str) -> Result<()> {
    // The pack producer can use CREATE TABLE AS, which normalizes declared type names
    // and drops constraints. Validate the SQLite storage class of the actual values.
    if columns(hot, table)? != columns(pack, table)?
        || pack
            .prepare("SELECT 1 FROM pragma_table_xinfo(?) WHERE hidden<>0")?
            .exists([table])?
    {
        return Err(StoreError::CorruptSeal);
    }
    let mut fields =
        hot.prepare("SELECT name,lower(type),[notnull] OR pk>0 FROM pragma_table_xinfo(?)")?;
    let checks = fields
        .query_map([table], |r| {
            let name: String = r.get(0)?;
            let ty: String = r.get(1)?;
            let required: bool = r.get(2)?;
            let nullable = if required { "" } else { ",'null'" };
            Ok(format!("typeof({name}) NOT IN ('{ty}'{nullable})"))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if pack
        .prepare(&format!(
            "SELECT 1 FROM {table} WHERE {} LIMIT 1",
            checks.join(" OR ")
        ))?
        .exists([])?
    {
        return Err(StoreError::CorruptSeal);
    }
    Ok(())
}

fn import(tx: &Transaction<'_>, db: &Connection, s: &Seal) -> Result<()> {
    let layout: bool = db.query_row(
        "SELECT count(*)=4 AND count(*) FILTER (WHERE type='table' AND name IN
         ('seal_header','timeline_events','run_steps','run_signals'))=4
         FROM pragma_table_list WHERE schema='main' AND name NOT GLOB 'sqlite_*'",
        [],
        |r| r.get(0),
    )?;
    if !layout
        || db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? != 1
        || columns(db, "seal_header")? != ["max_schema_version"]
        || !db.query_row(
            "SELECT count(*)=1 AND typeof(min(max_schema_version))='integer' AND min(max_schema_version) IS ? FROM seal_header",
            [s.max_version],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(StoreError::CorruptSeal);
    }
    for table in ["timeline_events", "run_steps", "run_signals"] {
        validate_columns(tx, db, table)?;
    }
    let counts: (i64, i64) = db.query_row(
        "SELECT (SELECT count(*) FROM run_steps),(SELECT count(*) FROM run_signals)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if counts != (s.steps, s.signals) {
        return Err(StoreError::CorruptSeal);
    }
    let mut runs=db.prepare("SELECT run_id FROM run_steps UNION SELECT CASE WHEN substr(address,1,4)='run:' AND instr(substr(address,5),':')>1 THEN substr(address,5,instr(substr(address,5),':')-1) END FROM run_signals")?;
    for id in runs.query_map([], |r| r.get::<_, String>(0))? {
        if !tx
            .prepare_cached("SELECT 1 FROM runs WHERE id=? AND agent_id=?")?
            .exists((id?, &s.owner))?
        {
            return Err(StoreError::CorruptSeal);
        }
    }
    if s.events <= 0 || s.events > s.end || s.first <= 0 {
        return Err(StoreError::CorruptSeal);
    }
    let first_stream = s.end - s.events + 1;
    let mut position = first_stream - 1;
    let mut batch = position;
    let mut prev_seq = 0;
    let mut max_version = 0;
    let mut query = db.prepare("SELECT * FROM timeline_events ORDER BY stream_seq")?;
    let width = query.column_count();
    let marks = vec!["?"; width].join(",");
    let mut insert = tx.prepare(&format!("INSERT INTO temp.cold_rows VALUES({marks})"))?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get("seq")?;
        let stream: i64 = row.get("stream_seq")?;
        let end: i64 = row.get("batch_end_stream_seq")?;
        let version: i64 = row.get("schema_version")?;
        let proof: Option<&[u8]> = row
            .get_ref("batch_request_sha256")?
            .as_blob_or_null()
            .map_err(|_| StoreError::CorruptSeal)?;
        if position.checked_add(1) != Some(stream)
            || seq <= prev_seq
            || (stream == first_stream && seq != s.first)
            || end < stream
            || end > s.end
            || (batch != position && batch != end)
            || proof.is_some_and(|bytes| bytes.len() != 32 || batch != position)
            || version < 1
            || row.get::<_, i64>("segment_id")? != s.segment
            || row.get::<_, String>("agent_id")? != s.owner
        {
            return Err(StoreError::CorruptSeal);
        }
        let values = (0..width)
            .map(|i| row.get_ref(i))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        insert.execute(params_from_iter(
            values
                .into_iter()
                .map(rusqlite::types::ToSqlOutput::Borrowed),
        ))?;
        prev_seq = seq;
        position = stream;
        batch = end;
        max_version = max_version.max(version);
    }
    if prev_seq != s.last || position != s.end || max_version != s.max_version {
        return Err(StoreError::CorruptSeal);
    }
    Ok(())
}

fn check_overlap(tx: &Transaction<'_>, s: &Seal) -> Result<()> {
    let first_stream = s.end - s.events + 1;
    if tx
        .prepare_cached(
            "SELECT 1 FROM main.timeline_events WHERE segment_id=?1 AND stream_seq=?2-1
        AND batch_end_stream_seq>=?2 LIMIT 1",
        )?
        .exists(params![s.segment, first_stream])?
    {
        return Err(StoreError::CorruptSeal);
    }
    // Every surviving row in the registered range must have a byte-identical counterpart.
    let differs = tx
        .prepare_cached(
            "SELECT * FROM main.timeline_events WHERE segment_id=?1 AND
          (stream_seq BETWEEN ?2 AND ?3 OR seq BETWEEN ?4 AND ?5)
        EXCEPT SELECT * FROM temp.cold_rows WHERE segment_id=?1 AND stream_seq BETWEEN ?2 AND ?3",
        )?
        .exists(params![s.segment, first_stream, s.end, s.first, s.last])?;
    if differs {
        return Err(StoreError::CorruptSeal);
    }
    Ok(())
}

pub(super) fn read<T>(
    pool: &StorePool,
    agent: AgentId,
    selection: Selection,
    project: impl FnOnce(&Transaction<'_>, bool) -> Result<T>,
) -> Result<T> {
    pool.read(|conn| {
        let tx = conn.unchecked_transaction()?;
        let seals = catalog(&tx, agent, selection)?;
        if seals.is_empty() {
            return project(&tx,false);
        }
        drop(tx);

        // This connection owns the in-memory staging tables. They disappear on all exits.
        let db = super::migrate::read_only(&pool.path)?;
        super::migrate::configure(&db, false)?;
        db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA temp.page_size=4096;
            PRAGMA temp.max_page_count=65536;")?;
        let stage = db.unchecked_transaction()?;
        let names = columns(&stage, "timeline_events")?.join(",");
        stage.execute_batch(&format!("CREATE TEMP TABLE cold_rows({names});
            CREATE UNIQUE INDEX temp.cold_seq ON cold_rows(seq);
            CREATE UNIQUE INDEX temp.cold_id ON cold_rows(id);
            CREATE UNIQUE INDEX temp.cold_position ON cold_rows(segment_id,stream_seq);"))?;
        let imported = seals.iter().try_for_each(|seal| {
            let pack = open_pack(pool.path.parent().unwrap(), seal)?;
            import(&stage, &pack, seal)
        });
        stage.commit()?;

        let tx = db.unchecked_transaction()?;
        if seals != catalog(&tx, agent, selection)? {
            return Err(StoreError::Conflict);
        }
        imported?;
        for seal in &seals {
            check_overlap(&tx, seal)?;
        }
        if tx.prepare("SELECT 1 FROM temp.cold_rows c JOIN main.timeline_events h ON c.seq=h.seq OR c.id=h.id
            WHERE (c.segment_id,c.stream_seq)<>(h.segment_id,h.stream_seq) LIMIT 1")?.exists([])? {
            return Err(StoreError::CorruptSeal);
        }
        tx.execute_batch("CREATE TEMP VIEW timeline_events AS SELECT * FROM temp.cold_rows UNION ALL
            SELECT h.* FROM main.timeline_events h WHERE NOT EXISTS(SELECT 1 FROM temp.cold_rows c WHERE c.seq=h.seq)")?;
        let view: String = tx.query_row("SELECT sql FROM main.sqlite_schema WHERE type='view' AND name='agent_events'", [], |r| r.get(0))?;
        tx.execute_batch(&view.replacen("CREATE VIEW","CREATE TEMP VIEW",1))?;
        let version: i64 = tx.query_row("PRAGMA main.data_version", [], |r| r.get(0))?;
        let result = project(&tx,true)?;
        tx.rollback()?;
        let final_tx = db.unchecked_transaction()?;
        if version != final_tx.query_row("PRAGMA main.data_version", [], |r| r.get::<_,i64>(0))? {
            catalog(&final_tx,agent,selection)?;
            return Err(StoreError::Conflict);
        }
        Ok(result)
    })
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
        };
        let read_then = |change: &str| {
            read(&pool, owner.parse().unwrap(), selection, |tx, _| {
                let payload: String = tx.query_row(
                    "SELECT payload_json FROM timeline_events WHERE segment_id=3",
                    [],
                    |r| r.get(0),
                )?;
                writer.execute_batch(change)?;
                Ok(payload)
            })
        };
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
            Err(StoreError::Forbidden)
        ));
    }
}
