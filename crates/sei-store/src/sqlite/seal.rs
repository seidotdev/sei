//! Moving the history of a Task's Session that nothing goes on in into a compressed, read-only
//! file, a stretch at a time. The database keeps where it is, its title and its last report.
//! Rows leave only in the transaction that names a file already read back and compared.
use super::{
    Result, StoreError, StorePool, blob_fs, branch, cold, dispatch, project::NOW, purge, transfer,
};
use rusqlite::{
    Connection, OptionalExtension, Transaction, params_from_iter,
    types::{ToSqlOutput, Value, ValueRef},
};
use sei_types::{id::AgentId, store::StoreResult};
use std::time::Duration;

/// One stretch ends at the first whole step past either of these.
// shortcut: chosen so that the write stays short; measure again when steps get larger.
const EVENTS: i64 = 2000;
const BYTES: usize = 8 * 1024 * 1024;

/// The tables a file holds, and what identifies a row of each.
const TABLES: [(&str, &[&str]); 3] = [
    ("timeline_events", &["seq"]),
    ("run_steps", &["run_id", "step_name"]),
    ("run_signals", &["signal_id"]),
];

/// Where a segment ends, whether or not its events were archived.
pub(super) fn end_of(segment: &str) -> String {
    format!(
        "max(coalesce((SELECT max(stream_seq) FROM timeline_events WHERE segment_id={segment}),0),
             coalesce((SELECT max(last_stream_seq) FROM session_seals WHERE segment_id={segment}),0))"
    )
}

/// Refused for a Session whose history was archived: only a new run of its Task opens it again.
pub(super) fn not_archived(tx: &Connection, agent: &str) -> Result<()> {
    let archived: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND kind='session' AND status='archived')",
        [agent],
        |r| r.get(0),
    )?;
    if archived {
        return Err(StoreError::Archived);
    }
    Ok(())
}

/// Sessions nothing goes on in any more, longest at rest first. Everything here may change
/// until the write, so that asks again.
fn at_rest(db: &Connection, age: Duration, only: Option<AgentId>) -> Result<Vec<AgentId>> {
    if transfer::is_frozen(db)? {
        return Ok(Vec::new());
    }
    let mut query = db.prepare_cached(
        "SELECT a.id FROM agents a JOIN agents lead ON lead.id=a.parent_agent_id AND lead.kind='bot'
           JOIN segments own ON own.segment_id=a.head_segment_id AND own.parent_id IS NULL
         WHERE a.kind='session' AND a.deleted_at IS NULL AND a.status IN ('idle','error','archived')
           AND (?2 IS NULL OR a.id=?2) AND unixepoch(a.updated_at)<=unixepoch('now')-?1
           AND EXISTS(SELECT 1 FROM timeline_events e WHERE e.segment_id=a.head_segment_id)
           AND EXISTS(SELECT 1 FROM runs r WHERE r.agent_id=a.id)
           AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.agent_id=a.id AND r.outcome IS NULL)
           AND NOT EXISTS(SELECT 1 FROM work_items w WHERE w.bound_agent_id=a.id AND w.held_by_member_id IS NOT NULL)
           AND NOT EXISTS(SELECT 1 FROM physical_sessions p WHERE p.agent_id=a.id AND p.status IN ('delivering','active'))
           AND NOT EXISTS(SELECT 1 FROM segment_paths p JOIN agents c ON c.head_segment_id=p.segment_id
             WHERE p.member_id=a.head_segment_id AND c.id<>a.id AND c.deleted_at IS NULL AND (p.end_seq IS NULL OR p.end_seq>0))
           AND NOT EXISTS(SELECT 1 FROM agent_queue_items q WHERE q.agent_id=a.id AND q.status IN ('pending','paused'))
           AND NOT EXISTS(SELECT 1 FROM gates g WHERE g.agent_id=a.id AND g.status='pending')
           AND NOT EXISTS(SELECT 1 FROM effect_receipts f WHERE f.agent_id=a.id AND f.state IN ('pending','sending','unknown'))
           AND NOT EXISTS(SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND state='pending')
         ORDER BY a.updated_at,a.id",
    )?;
    let ids = query
        .query_map((age.as_secs() as i64, only.map(|id| id.to_string())), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    (ids.into_iter())
        .map(|id| id.parse().map_err(|_| StoreError::Reconcile))
        .collect()
}

