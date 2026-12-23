//! Copies of the database that Sei makes by itself. They lie in the Space and share its files, so
//! they help against a damaged database, not against a lost disk.
use super::{Result, StoreError, StorePool, purge, transfer};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

const DIR: &str = "backups";
const AUTO: &str = "backups/auto";
const KEEP: usize = 5;
const LIMIT: Duration = Duration::from_secs(300);

/// Purges that took effect in this database. They are numbered from 1 without a gap.
fn purges(db: &Connection) -> Result<u64> {
    let count: i64 = db.query_row(
        "SELECT count(*) FROM rpc_idempotency_receipts
         WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%' AND response_json IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    Ok(count.unsigned_abs())
}

/// Whether the copy is whole and knows of every purge up to this one.
fn covers(copy: &Path, order: u64) -> bool {
    let check = || -> Result<bool> {
        let db = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if purges(&db)? < order {
            return Ok(false);
        }
        let state: String = db.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
        Ok(state == "ok")
    };
    check().unwrap_or(false)
}

/// The copies there are, oldest first. What a killed daemon did not finish is removed.
fn list(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut all = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with(".tmp") {
            fs::remove_file(&path)?;
        } else if let Some(Ok(number)) = name.strip_suffix(".db").map(str::parse) {
            all.push((number, path));
        }
    }
    all.sort();
    Ok(all)
}

impl StorePool {
    /// Make a copy if the newest one is older than `every` and something was written since.
    /// A purge waits for this, so that no copy from before it can appear after it.
    pub fn back_up_if_due(&self, every: Duration) -> Result<bool> {
        let made = self.back_up(every);
        let why = made.as_ref().err().map(ToString::to_string);
        *self.writer.maintenance.no_backup.lock().unwrap() = why;
        made
    }

    fn back_up(&self, every: Duration) -> Result<bool> {
        let _serial = self.purge_lock.lock().unwrap();
        let home = self.path.parent().unwrap();
        let there = match purge::record_dir(home, AUTO, false)? {
            Some(dir) => list(&dir)?,
            None => Vec::new(),
        };
        let last = match there.last() {
            Some((_, path)) => fs::metadata(path)?.modified()?,
            None => (fs::metadata(&self.path)?.created()).unwrap_or(SystemTime::UNIX_EPOCH),
        };
        if self.written()? <= last || last.elapsed().is_ok_and(|age| age < every) {
            return Ok(false);
        }
        // An older state that was put back must not push out the copies of the later one, and an
        // unfinished purge makes its own.
        let skip = self.read(|db| {
            let open = "SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND state='pending'";
            Ok(transfer::is_frozen(db)? || db.prepare_cached(open)?.exists([])?)
        })?;
        if skip {
            return Ok(false);
        }
        self.make(there.last().map_or(1, |(number, _)| number + 1), 0)?;
        for (_, path) in there.iter().rev().skip(KEEP - 1) {
            fs::remove_file(path)?;
        }
        Ok(true)
    }

    /// Leave no copy that was made before this purge. A new one is there first.
    pub(super) fn replace_backups(&self, order: u64) -> Result<()> {
        let home = self.path.parent().unwrap();
        let there = match purge::record_dir(home, AUTO, false)? {
            Some(dir) => list(&dir)?,
            None => Vec::new(),
        };
        let (kept, old): (Vec<_>, Vec<_>) =
            (there.iter()).partition(|(_, path)| covers(path, order));
        if kept.is_empty() {
            self.make(there.last().map_or(1, |(number, _)| number + 1), order)?;
        }
        for (_, path) in &old {
            fs::remove_file(path)?;
        }
        if let Some(dir) = purge::record_dir(home, AUTO, false)? {
            File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    /// When the newest automatic copy was made, and whether it is whole.
    pub(super) fn newest(&self) -> Result<Option<(SystemTime, bool)>> {
        let _serial = self.purge_lock.lock().unwrap();
        let Some(dir) = purge::record_dir(self.path.parent().unwrap(), AUTO, false)? else {
            return Ok(None);
        };
        let Some((_, path)) = list(&dir)?.pop() else {
            return Ok(None);
        };
        Ok(Some((fs::metadata(&path)?.modified()?, covers(&path, 0))))
    }

    /// When something was last written to the database.
    fn written(&self) -> Result<SystemTime> {
        let mut last = fs::metadata(&self.path)?.modified()?;
        if let Ok(log) = fs::metadata(self.path.with_extension("db-wal"))
            && log.len() > 0
        {
            last = last.max(log.modified()?);
        }
        Ok(last)
    }

    fn make(&self, number: u64, order: u64) -> Result<()> {
        let home = self.path.parent().unwrap();
        self.writer.maintenance.check_copy()?;
        purge::record_dir(home, DIR, true)?;
        let dir = purge::record_dir(home, AUTO, true)?.ok_or(StoreError::Reconcile)?;
        // Else the checkpoint that comes later looks like a write.
        self.writer.maintenance.checkpoint()?;
        // The copy is as old as what it shows. Comparing with the clock would miss a write that
        // came right after, because file times are coarse.
        let written = self.written()?;
        let copy = self.snapshot(&dir, Instant::now() + LIMIT, || false)?;
        if !covers(copy.path(), order) {
            return Err(StoreError::Reconcile);
        }
        copy.as_file().set_modified(written)?;
        copy.as_file().sync_all()?;
        (copy.persist_noclobber(dir.join(format!("{number:020}.db")))).map_err(|e| e.error)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}
