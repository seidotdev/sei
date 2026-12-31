use super::{Result, StoreError, migrate};
use rusqlite::Connection;
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct WalStatus {
    pub wal_bytes: u64,
    pub free_bytes: u64,
    pub pending_pages: u64,
    pub oldest_reader: Option<Duration>,
}

/// The database asks SQLite to keep at most 128 MB of it. It is larger while a backup reads.
const LOG: u64 = 512 * 1024 * 1024;

/// Something is wrong with the Space's storage.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Problem {
    pub kind: &'static str,
    pub text: String,
}

impl Problem {
    pub fn new(kind: &'static str, text: String) -> Self {
        Self { kind, text }
    }
}

/// Leave unresolved operations and permanent receipts available for reconciliation.
pub(super) fn prune_expired_receipts(
    tx: &rusqlite::Transaction<'_>,
    after: Option<&(String, i64)>,
) -> Result<Option<(String, i64)>> {
    const PAGE: u16 = 256;
    let (expires, seq) = after.map_or(("", 0), |(expires, seq)| (expires.as_str(), *seq));
    // Bound the candidates, including pending rows. The expiry index ends with the rowid.
    let mut query = tx.prepare_cached(
        "SELECT expires_at,seq FROM rpc_idempotency_receipts
         WHERE (expires_at,seq) > (?1,?2) AND expires_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now')
         ORDER BY expires_at,seq LIMIT ?3",
    )?;
    let page = query
        .query_map((expires, seq, PAGE), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut delete = tx.prepare_cached(
        "DELETE FROM rpc_idempotency_receipts WHERE seq=? AND kind IN ('rpc','webhook_replay')
         AND (state='completed' OR (kind='rpc' AND response_json IS NOT NULL)) AND julianday(expires_at)<=julianday('now')",
    )?;
    for (_, id) in &page {
        delete.execute([id])?;
    }
    Ok(if page.len() == usize::from(PAGE) {
        page.into_iter().last()
    } else {
        None
    })
}

/// Below this, nothing more may be written by those that Sei runs.
const FLOOR: u64 = 512 << 20;

/// How many bytes have to be free. A file that says otherwise, in MiB, is for trying this out.
pub fn floor(file: Option<&str>) -> u64 {
    let told = file.and_then(|file| std::fs::read_to_string(file).ok());
    let told = told.and_then(|mb| mb.trim().parse::<u64>().ok());
    told.map_or(FLOOR, |mb| mb << 20)
}

/// How much is free where `dir` is, when that is less than `floor`. `was` is whether it was so
/// before: then it takes twice as much to go on.
/// shortcut: this looks at the disk of Sei's own files; a project on another disk is not seen.
pub fn short_of_space(dir: &std::path::Path, floor: u64, was: bool) -> Result<Option<u64>> {
    let free = fs2::available_space(dir)?;
    Ok((free < floor * (1 + u64::from(was))).then_some(free))
}

pub(super) struct Maintenance {
    path: PathBuf,
    reserve: u64,
    pub floor: AtomicU64,
    pending: AtomicU64,
    next_reader: AtomicU64,
    readers: Mutex<BTreeMap<u64, Instant>>,
    /// Why the last automatic backup was not made.
    pub no_backup: Mutex<Option<String>>,
    /// What else the daemon has to say.
    pub notices: Mutex<Vec<Problem>>,
}

pub(super) struct ReadGuard<'a>(&'a Maintenance, u64);
impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        self.0.readers.lock().unwrap().remove(&self.1);
    }
}