/// Whether somebody still has to find out what became of its last turn or of an input, or a note
/// is in force that every new thread has to be given.
fn unfinished(db: &Connection, agent: AgentId) -> Result<bool> {
    let agent = agent.to_string();
    let noted: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM timeline_events e JOIN agents a ON a.head_segment_id=e.segment_id
           WHERE a.id=? AND e.is_state_block=1)",
        [&agent],
        |r| r.get(0),
    )?;
    Ok(noted || branch::unseen(db, &agent)? || dispatch::unresolved(db, &agent)?)
}

/// A stretch of history as its file holds it.
struct Pack {
    agent: AgentId,
    seal: cold::Seal,
    file: Vec<u8>,
    report: Option<String>,
    blobs: String,
}

/// Copy rows as they are stored, digests and tombstones included.
fn copy(
    from: &Connection,
    to: &Connection,
    table: &str,
    filter: &str,
    key: &str,
    mut take: impl FnMut(&rusqlite::Row<'_>) -> Result<bool>,
) -> Result<i64> {
    let columns = cold::columns(from, table)?.join(",");
    to.execute_batch(&format!("CREATE TABLE {table}({columns})"))?;
    let mut rows = from.prepare(&format!("SELECT {columns} FROM {table} WHERE {filter}"))?;
    let width = rows.column_count();
    let mut insert = to.prepare(&format!(
        "INSERT INTO {table} VALUES({})",
        vec!["?"; width].join(",")
    ))?;
    let mut rows = rows.query([key])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let values = (0..width)
            .map(|i| row.get_ref(i).map(ToSqlOutput::Borrowed))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        insert.execute(params_from_iter(values))?;
        count += 1;
        if !take(row)? {
            break;
        }
    }
    Ok(count)
}

