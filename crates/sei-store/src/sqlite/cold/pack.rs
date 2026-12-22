use super::{Result, Seal, Selection, StoreError};
use crate::sqlite::blob_fs;
use rusqlite::{Connection, Transaction, params, params_from_iter};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path};

const PACK_BYTES: u64 = 256 * 1024 * 1024;

/// The digest of an archive, and the name it is stored under.
pub(in crate::sqlite) fn address(file: &[u8]) -> (String, String) {
    let hash = format!("{:x}", Sha256::digest(file));
    let key = format!("seals/{}/{}/{hash}.zst", &hash[..2], &hash[2..4]);
    (hash, key)
}

pub(super) fn open_pack(home: &Path, s: &Seal) -> Result<Connection> {
    if s.hash.len() != 64
        || !s
            .hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || s.key != format!("seals/{}/{}/{}.zst", &s.hash[..2], &s.hash[2..4], s.hash)
        || s.len == 0
    {
        return Err(StoreError::CorruptSeal);
    }
    if s.len > PACK_BYTES {
        return Err(StoreError::SealedHistoryUnavailable);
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
    let mut reader = zstd::Decoder::new(bytes.as_slice()).map_err(|_| StoreError::CorruptSeal)?;
    reader
        .window_log_max(28)
        .map_err(|_| StoreError::CorruptSeal)?;
    let mut header = [0u8; 100];
    reader
        .read_exact(&mut header)
        .map_err(|_| StoreError::CorruptSeal)?;
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65536,
        n => u64::from(n),
    };
    let size = page_size * u64::from(u32::from_be_bytes(header[28..32].try_into().unwrap()));
    if &header[..16] != b"SQLite format 3\0"
        || !page_size.is_power_of_two()
        || page_size < 512
        || size < 512
    {
        return Err(StoreError::CorruptSeal);
    }
    if size > PACK_BYTES {
        return Err(StoreError::SealedHistoryUnavailable);
    }
    let mut db = Connection::open_in_memory()?;
    db.deserialize_read_exact(
        "main",
        header.as_slice().chain(&mut reader),
        size as usize,
        true,
    )
    .map_err(|_| StoreError::CorruptSeal)?;
    if reader.read(&mut [0]).map_err(|_| StoreError::CorruptSeal)? != 0 {
        return Err(StoreError::CorruptSeal);
    }
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    Ok(db)
}

pub(in crate::sqlite) fn columns(db: &Connection, table: &str) -> Result<Vec<String>> {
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

pub(super) fn import(
    tx: &Transaction<'_>,
    db: &Connection,
    s: &Seal,
    selection: Selection,
    pack_index: usize,
) -> Result<()> {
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
    let without_rowid: bool = db.query_row(
        "SELECT wr FROM pragma_table_list WHERE schema='main' AND name='timeline_events'",
        [],
        |r| r.get(0),
    )?;
    let locator = if without_rowid { "seq" } else { "rowid" };
    let mut query = db.prepare(&format!(
        "SELECT *,{locator} FROM timeline_events ORDER BY stream_seq"
    ))?;
    let width = query.column_count() - 1;
    let payload_index = query.column_index("payload_json")?;
    let marks = vec!["?"; width + 1].join(",");
    let mut insert = tx.prepare(&format!("INSERT INTO temp.cold_rows VALUES({marks})"))?;
    let mut keys = tx.prepare("INSERT INTO cold_positions VALUES(?,?,?,?)")?;
    let mut batch_start = first_stream;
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
            || (row.get::<_, i64>("codec")? == 254
                && row.get_ref("payload_json")?.as_str().ok() != Some("{}"))
            || version < 1
            || row.get::<_, i64>("segment_id")? != s.segment
            || row.get::<_, String>("agent_id")? != s.owner
        {
            return Err(StoreError::CorruptSeal);
        }
        let id = row
            .get_ref("id")?
            .as_str()
            .map_err(|_| StoreError::CorruptSeal)?;
        keys.execute(params![seq, id, s.segment, stream])?;
        if position == batch {
            batch_start = stream;
        }
        let include = match selection {
            Selection::Event(target) => id == target.to_string(),
            Selection::Page {
                cursor, end, limit, ..
            } => {
                stream == end
                    || (stream >= cursor
                        && batch_start <= cursor.saturating_add(i64::from(limit))
                        && stream <= end)
            }
            Selection::Diary { .. } | Selection::All => true,
        };
        if include {
            let mut values = (0..width)
                .map(|i| row.get_ref(i))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let archive = if selection.wide() {
                // Diary filters run before retrieving any payload. Keep just a locator.
                values[payload_index] = row.get_ref(width)?;
                rusqlite::types::ValueRef::Integer(pack_index as i64)
            } else {
                rusqlite::types::ValueRef::Null
            };
            values.push(archive);
            insert.execute(params_from_iter(
                values
                    .into_iter()
                    .map(rusqlite::types::ToSqlOutput::Borrowed),
            ))?;
        }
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

// At most one verified pack handle is retained, and only for this read.
pub(super) fn install_payload_reader(
    db: &Connection,
    home: &Path,
    seals: &[Seal],
) -> Result<std::sync::Arc<std::sync::Mutex<Option<StoreError>>>> {
    use rusqlite::functions::FunctionFlags;
    use std::sync::{Arc, Mutex};
    let home = home.to_path_buf();
    let seals = seals.to_vec();
    let handle = Mutex::new(None::<(usize, Connection, bool)>);
    let error = Arc::new(Mutex::new(None));
    let failure = error.clone();
    db.create_scalar_function(
        "sei_pack_payload", 2, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let index=ctx.get::<i64>(0)? as usize;
        let locator=ctx.get::<i64>(1)?;
        let result = (|| -> Result<String> {
            let mut cached=handle.lock().unwrap();
            if cached.as_ref().is_none_or(|(number, _, _)| *number != index) {
                let pack=open_pack(&home,seals.get(index).ok_or(StoreError::CorruptSeal)?)?;
                let wr = pack.query_row(
                    "SELECT wr FROM pragma_table_list WHERE schema='main' AND name='timeline_events'",
                    [], |r| r.get(0),
                )?;
                *cached=Some((index,pack,wr));
            }
            let (_,pack,without_rowid)=cached.as_ref().unwrap();
            let sql = if *without_rowid {
                "SELECT payload_json FROM timeline_events WHERE seq=?"
            } else {
                "SELECT payload_json FROM timeline_events WHERE rowid=?"
            };
            Ok(pack.prepare_cached(sql)?.query_row([locator],|r|r.get(0))?)
        })();
        result.map_err(|err|{
            *failure.lock().unwrap()=Some(err);
            rusqlite::Error::UserFunctionError("archive payload unavailable".into())
        })
    })?;
    Ok(error)
}