impl Maintenance {
    pub fn new(path: PathBuf, reserve: u64) -> Self {
        Self {
            path,
            reserve,
            floor: FLOOR.into(),
            pending: 0.into(),
            next_reader: 0.into(),
            readers: Default::default(),
            no_backup: Default::default(),
            notices: Default::default(),
        }
    }
    pub fn reading(&self) -> ReadGuard<'_> {
        let id = self.next_reader.fetch_add(1, Ordering::Relaxed);
        self.readers.lock().unwrap().insert(id, Instant::now());
        ReadGuard(self, id)
    }
    pub fn status(&self) -> Result<WalStatus> {
        let wal_bytes = match fs::metadata(self.path.with_extension("db-wal")) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        Ok(WalStatus {
            wal_bytes,
            free_bytes: fs2::available_space(&self.path)?,
            oldest_reader: self
                .readers
                .lock()
                .unwrap()
                .values()
                .min()
                .map(Instant::elapsed),
            pending_pages: self.pending.load(Ordering::Acquire),
        })
    }
    pub fn check_space(&self) -> Result<()> {
        if self.full(&self.status()?) {
            return Err(StoreError::DiskPressure);
        }
        Ok(())
    }
    /// Whether what ends work can still be stored. Most of the reserve is kept for that. Below
    /// this, a commit could fail halfway, and then nothing is stored until the next start.
    pub fn check_reserve(&self) -> Result<()> {
        if self.status()?.free_bytes < self.reserve / 8 {
            return Err(StoreError::DiskPressure);
        }
        Ok(())
    }
    fn full(&self, status: &WalStatus) -> bool {
        status.free_bytes < self.reserve.max(status.wal_bytes)
    }

    pub fn short(&self, was: bool) -> Result<Option<u64>> {
        short_of_space(&self.path, self.floor.load(Ordering::Relaxed), was)
    }

    /// What somebody has to know about, each with what to do about it.
    pub fn problems(&self) -> Vec<Problem> {
        let status = match self.status() {
            Ok(status) => status,
            Err(e) => {
                return vec![Problem::new(
                    "files",
                    format!("Sei cannot look at its files: {e}"),
                )];
            }
        };
        let mut problems = Vec::new();
        let mb = |bytes: u64| bytes >> 20;
        if self.full(&status) {
            let free = mb(status.free_bytes);
            problems.push(Problem::new("space", format!(
                "The disk is full: {free} MB are free. Nothing new is stored until there is more room. \
                 Free some; Sei then goes on by itself."
            )));
        } else if let Ok(Some(free)) = self.short(false) {
            let free = mb(free);
            let agents = if cfg!(windows) {
                "What agents ran on this machine was ended, and nothing new begins until there is \
                 more room. Free some; then ask again for what was interrupted."
            } else {
                "The agents that work on this machine stand still until there is more room. Free \
                 some; they then go on by themselves."
            };
            problems.push(Problem::new(
                "space",
                format!("The disk is nearly full: {free} MB are free. {agents}"),
            ));
        }
        if status.wal_bytes > LOG {
            let log = mb(status.wal_bytes);
            problems.push(Problem::new("log", format!(
                "The log of the database has grown to {log} MB, because something keeps reading an old \
                 state of it. If another program has `sei.db` open, close it."
            )));
        }
        if let Some(why) = &*self.no_backup.lock().unwrap() {
            problems.push(Problem::new(
                "backup",
                format!("No automatic backup is made: {why}."),
            ));
        }
        problems.extend(self.notices.lock().unwrap().iter().cloned());
        problems
    }

    /// Whether the database can be rewritten: once beside it, once through its WAL.
    pub fn check_rewrite(&self) -> Result<()> {
        let size = fs::metadata(&self.path)?.len();
        if fs2::available_space(&self.path)? < self.reserve + 2 * size {
            return Err(StoreError::DiskPressure);
        }
        Ok(())
    }
    /// Whether there is room for one more copy of the database.
    pub fn check_copy(&self) -> Result<()> {
        let size = fs::metadata(&self.path)?.len();
        if fs2::available_space(&self.path)? < self.reserve + size {
            return Err(StoreError::DiskPressure);
        }
        Ok(())
    }
    pub fn checkpoint(&self) -> Result<()> {
        let db =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        migrate::configure(&db, true)?;
        db.busy_timeout(Duration::ZERO)?;
        let (log, done): (i64, i64) = db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(1)?, r.get(2)?))
        })?;
        self.pending
            .store((log - done).max(0) as u64, Ordering::Release);
        Ok(())
    }

    /// Checkpoint every frame and empty the WAL. Return false when a reader prevents it.
    pub fn truncate(&self) -> Result<bool> {
        let db =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        migrate::configure(&db, true)?;
        // Most readers are done in a moment.
        db.busy_timeout(Duration::from_secs(1))?;
        match db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        }) {
            Ok(result) => Ok(result == (0, 0, 0)),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy =>
            {
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
}