fn pack(db: &Connection, agent: AgentId) -> Result<Pack> {
    let owner = agent.to_string();
    let segment: i64 = db.query_row(
        "SELECT head_segment_id FROM agents WHERE id=?",
        [&owner],
        |r| r.get(0),
    )?;
    let mut out = Connection::open_in_memory()?;
    let (mut count, mut bytes) = (0, 0);
    let events = copy(
        db,
        &out,
        "timeline_events",
        "segment_id=? ORDER BY stream_seq",
        &segment.to_string(),
        |r| {
            count += 1;
            bytes += r.get_ref("payload_json")?.as_bytes().map_or(0, <[u8]>::len);
            let whole =
                r.get::<_, i64>("stream_seq")? == r.get::<_, i64>("batch_end_stream_seq")?;
            Ok(!whole || (count < EVENTS && bytes < BYTES))
        },
    )?;
    let steps = copy(
        db,
        &out,
        "run_steps",
        "run_id IN (SELECT id FROM runs WHERE agent_id=?)",
        &owner,
        |_| Ok(true),
    )?;
    let signals = copy(
        db,
        &out,
        "run_signals",
        "EXISTS(SELECT 1 FROM runs r WHERE r.agent_id=? AND substr(address,1,length(r.id)+5)='run:'||r.id||':')",
        &owner,
        |_| Ok(true),
    )?;
    out.execute_batch(
        "PRAGMA user_version=1; CREATE TABLE seal_header(max_schema_version INTEGER NOT NULL);
         INSERT INTO seal_header SELECT max(schema_version) FROM timeline_events;",
    )?;
    let (first, last, end, max_version, blobs) = out.query_row(
        "SELECT min(seq),max(seq),max(stream_seq),max(schema_version),
           (SELECT json_group_array(DISTINCT j.value) FROM timeline_events e,json_tree(e.payload_json) j
             WHERE j.key='blob_sha256' AND j.type='text') FROM timeline_events",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let report: Option<String> = out
        .query_row(
            "SELECT payload_json->>'$.text' FROM timeline_events WHERE kind='message.assistant' AND codec=0
               AND subagent_key IS NULL AND length(trim(payload_json->>'$.text'))>0 ORDER BY stream_seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let file = zstd::encode_all(&out.serialize("main")?[..], 3)?;
    let (hash, key) = cold::address(&file);
    Ok(Pack {
        agent,
        seal: cold::Seal {
            owner,
            segment,
            first,
            last,
            end,
            events,
            steps,
            signals,
            key,
            len: file.len() as u64,
            hash,
            max_version,
        },
        file,
        report: report.map(|text| text.chars().take(16 * 1024).collect()),
        blobs,
    })
}

/// Take out of the database exactly the rows the file holds, each equal in every column.
fn remove(tx: &Transaction<'_>, file: &Connection) -> Result<()> {
    for (table, key) in TABLES {
        let columns = cold::columns(tx, table)?.join(",");
        let by: Vec<String> = key.iter().map(|k| format!("{k}=?")).collect();
        let by = by.join(" AND ");
        let mut stored = tx.prepare(&format!("SELECT {columns} FROM {table} WHERE {by}"))?;
        let mut delete = tx.prepare(&format!("DELETE FROM {table} WHERE {by}"))?;
        let mut packed = file.prepare(&format!("SELECT {columns} FROM {table}"))?;
        let width = packed.column_count();
        let mut rows = packed.query([])?;
        while let Some(row) = rows.next()? {
            let id = (key.iter())
                .map(|k| row.get::<_, Value>(*k))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let same = stored
                .query_row(params_from_iter(&id), |now| {
                    let same = |i| -> rusqlite::Result<bool> {
                        let (now, then): (ValueRef<'_>, _) = (now.get_ref(i)?, row.get_ref(i)?);
                        Ok(now == then)
                    };
                    (0..width).try_fold(true, |all, i| Ok(all && same(i)?))
                })
                .optional()?;
            // Purged or written since it was packed: the next pass packs it as it is then.
            if same != Some(true) || delete.execute(params_from_iter(&id))? != 1 {
                return Err(StoreError::Conflict);
            }
        }
    }
    Ok(())
}

fn commit(tx: &Transaction<'_>, pack: &Pack, file: &Connection, age: Duration) -> Result<()> {
    let agent = pack.agent.to_string();
    if at_rest(tx, age, Some(pack.agent))?.is_empty() || unfinished(tx, pack.agent)? {
        return Err(StoreError::Conflict);
    }
    let s = &pack.seal;
    let next: i64 = tx.query_row(
        "SELECT min(stream_seq) FROM timeline_events WHERE segment_id=?",
        [s.segment],
        |r| r.get(0),
    )?;
    if next != s.end - s.events + 1 {
        return Err(StoreError::Conflict);
    }
    tx.execute("UPDATE agents SET status='archived' WHERE id=?", [&agent])?;
    tx.execute(
        &format!("INSERT INTO session_seals(seal_id,agent_id,max_schema_version,segment_id,first_seq,last_seq,last_stream_seq,
           event_count,step_count,signal_count,blob_key,byte_len,sha256,title,final_report_md,blob_refs_json,outcome,usage_json,sealed_at)
         SELECT ?1,a.id,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,coalesce(a.title,''),?14,?15,
           (SELECT outcome FROM runs WHERE agent_id=a.id ORDER BY rowid DESC LIMIT 1),
           (SELECT json_object('input_tokens',sum(input_tokens),'output_tokens',sum(output_tokens),'cost_microusd',sum(cost_microusd))
              FROM usage_attempts WHERE agent_id=a.id),{NOW} FROM agents a WHERE a.id=?2"),
        rusqlite::params![
            format!("sel_{}", ulid::Ulid::generate()),
            agent,
            s.max_version,
            s.segment,
            s.first,
            s.last,
            s.end,
            s.events,
            s.steps,
            s.signals,
            s.key,
            s.len as i64,
            s.hash,
            pack.report,
            pack.blobs,
        ],
    )?;
    remove(tx, file)?;
    // Its threads belong to history that is no longer open.
    purge::invalidate_bindings(tx, &[pack.agent])
}

impl StorePool {
    /// Drop a file that was written but never named by the database. Text in it could have been
    /// purged since. The staged name leads to it after a crash.
    pub(super) fn drop_unnamed_archive(&self) -> Result<()> {
        let home = self.path.parent().ok_or(StoreError::ForeignDatabase)?;
        let Some(file) = blob_fs::staged_seal(home)? else {
            return Ok(());
        };
        let (_, key) = cold::address(&file);
        let named = self.read(|db| {
            Ok(db
                .prepare("SELECT 1 FROM session_seals WHERE blob_key=?")?
                .exists([&key])?)
        })?;
        Ok(blob_fs::settle_seal(home, (!named).then_some(&key))?)
    }

    /// Archive the next stretch of one Session at rest for at least `age`. `skip` are still
    /// loaded. `None`: there is nothing to archive now. One that cannot be archived does not keep
    /// the others from it; it is reported once there is nothing else left.
    pub async fn archive_next(
        &self,
        age: Duration,
        skip: Vec<AgentId>,
    ) -> StoreResult<Option<AgentId>> {
        let pool = self.clone();
        blocking::unblock(move || pool.archive_now(age, &skip))
            .await
            .map_err(Into::into)
    }

    fn archive_now(&self, age: Duration, skip: &[AgentId]) -> Result<Option<AgentId>> {
        // No purge is reserved between here and the commit.
        let _serial = self.purge_lock.lock().unwrap();
        self.drop_unnamed_archive()?;
        let mut failed = None;
        for agent in self.read(|db| at_rest(db, age, None))? {
            if skip.contains(&agent) || self.read(|db| unfinished(db, agent))? {
                continue;
            }
            match self.archive_one(agent, age) {
                Ok(()) => return Ok(Some(agent)),
                // Such as a full disk: the next one would fare no better.
                Err(e @ (StoreError::Io(_) | StoreError::Sqlite(_))) => return Err(e),
                Err(e) => failed = failed.or(Some(e)),
            }
        }
        failed.map_or(Ok(None), Err)
    }

    fn archive_one(&self, agent: AgentId, age: Duration) -> Result<()> {
        let home = self.path.parent().ok_or(StoreError::ForeignDatabase)?;
        let pack = self.read(|db| {
            let tx = db.unchecked_transaction()?;
            pack(&tx, agent)
        })?;
        let place = || {
            blob_fs::place_seal(home, &pack.seal.key, &pack.file)?;
            // What the reader will accept later, not what was meant to be written.
            cold::open_verified(self, &pack.seal)
        };
        let done = place().and_then(|file| {
            (self.writer).transaction(None, move |tx| commit(tx, &pack, &file, age))
        });
        self.drop_unnamed_archive()?;
        done
    }
}

/// What a thread that is new to the Session is told about archived history: its last report, as
/// far as the Session may still show it.
pub(super) fn note(tx: &Transaction<'_>, agent: &str, reset: i64) -> Result<Option<String>> {
    let last: Option<(Option<String>, bool)> = tx
        .query_row(
            "SELECT s.final_report_md,s.first_seq>?2 AND s.last_stream_seq<=coalesce(p.end_seq,s.last_stream_seq)
             FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id JOIN session_seals s ON s.segment_id=p.member_id
             WHERE a.id=?1 AND s.last_seq>?2 AND s.purged_at IS NULL
               AND s.last_stream_seq-s.event_count<coalesce(p.end_seq,s.last_stream_seq)
             ORDER BY s.last_seq DESC LIMIT 1",
            (agent, reset),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(last.map(|(report, whole)| {
        let mut text = String::from(
            "\nWhat came before was archived. The tool `sei_diary_read`, if you have it, shows it.",
        );
        if let Some(report) = report.filter(|_| whole) {
            text.push_str(&format!("\nThe last report in it:\n{report}"));
        }
        text
    }))
}
