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

pub(super) struct Maintenance {
    path: PathBuf,
    reserve: u64,
    pending: AtomicU64,
    next_reader: AtomicU64,
    readers: Mutex<BTreeMap<u64, Instant>>,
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
            pending: 0.into(),
            next_reader: 0.into(),
            readers: Default::default(),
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
        let status = self.status()?;
        if status.free_bytes < self.reserve.max(status.wal_bytes) {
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
}
