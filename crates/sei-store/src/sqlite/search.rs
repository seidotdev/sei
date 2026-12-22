//! Rebuildable full-text index in `$SEI_HOME/search.db`. It reads primary storage through
//! the pool's read connections and writes only its own file, so it never takes the
//! `sei.db` write lock.
use super::{Result, StoreError, StorePool, pool::private_file, purge::applied_since};
use jiff::{Timestamp, tz::TimeZone};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use sei_types::{
    id::{AgentId, ProjectId},
    store::{
        DiaryMatch, DiarySearch, PurgeScope, PurgedRange, PurgedSeal, SearchHit, SearchIndex,
        StoreResult,
    },
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::Duration,
};

const BATCH: i64 = 512;
// Row id bands: an event keeps its primary `seq`. Results sit in (-2^62, 0), seals below.
const SEAL_TOP: i64 = -(1 << 62);
const RESULT_SPAN: i64 = 1024;
const MAX_TERMS: usize = 16;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS search_meta (
    key    TEXT PRIMARY KEY,
    value  TEXT NOT NULL
) STRICT;
CREATE VIRTUAL TABLE IF NOT EXISTS diary_fts USING fts5(
    result_ref UNINDEXED,
    event_seq UNINDEXED,
    agent_id UNINDEXED,
    segment_id UNINDEXED,
    diary_date UNINDEXED,
    acts_for_role UNINDEXED,
    body_markdown,
    sender_label,
    tokenize = 'trigram'
);
INSERT INTO diary_fts(diary_fts, rank) VALUES('secure-delete', 1);
";

/// The index for one open space. Clones share one writer.
#[derive(Clone)]
pub struct SearchDb {
    inner: Arc<Inner>,
}

struct Inner {
    pool: StorePool,
    zone: TimeZone,
    zone_name: String,
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
}

struct Row {
    rowid: i64,
    result_ref: Option<String>,
    agent: Option<String>,
    segment: Option<i64>,
    date: Option<String>,
    role: Option<String>,
    body: String,
    label: String,
}

struct Batch {
    observed_purge: u64,
    rows: Vec<Row>,
    last_event: i64,
    last_seal: i64,
    /// The rows that archives took over: first, last, segment.
    archived: Vec<(i64, i64, i64)>,
    /// The full set of shared results, read only on the batch that drains history.
    results: Option<Vec<Row>>,
}

impl SearchDb {
    /// Open or create `search.db` beside the space's `sei.db`. `time_zone` is the user's IANA
    /// zone for `diary_date`. A changed zone rebuilds the index.
    /// So does a damaged file: nothing is lost with it. [`SearchIndex::flush`] fills the index.
    pub fn open(pool: &StorePool, time_zone: &str) -> Result<Self> {
        use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
        match Self::open_file(pool, time_zone) {
            Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, _)))
                if matches!(e.code, DatabaseCorrupt | NotADatabase) =>
            {
                for name in ["search.db", "search.db-wal", "search.db-shm"] {
                    match std::fs::remove_file(pool.path.with_file_name(name)) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                        _ => {}
                    }
                }
                Self::open_file(pool, time_zone)
            }
            opened => opened,
        }
    }

    fn open_file(pool: &StorePool, time_zone: &str) -> Result<Self> {
        let zone = TimeZone::get(time_zone).map_err(|_| StoreError::InvalidEvent)?;
        let path = pool.path.with_file_name("search.db");
        private_file(&path)?;
        super::migrate::check_sidecars(&path)?;
        let writer = Connection::open(&path)?;
        writer.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA secure_delete = ON;",
        )?;
        writer.busy_timeout(Duration::from_secs(5))?;
        writer.execute_batch(SCHEMA)?;
        let reader = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // An attached database inherits the read-only flag of the main one.
        reader.execute("ATTACH DATABASE ? AS src", [pool.path.to_string_lossy()])?;
        reader.busy_timeout(Duration::from_secs(5))?;
        let stored: Option<String> = writer
            .query_row(
                "SELECT value FROM search_meta WHERE key='time_zone'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let db = Self {
            inner: Arc::new(Inner {
                pool: pool.clone(),
                zone,
                zone_name: time_zone.to_owned(),
                writer: Mutex::new(writer),
                reader: Mutex::new(reader),
            }),
        };
        if stored.as_deref() != Some(time_zone) {
            db.reset()?;
        }
        Ok(db)
    }

    fn meta(db: &Connection, key: &str) -> Result<i64> {
        Ok(db
            .query_row("SELECT value FROM search_meta WHERE key=?", [key], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }

    /// Apply every purge the primary store has applied since the last one recorded here.
    fn apply_purges(&self) -> Result<()> {
        let done = Self::meta(&self.inner.writer.lock().unwrap(), "last_purge_seq")?;
        let deletes = self.inner.pool.read(|db| {
            let tx = db.unchecked_transaction()?;
            let mut out = Vec::new();
            for (order, scope) in applied_since(&tx, done.unsigned_abs())? {
                let mut ranges = Vec::new();
                if let PurgeScope::Event { event_id, .. } = &scope {
                    let seq: Option<i64> = tx
                        .query_row(
                            "SELECT seq FROM timeline_events WHERE id=?",
                            [event_id.to_string()],
                            |r| r.get(0),
                        )
                        .optional()?;
                    ranges.extend(seq.map(|seq| (seq, seq, None)));
                }
                for PurgedSeal { seal_id, first_seq, last_seq, .. } in scope.seals() {
                    let found: Option<(i64, i64)> = tx
                        .query_row(
                            "SELECT rowid,segment_id FROM session_seals WHERE seal_id=?",
                            [seal_id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()?;
                    if let Some((rowid, segment)) = found {
                        let seal = SEAL_TOP - rowid;
                        ranges.extend([(seal, seal, None), (*first_seq, *last_seq, Some(segment))]);
                    }
                }
                if let PurgeScope::Session { ranges: hot, .. } = &scope {
                    for PurgedRange { segment, from, through } in hot {
                        let found: Option<(Option<i64>, Option<i64>, i64)> = tx
                            .query_row(
                                "SELECT min(e.seq),max(e.seq),g.segment_id FROM segments g JOIN timeline_events e ON e.segment_id=g.segment_id
                                 WHERE g.segment_uuid=? AND e.stream_seq BETWEEN ? AND ? GROUP BY g.segment_id",
                                (segment, from, through),
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional()?;
                        if let Some((Some(first), Some(last), segment)) = found {
                            ranges.push((first, last, Some(segment)));
                        }
                    }
                }
                out.push((order, ranges));
            }
            Ok(out)
        })?;
        let Some(last) = deletes.last().map(|(order, _)| *order) else {
            return Ok(());
        };
        let mut writer = self.inner.writer.lock().unwrap();
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (_, ranges) in &deletes {
            for (from, to, segment) in ranges {
                tx.execute(
                    "DELETE FROM diary_fts WHERE rowid BETWEEN ?1 AND ?2 AND (?3 IS NULL OR segment_id=?3)",
                    (from, to, segment),
                )?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO search_meta VALUES('last_purge_seq',?)",
            [last.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn read_batch(&self) -> Result<Batch> {
        let (after_event, after_seal) = {
            let writer = self.inner.writer.lock().unwrap();
            (
                Self::meta(&writer, "last_indexed_event_seq")?,
                Self::meta(&writer, "last_indexed_seal_rowid")?,
            )
        };
        let zone = &self.inner.zone;
        self.inner.pool.read(|db| {
            // One snapshot: the purge mark and the rows it covers are read together.
            let tx = db.unchecked_transaction()?;
            let observed_purge = tx
                .query_row(
                    "SELECT coalesce(max(caller_key),'') FROM rpc_idempotency_receipts
                     WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%' AND response_json IS NOT NULL",
                    [],
                    |r| r.get::<_, String>(0),
                )?
                .strip_prefix("purge/")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let mut rows = Vec::new();
            let mut last_event = after_event;
            let mut events = tx.prepare_cached(
                "SELECT seq,agent_id,segment_id,acts_for_role,actor_kind,occurred_at,
                        CASE WHEN codec=0 AND subagent_key IS NULL AND kind IN ('message.user','message.assistant')
                             THEN json_extract(payload_json,'$.text') END
                 FROM timeline_events WHERE seq>? ORDER BY seq LIMIT ?",
            )?;
            let mut scan = events.query((after_event, BATCH))?;
            let mut event_count = 0;
            while let Some(r) = scan.next()? {
                event_count += 1;
                last_event = r.get(0)?;
                let Some(body) = r.get::<_, Option<String>>(6)?.filter(|b| !b.is_empty()) else {
                    continue;
                };
                rows.push(Row {
                    rowid: last_event,
                    result_ref: None,
                    agent: Some(r.get(1)?),
                    segment: Some(r.get(2)?),
                    date: local_date(&r.get::<_, String>(5)?, zone),
                    role: Some(r.get(3)?),
                    body,
                    label: r.get(4)?,
                });
            }
            drop(scan);
            drop(events);
            let mut last_seal = after_seal;
            let mut seals = tx.prepare_cached(
                "SELECT rowid,agent_id,segment_id,sealed_at,title,coalesce(final_report_md,''),purged_at IS NULL,
                        first_seq,last_seq FROM session_seals WHERE rowid>? ORDER BY rowid LIMIT ?",
            )?;
            let mut scan = seals.query((after_seal, BATCH))?;
            let mut seal_count = 0;
            let mut archived = Vec::new();
            while let Some(r) = scan.next()? {
                seal_count += 1;
                last_seal = r.get(0)?;
                archived.push((r.get(7)?, r.get(8)?, r.get(2)?));
                if !r.get::<_, bool>(6)? {
                    continue;
                }
                rows.push(Row {
                    rowid: SEAL_TOP - last_seal,
                    result_ref: None,
                    agent: Some(r.get(1)?),
                    segment: Some(r.get(2)?),
                    date: local_date(&r.get::<_, String>(3)?, zone),
                    role: None,
                    body: r.get(5)?,
                    label: r.get(4)?,
                });
            }
            drop(scan);
            drop(seals);
            let results = if event_count < BATCH && seal_count < BATCH {
                Some(shared_results(&tx)?)
            } else {
                None
            };
            Ok(Batch {
                observed_purge,
                rows,
                last_event,
                last_seal,
                archived,
                results,
            })
        })
    }

    /// Write one batch. Return false when it was discarded because a newer purge landed here.
    fn write_batch(&self, batch: Batch) -> Result<bool> {
        let mut writer = self.inner.writer.lock().unwrap();
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if Self::meta(&tx, "last_purge_seq")?.unsigned_abs() > batch.observed_purge {
            // The batch was read before a purge this index already applied. It may hold erased text.
            return Ok(false);
        }
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO diary_fts(rowid,result_ref,event_seq,agent_id,segment_id,diary_date,acts_for_role,body_markdown,sender_label)
             VALUES(?1,?2,CASE WHEN ?1>0 THEN ?1 END,?3,?4,?5,?6,?7,?8)",
        )?;
        for row in &batch.rows {
            insert.execute((
                row.rowid,
                &row.result_ref,
                &row.agent,
                row.segment,
                &row.date,
                &row.role,
                &row.body,
                &row.label,
            ))?;
        }
        // Archived text is found by its title and last report only.
        for range in &batch.archived {
            tx.execute(
                "DELETE FROM diary_fts WHERE rowid BETWEEN ? AND ? AND segment_id=?",
                *range,
            )?;
        }
        if let Some(results) = &batch.results {
            let mut current = BTreeMap::new();
            let mut existing = tx.prepare_cached(
                "SELECT rowid,result_ref FROM diary_fts WHERE rowid>?1 AND rowid<0",
            )?;
            for r in existing.query_map([SEAL_TOP], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })? {
                let (rowid, reference) = r?;
                current.insert(rowid, reference);
            }
            for row in results {
                // The reference carries a digest of the indexed text, so equal means unchanged.
                if current.remove(&row.rowid).as_ref() != row.result_ref.as_ref() {
                    tx.execute("DELETE FROM diary_fts WHERE rowid=?", [row.rowid])?;
                    insert.execute((
                        row.rowid,
                        &row.result_ref,
                        &row.agent,
                        row.segment,
                        &row.date,
                        &row.role,
                        &row.body,
                        &row.label,
                    ))?;
                }
            }
            for rowid in current.keys() {
                tx.execute("DELETE FROM diary_fts WHERE rowid=?", [rowid])?;
            }
        }
        drop(insert);
        tx.execute(
            "INSERT OR REPLACE INTO search_meta VALUES('last_indexed_event_seq',?)",
            [batch.last_event.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO search_meta VALUES('last_indexed_seal_rowid',?)",
            [batch.last_seal.to_string()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Catch up. `between` runs after each read and before its write.
    pub(super) fn flush_with(&self, mut between: impl FnMut()) -> Result<()> {
        loop {
            self.apply_purges()?;
            let batch = self.read_batch()?;
            let drained = batch.results.is_some();
            between();
            if self.write_batch(batch)? && drained {
                return Ok(());
            }
        }
    }

    fn reset(&self) -> Result<()> {
        let mut writer = self.inner.writer.lock().unwrap();
        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("DROP TABLE diary_fts; DROP TABLE search_meta;")?;
        tx.execute_batch(SCHEMA)?;
        // Purges already applied in primary storage are reflected in every row read from now on.
        let applied = self
            .inner
            .pool
            .read(|db| Ok(applied_since(db, 0)?.last().map_or(0, |(order, _)| *order)))?;
        tx.execute(
            "INSERT INTO search_meta VALUES('last_purge_seq',?),('time_zone',?)",
            (applied.to_string(), &self.inner.zone_name),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn rebuild_now(&self) -> Result<()> {
        self.reset()?;
        self.flush_with(|| {})
    }

    fn collect_now(&self) -> Result<bool> {
        self.flush_with(|| {})?;
        let writer = self.inner.writer.lock().unwrap();
        let purged = Self::meta(&writer, "last_purge_seq")?;
        if !Self::truncate(&writer)? {
            return Ok(false);
        }
        if purged > Self::meta(&writer, "last_rewritten_purge_seq")? {
            // As in the primary store, a page may keep old bytes in its unused part.
            writer.execute_batch("VACUUM")?;
            if !Self::truncate(&writer)? {
                return Ok(false);
            }
            writer.execute(
                "INSERT OR REPLACE INTO search_meta VALUES('last_rewritten_purge_seq',?)",
                [purged.to_string()],
            )?;
        }
        Ok(true)
    }

    fn truncate(writer: &Connection) -> Result<bool> {
        writer.busy_timeout(Duration::ZERO)?;
        let result = writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        });
        writer.busy_timeout(Duration::from_secs(5))?;
        match result {
            Ok(result) => Ok(result == (0, 0, 0)),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy =>
            {
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn query<T>(
        &self,
        sql: &str,
        query: &str,
        bind: &[&dyn rusqlite::ToSql],
        map: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let Some((condition, terms)) = plan(query) else {
            return Ok(Vec::new());
        };
        let sql = sql.replace("{match}", &condition);
        let reader = self.inner.reader.lock().unwrap();
        let mut statement = reader.prepare(&sql)?;
        let mut params: Vec<&dyn rusqlite::ToSql> = bind.to_vec();
        // Terms start at ?4 whatever the statement's own parameters.
        params.resize(3, &rusqlite::types::Null);
        params.extend(terms.iter().map(|t| t as &dyn rusqlite::ToSql));
        let rows = statement
            .query_map(params.as_slice(), map)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn search_now(&self, agent: AgentId, query: &str, limit: NonZeroU32) -> Result<Vec<SearchHit>> {
        let (agent, limit) = (agent.to_string(), i64::from(limit.get()));
        // `CROSS` keeps the index on the outside, newest first, so a full page ends the scan.
        // Otherwise SQLite reads and sorts all of the agent's events for a term under three
        // characters.
        // shortcut: a rare one still scans every agent's rows, until short terms have an index.
        let mut hits = self.query(
            "SELECT e.id FROM diary_fts f CROSS JOIN src.agent_events e ON e.agent_id=?1 AND e.seq=f.rowid AND e.codec=0
             WHERE {match} AND f.result_ref IS NULL AND f.rowid>0 ORDER BY f.rowid DESC LIMIT ?2",
            query,
            &[&agent, &limit],
            |r| Ok(SearchHit::Event(r.get::<_, String>(0)?.parse().map_err(|_| rusqlite::Error::InvalidQuery)?)),
        )?;
        if hits.len() < limit.unsigned_abs() as usize {
            hits.extend(self.query(
                "SELECT s.seal_id FROM diary_fts f JOIN src.session_seals s ON s.rowid=?3-f.rowid AND s.purged_at IS NULL
                 JOIN src.agents a ON a.id=?1 JOIN src.segment_paths p ON p.segment_id=a.head_segment_id AND p.member_id=s.segment_id
                   AND s.last_stream_seq<=coalesce(p.end_seq,s.last_stream_seq)
                 WHERE {match} AND f.result_ref IS NULL AND f.rowid<?3 ORDER BY f.rowid DESC LIMIT ?2",
                query,
                &[&agent, &(limit - hits.len() as i64), &SEAL_TOP],
                |r| Ok(SearchHit::Seal(r.get(0)?)),
            )?);
        }
        Ok(hits)
    }

    fn search_all_now(&self, search: &DiarySearch) -> Result<Vec<DiaryMatch>> {
        let Some((condition, terms)) = plan(&search.query) else {
            return Ok(Vec::new());
        };
        let first = search.query.split_whitespace().next().unwrap_or_default();
        let agent = search.agent.map(|a| a.to_string());
        let mut params: Vec<&dyn rusqlite::ToSql> = vec![&agent, &search.from, &search.to];
        params.extend(terms.iter().map(|t| t as &dyn rusqlite::ToSql));
        params.push(&first);
        let reader = self.inner.reader.lock().unwrap();
        let mut found = Vec::new();
        // An archived stretch comes after everything that is not archived, newest first.
        let events = (
            "e.agent_id,e.id,e.seq",
            "src.timeline_events e ON e.seq=f.rowid AND e.codec=0".to_owned(),
            "f.rowid>0",
            "EXISTS(SELECT 1 FROM src.agent_events v WHERE v.agent_id=?1 AND v.seq=e.seq)",
        );
        let seals = (
            "s.agent_id,s.seal_id,s.last_seq",
            format!("src.session_seals s ON s.rowid={SEAL_TOP}-f.rowid AND s.purged_at IS NULL"),
            "f.rowid<0",
            // Its report may be younger than the point where a fork left.
            "EXISTS(SELECT 1 FROM src.agents a JOIN src.segment_paths p ON p.segment_id=a.head_segment_id
               WHERE a.id=?1 AND p.member_id=s.segment_id AND s.last_stream_seq<=coalesce(p.end_seq,s.last_stream_seq))",
        );
        for (columns, source, rows, seen) in [events, seals] {
            let mut statement = reader.prepare(&format!(
                "SELECT {columns},f.diary_date,f.sender_label,
                        substr(f.body_markdown,max(1,instr(lower(f.body_markdown),lower(?{}))-60),240)
                 FROM diary_fts f JOIN {source}
                 WHERE {condition} AND f.result_ref IS NULL AND {rows} AND (?1 IS NULL OR {seen})
                   AND (?2 IS NULL OR f.diary_date>=?2) AND (?3 IS NULL OR f.diary_date<=?3)
                 ORDER BY f.rowid DESC LIMIT {}",
                terms.len() + 4,
                search.limit as usize - found.len()
            ))?;
            let matches = statement.query_map(params.as_slice(), |r| {
                Ok(DiaryMatch {
                    agent_id: r.get(0)?,
                    event_id: r.get(1)?,
                    seq: r.get(2)?,
                    date: r.get(3)?,
                    sender: r.get(4)?,
                    excerpt: r.get(5)?,
                })
            })?;
            for m in matches {
                found.push(m?);
            }
        }
        Ok(found)
    }

    fn search_results_now(
        &self,
        project: ProjectId,
        query: &str,
        limit: NonZeroU32,
    ) -> Result<Vec<String>> {
        self.query(
            "SELECT f.result_ref FROM diary_fts f
             WHERE {match} AND f.result_ref IS NOT NULL AND f.rowid>?3 AND f.rowid<0
               AND json_extract(f.result_ref,'$.project')=?1
             ORDER BY f.rowid DESC LIMIT ?2",
            query,
            &[&project.to_string(), &i64::from(limit.get()), &SEAL_TOP],
            |r| r.get(0),
        )
    }
}

/// Turn user input into a safe condition. Every term is a quoted phrase, so punctuation,
/// quotes, `*` and `AND OR NOT` stay literal. Trigrams need three characters, so any shorter
/// term switches the whole query to a substring scan with the same filters.
fn plan(query: &str) -> Option<(String, Vec<String>)> {
    let terms: Vec<&str> = query.split_whitespace().take(MAX_TERMS).collect();
    if terms.is_empty() {
        return None;
    }
    // Numbered parameters after the fixed ones (at most three).
    if terms.iter().any(|t| t.chars().count() < 3) {
        let condition = (0..terms.len())
            .map(|i| {
                let n = i + 4;
                format!("(instr(lower(f.body_markdown),lower(?{n}))>0 OR instr(lower(f.sender_label),lower(?{n}))>0)")
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        return Some((condition, terms.iter().map(|t| (*t).to_owned()).collect()));
    }
    let phrase = terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    Some(("f.diary_fts MATCH ?4".into(), vec![phrase]))
}

/// A malformed time leaves the date empty rather than stalling the whole index.
fn local_date(at: &str, zone: &TimeZone) -> Option<String> {
    let at = at.parse::<Timestamp>().ok()?;
    Some(
        at.to_zoned_datetime(zone.clone())
            .strftime("%Y-%m-%d")
            .to_string(),
    )
}

/// Shared results at their current scope. A task, each ancestor and each artifact must all
/// be `project_shared`; a missing scope counts as restricted. Only the formal summary and
/// title are indexed.
fn shared_results(db: &Connection) -> Result<Vec<Row>> {
    // shortcut: rereads every shared result on each drained flush; move to a change feed when
    // result counts make this scan visible in flush timings.
    let mut query = db.prepare_cached(
        "WITH RECURSIVE up(start, id) AS (
             SELECT id, id FROM work_items WHERE project_id IS NOT NULL
               AND (result_summary IS NOT NULL OR artifacts_json IS NOT NULL)
             UNION SELECT up.start, w.parent_id FROM up JOIN work_items w ON w.id=up.id WHERE w.parent_id IS NOT NULL
             UNION SELECT up.start, w.goal_id FROM up JOIN work_items w ON w.id=up.id WHERE w.goal_id IS NOT NULL)
         SELECT w.rowid,w.id,w.project_id,w.title,w.result_summary,w.revision,w.artifacts_json FROM work_items w
         WHERE w.id IN (SELECT start FROM up)
           AND NOT EXISTS (SELECT 1 FROM up JOIN work_items x ON x.id=up.id
                           WHERE up.start=w.id AND x.visibility<>'project_shared')
         ORDER BY w.rowid",
    )?;
    let mut rows = Vec::new();
    let mut scan = query.query([])?;
    while let Some(r) = scan.next()? {
        let (rowid, id, project, title, revision): (i64, String, String, String, i64) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(5)?);
        let reference = |kind: &str, artifact: Option<&str>, title: &str, body: &str| {
            let digest = hex(&Sha256::digest(format!("{title}\n{body}")));
            let mut value = serde_json::json!({"project": project, "work_item": id, "kind": kind,
                "version": revision, "digest": digest});
            if let Some(artifact) = artifact {
                value["artifact_id"] = artifact.into();
            }
            value.to_string()
        };
        let mut push = |k: i64, artifact: Option<&str>, title: &str, body: &str| {
            rows.push(Row {
                rowid: -(rowid * RESULT_SPAN + k) - 1,
                result_ref: Some(reference(
                    if artifact.is_some() {
                        "artifact"
                    } else {
                        "report"
                    },
                    artifact,
                    title,
                    body,
                )),
                agent: None,
                segment: None,
                date: None,
                role: None,
                body: body.to_owned(),
                label: title.to_owned(),
            });
        };
        if let Some(summary) = r.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty()) {
            push(0, None, &title, &summary);
        }
        let artifacts: Vec<serde_json::Value> = r
            .get::<_, Option<String>>(6)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        for (k, artifact) in artifacts
            .iter()
            .enumerate()
            .take((RESULT_SPAN - 1) as usize)
        {
            let (Some(artifact_id), Some(summary), Some("project_shared")) = (
                artifact["artifact_id"].as_str(),
                artifact["summary"].as_str().filter(|s| !s.is_empty()),
                artifact["visibility"].as_str(),
            ) else {
                continue;
            };
            let title = artifact["title"].as_str().unwrap_or_default();
            push(k as i64 + 1, Some(artifact_id), title, summary);
        }
    }
    Ok(rows)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl SearchIndex for SearchDb {
    async fn search(
        &self,
        agent: AgentId,
        query: &str,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<SearchHit>> {
        let (db, query) = (self.clone(), query.to_owned());
        blocking::unblock(move || db.search_now(agent, &query, limit))
            .await
            .map_err(Into::into)
    }

    async fn search_results(
        &self,
        project: ProjectId,
        query: &str,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<String>> {
        let (db, query) = (self.clone(), query.to_owned());
        blocking::unblock(move || db.search_results_now(project, &query, limit))
            .await
            .map_err(Into::into)
    }

    async fn search_all(&self, search: &DiarySearch) -> StoreResult<Vec<DiaryMatch>> {
        let (db, search) = (self.clone(), search.clone());
        blocking::unblock(move || db.search_all_now(&search))
            .await
            .map_err(Into::into)
    }

    async fn flush(&self) -> StoreResult<()> {
        let db = self.clone();
        blocking::unblock(move || db.flush_with(|| {}))
            .await
            .map_err(Into::into)
    }

    async fn rebuild(&self) -> StoreResult<()> {
        let db = self.clone();
        blocking::unblock(move || db.rebuild_now())
            .await
            .map_err(Into::into)
    }

    async fn collect_purges(&self) -> StoreResult<bool> {
        let db = self.clone();
        blocking::unblock(move || db.collect_now())
            .await
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::future::block_on;
    use sei_types::store::{PurgeRequest, PurgeStore, PurgeTarget, StoreCaller};
    use std::{fs, time::Instant};

    const A: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const PROJECT: &str = "prj_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const MARKER: &str = "SEARCH-MARKER-3d9a71c2";

    fn setup() -> (tempfile::TempDir, StorePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        pool.writer
            .transaction(None, |tx| {
                tx.execute_batch(&format!(
                    "INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','local','local','now');
                     INSERT INTO space_state(singleton,space_id,updated_at) VALUES(1,'spc_01ARZ3NDEKTSV4RRFFQ69G5FAV','now');
                     INSERT INTO segments(segment_id,segment_uuid,created_at) VALUES(1,'one','now');
                     INSERT INTO segment_paths VALUES(1,1,NULL);
                     INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
                       VALUES('{A}','bot',1,'a','{{}}','now','now');
                     INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at) VALUES('{PROJECT}','p','folder','p','now','now');
                     INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,noise_public_key,role,scopes_json,paired_via,created_at)
                       VALUES('{DEVICE}','hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','owner','phone','ios','key','owner',
                       '[{{\"permission\":\"history.purge\",\"target\":{{\"agent\":\"{A}\"}}}}]','local_approval','now');"
                ))?;
                Ok(())
            })
            .unwrap();
        (dir, pool)
    }

    /// Append diary messages to A's stream and return their ids.
    fn append(pool: &StorePool, texts: &[&str]) -> Vec<String> {
        let texts: Vec<String> = texts.iter().map(|t| (*t).to_owned()).collect();
        pool.writer
            .transaction(None, move |tx| {
                let next: i64 = tx.query_row("SELECT coalesce(max(stream_seq),0)+1 FROM timeline_events", [], |r| r.get(0))?;
                let mut ids = Vec::new();
                for (n, text) in texts.iter().enumerate() {
                    let seq = next + n as i64;
                    let id = format!("evt_{seq:026}");
                    tx.execute("INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
                        VALUES(?,1,?,?,?,'cli','owner','user','message.user',json_object('text',?),'x','2026-12-20T23:30:00Z')",
                        (&id, seq, seq, A, text))?;
                    ids.push(id);
                }
                Ok(ids)
            })
            .unwrap()
    }

    fn find(db: &SearchDb, query: &str) -> Vec<String> {
        block_on(db.search(A.parse().unwrap(), query, NonZeroU32::new(50).unwrap()))
            .unwrap()
            .into_iter()
            .map(|hit| match hit {
                SearchHit::Event(id) => id.to_string(),
                SearchHit::Seal(id) => id,
            })
            .collect()
    }

    fn purge(pool: &StorePool, event: &str, key: &str) {
        let caller = StoreCaller::Device {
            id: DEVICE.parse().unwrap(),
            member_id: "owner".into(),
        };
        let target = PurgeTarget::Event {
            agent: A.parse().unwrap(),
            event: event.parse().unwrap(),
        };
        let review = block_on(pool.purge_preview(&caller, &target)).unwrap();
        let request = PurgeRequest {
            target,
            idempotency_key: key.into(),
            confirmed_scope_sha256: review.scope_sha256,
            grant: None,
            vendor_copies: false,
        };
        block_on(pool.purge(&caller, &request)).unwrap();
    }

    fn holds(path: &std::path::Path, marker: &str) -> bool {
        fs::read(path).is_ok_and(|b| b.windows(marker.len()).any(|w| w == marker.as_bytes()))
    }

    #[test]
    fn fts5_query_sanitizer_handles_punctuation_operators_and_short_cjk() {
        let (_dir, pool) = setup();
        let ids = append(
            &pool,
            &[
                "connect through sei-proxy today",
                "she typed \"unclosed and stopped",
                "the glob foo* stays literal",
                "use AND OR NOT with care",
                "修复缓存失效问题",
                "全文检索很快",
            ],
        );
        let db = SearchDb::open(&pool, "UTC").unwrap();
        block_on(db.flush()).unwrap();
        for (query, want) in [
            ("sei-proxy", vec![0]),
            ("\"unclosed", vec![1]),
            ("foo*", vec![2]),
            ("AND OR NOT", vec![3]),
            ("AND NOT", vec![3]),
            ("缓存失效", vec![4]),
            ("缓存", vec![4]),
            ("检索", vec![5]),
            ("\"", vec![1]),
            ("", vec![]),
            ("   ", vec![]),
            ("NEAR( a:b ) ^x -", vec![]),
        ] {
            let want: Vec<String> = want.iter().rev().map(|i: &usize| ids[*i].clone()).collect();
            assert_eq!(find(&db, query), want, "query {query:?}");
        }
    }

    #[test]
    fn a_batch_read_before_a_newer_purge_is_discarded() {
        let (_dir, pool) = setup();
        let db = SearchDb::open(&pool, "UTC").unwrap();
        let other = SearchDb::open(&pool, "UTC").unwrap();
        let ids = append(&pool, &["kept entry", MARKER]);
        // This batch is read while the marker is live. Before it is written, the purge lands
        // and another index writer applies it.
        let mut first = true;
        db.flush_with(|| {
            if std::mem::take(&mut first) {
                purge(&pool, &ids[1], "k1");
                block_on(other.flush()).unwrap();
            }
        })
        .unwrap();
        assert!(find(&db, MARKER).is_empty());
        assert_eq!(find(&db, "kept entry"), vec![ids[0].clone()]);
        assert!(block_on(db.collect_purges()).unwrap());
        let home = pool.path.parent().unwrap();
        assert!(!holds(&home.join("search.db"), MARKER));
        assert!(!holds(&home.join("search.db-wal"), MARKER));
    }

    #[test]
    fn the_owner_finds_text_by_agent_and_day_but_nothing_erased_and_a_damaged_index_is_remade() {
        let (_dir, pool) = setup();
        let long = format!("{} needle {}", "x".repeat(500), "y".repeat(500));
        let ids = append(&pool, &["plain needle", &long, MARKER]);
        let path = pool.path.with_file_name("search.db");
        fs::write(
            &path,
            "not a database at all, but long enough to be read as one",
        )
        .unwrap();
        // 23:30 UTC on Dec 20 is Dec 21 in Paris.
        let db = SearchDb::open(&pool, "Europe/Paris").unwrap();
        block_on(db.flush()).unwrap();
        let find = |query: &str, agent: Option<&str>, from: Option<&str>, to: Option<&str>| {
            let search = DiarySearch {
                query: query.into(),
                agent: agent.map(|a| a.parse().unwrap()),
                from: from.map(str::to_owned),
                to: to.map(str::to_owned),
                limit: 20,
            };
            block_on(db.search_all(&search)).unwrap()
        };
        let all = find("needle", None, None, None);
        assert_eq!(
            all.iter().map(|m| &m.event_id).collect::<Vec<_>>(),
            [&ids[1], &ids[0]]
        );
        assert!(all[0].excerpt.contains("needle") && all[0].excerpt.len() == 240);
        assert_eq!(all[0].date.as_deref(), Some("2026-12-21"));
        assert_eq!(
            find("needle", Some(A), Some("2026-12-21"), Some("2026-12-21")),
            all
        );
        assert!(find("needle", None, None, Some("2026-12-20")).is_empty());
        let other = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAW";
        assert!(find("needle", Some(other), None, None).is_empty());

        // The index has not heard of this purge yet.
        assert_eq!(find(MARKER, None, None, None).len(), 1);
        purge(&pool, &ids[2], "k1");
        assert!(find(MARKER, None, None, None).is_empty());
    }

    fn work_item(
        pool: &StorePool,
        id: &str,
        parent: Option<&str>,
        visibility: &str,
        summary: Option<&str>,
        artifacts: Option<&str>,
    ) {
        let row = (
            id.to_owned(),
            parent.map(str::to_owned),
            visibility.to_owned(),
            summary.map(str::to_owned),
            artifacts.map(str::to_owned),
        );
        pool.writer
            .transaction(None, move |tx| {
                tx.execute("INSERT INTO work_items(id,kind,parent_id,origin_role,project_id,title,visibility,result_summary,artifacts_json,created_at,updated_at)
                    VALUES(?1,'task',?2,'owner',?3,'title of '||?1,?4,?5,?6,'now','now')",
                    (&row.0, &row.1, PROJECT, &row.2, &row.3, &row.4))?;
                Ok(())
            })
            .unwrap();
    }

    fn results(db: &SearchDb, query: &str) -> Vec<String> {
        block_on(db.search_results(
            PROJECT.parse().unwrap(),
            query,
            NonZeroU32::new(50).unwrap(),
        ))
        .unwrap()
        .into_iter()
        .map(|r| {
            let v: serde_json::Value = serde_json::from_str(&r).unwrap();
            format!(
                "{}/{}",
                v["work_item"].as_str().unwrap(),
                v["artifact_id"].as_str().unwrap_or("report")
            )
        })
        .collect()
    }

    #[test]
    fn diary_and_shared_results_never_cross_and_follow_the_strictest_scope() {
        let (_dir, pool) = setup();
        let diary = append(&pool, &["diary says ZQ-partition"]);
        work_item(
            &pool,
            "wrk_shared",
            None,
            "project_shared",
            Some("result says ZQ-partition"),
            Some(
                r#"[{"artifact_id":"art_1","visibility":"project_shared","summary":"artifact ZQ-partition"},
                     {"artifact_id":"art_2","summary":"no scope means restricted ZQ-partition"}]"#,
            ),
        );
        work_item(
            &pool,
            "wrk_private",
            None,
            "restricted",
            Some("private ZQ-partition"),
            None,
        );
        work_item(
            &pool,
            "wrk_child",
            Some("wrk_private"),
            "project_shared",
            Some("child of private ZQ-partition"),
            None,
        );
        let db = SearchDb::open(&pool, "UTC").unwrap();
        block_on(db.flush()).unwrap();
        // Full-text and the short-term scan apply the same partition.
        for query in ["ZQ-partition", "ZQ"] {
            assert_eq!(find(&db, query), diary, "query {query}");
            assert_eq!(
                results(&db, query),
                vec!["wrk_shared/report", "wrk_shared/art_1"],
                "query {query}"
            );
        }
        // Narrowing the scope removes the result on the next flush.
        pool.writer
            .transaction(None, |tx| {
                tx.execute(
                    "UPDATE work_items SET visibility='restricted' WHERE id='wrk_shared'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        block_on(db.flush()).unwrap();
        assert!(results(&db, "ZQ-partition").is_empty());
    }

    #[test]
    fn purge_completion_waits_for_readers_and_rebuild_keeps_secure_delete() {
        let (_dir, pool) = setup();
        let ids = append(&pool, &[MARKER]);
        let db = SearchDb::open(&pool, "UTC").unwrap();
        block_on(db.flush()).unwrap();
        assert_eq!(find(&db, MARKER), ids);
        let home = pool.path.parent().unwrap().to_owned();
        let reader = Connection::open(home.join("search.db")).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM diary_fts;")
            .unwrap();
        purge(&pool, &ids[0], "k1");
        // The index drops the row, but a reader still pins the WAL, so cleanup is not complete.
        assert!(!block_on(db.collect_purges()).unwrap());
        assert!(find(&db, MARKER).is_empty());
        reader.execute_batch("COMMIT").unwrap();
        assert!(block_on(db.collect_purges()).unwrap());
        assert!(!holds(&home.join("search.db"), MARKER));
        assert!(!holds(&home.join("search.db-wal"), MARKER));
        block_on(db.rebuild()).unwrap();
        let secure: i64 = reader
            .query_row(
                "SELECT v FROM diary_fts_config WHERE k='secure-delete'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(secure, 1);
        assert!(find(&db, MARKER).is_empty());
    }

    #[test]
    fn a_finished_purge_leaves_nothing_in_the_unused_part_of_a_page() {
        let (_dir, pool) = setup();
        let home = pool.path.parent().unwrap().to_owned();
        let ids = append(&pool, &[MARKER]);
        let index = SearchDb::open(&pool, "UTC").unwrap();
        block_on(index.flush()).unwrap();
        // Rows of changing size, as titles and waiting inputs are, that all go in the end.
        let crowd = |db: &Connection| -> rusqlite::Result<Vec<(i64, i64)>> {
            db.execute_batch(
                "CREATE TABLE crowd(k TEXT PRIMARY KEY, n INTEGER, v TEXT) STRICT; CREATE INDEX crowd_v ON crowd(v);",
            )?;
            let mut seed = 7_u64;
            let mut next = |below: u64| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (seed >> 33) % below
            };
            for n in 0..400_i64 {
                let v = format!("{MARKER}{}", "x".repeat(next(700) as usize));
                db.execute(
                    "INSERT INTO crowd VALUES(?,?,?)",
                    (format!("{:08}", next(99_999_999)), n, v),
                )?;
                let v = format!("{MARKER}{}", "y".repeat(next(1500) as usize));
                db.execute(
                    "UPDATE crowd SET v=? WHERE n=? AND n%3=0",
                    (v, next(n as u64 + 1) as i64),
                )?;
            }
            db.execute_batch("DELETE FROM crowd WHERE n%5=1; UPDATE crowd SET v='';")?;
            db.prepare("SELECT rowid,n FROM crowd ORDER BY rowid")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        };
        let before = pool
            .writer
            .transaction(None, move |tx| Ok(crowd(tx)?))
            .unwrap();
        crowd(&index.inner.writer.lock().unwrap()).unwrap();
        assert!(pool.writer.maintenance.truncate().unwrap());
        assert!(SearchDb::truncate(&index.inner.writer.lock().unwrap()).unwrap());
        purge(&pool, &ids[0], "k1");
        // No row has it any more, and both files still do: `secure_delete` alone is not enough.
        assert!(pool.writer.maintenance.truncate().unwrap());
        let files = ["sei.db", "search.db", "sei.db-wal", "search.db-wal"].map(|f| home.join(f));
        assert!(files[..2].iter().all(|file| holds(file, MARKER)));
        assert!(block_on(pool.collect_purges()).unwrap());
        assert!(block_on(index.collect_purges()).unwrap());
        for file in &files {
            assert!(!holds(file, MARKER), "{file:?}");
        }
        // The index finds archives by row ID, so those must not change.
        let after = pool.read(|db| {
            let mut query = db.prepare("SELECT rowid,n FROM crowd ORDER BY rowid")?;
            let rows = query.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        });
        assert_eq!(after.unwrap(), before);
    }

    #[test]
    fn diary_dates_follow_the_users_zone_and_a_zone_change_rebuilds() {
        let (_dir, pool) = setup();
        append(&pool, &["late evening entry"]);
        let date = |pool: &StorePool| -> String {
            Connection::open(pool.path.with_file_name("search.db"))
                .unwrap()
                .query_row("SELECT diary_date FROM diary_fts", [], |r| r.get(0))
                .unwrap()
        };
        // 23:30 UTC on Dec 20 is already Dec 21 in Shanghai.
        block_on(SearchDb::open(&pool, "UTC").unwrap().flush()).unwrap();
        assert_eq!(date(&pool), "2026-12-20");
        block_on(SearchDb::open(&pool, "Asia/Shanghai").unwrap().flush()).unwrap();
        assert_eq!(date(&pool), "2026-12-21");
        assert!(SearchDb::open(&pool, "Mars/Olympus").is_err());
    }

    /// M0 Gate #4.
    #[test]
    fn search_db_fts5_p95_under_20ms_on_10k_mixed_cjk_english_entries() {
        let (dir, pool) = setup();
        let words = [
            "缓存",
            "失效",
            "检索",
            "部署",
            "回滚",
            "deploy",
            "rollback",
            "cache",
            "proxy",
            "latency",
            "索引重建",
            "trigram",
        ];
        let texts: Vec<String> = (0..10_000)
            .map(|n: usize| {
                format!(
                    "{} {} {} 第{n}条 entry-{n}",
                    words[n % 12],
                    words[(n * 7) % 12],
                    words[(n * 5 + 3) % 12]
                )
            })
            .collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        append(&pool, &refs[..5_000]);
        let db = SearchDb::open(&pool, "Asia/Shanghai").unwrap();
        block_on(db.flush()).unwrap();
        append(&pool, &refs[5_000..]);
        block_on(db.flush()).unwrap();
        let queries = [
            "缓存 deploy",
            "索引重建",
            "rollback",
            "entry-4242",
            "latency proxy",
            "trigram 检索",
            "回滚",
            "第99",
        ];
        let incremental: Vec<Vec<String>> = queries.iter().map(|q| find(&db, q)).collect();
        assert_eq!(incremental[3], vec![format!("evt_{:026}", 4243)]);
        let mut timings = Vec::new();
        for round in 0..25 {
            for q in queries {
                let start = Instant::now();
                let _ = find(&db, q);
                if round > 0 {
                    timings.push(start.elapsed());
                }
            }
        }
        timings.sort();
        let p95 = timings[timings.len() * 95 / 100];
        eprintln!("search P95 {p95:?} over {} queries", timings.len());
        assert!(p95 < Duration::from_millis(20), "P95 {p95:?}");
        // Deleting the whole file and rebuilding gives the same answers.
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(dir.path().join(format!("space/search.db{suffix}")));
        }
        let db = SearchDb::open(&pool, "Asia/Shanghai").unwrap();
        block_on(db.flush()).unwrap();
        let rebuilt: Vec<Vec<String>> = queries.iter().map(|q| find(&db, q)).collect();
        assert_eq!(rebuilt, incremental);
    }
}
