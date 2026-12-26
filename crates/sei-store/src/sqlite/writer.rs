//! One writer owns the space lock until its last transaction has ended.
use super::{Result, StoreError, maintenance::Maintenance};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::{
    fs::File,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Everybody waits for a write that takes this long. With 750 MB of history and a backup under way,
/// the longest one measured took less than half a second.
const SLOW: Duration = Duration::from_secs(2);
const LATELY: Duration = Duration::from_secs(60 * 60);

type Job = Box<dyn FnOnce(&mut Connection, &Health) + Send>;

pub(super) struct Health {
    poisoned: AtomicBool,
    active_since: Mutex<Option<Instant>>,
    failures: AtomicUsize,
    hard_limit: Duration,
    /// The last write that took long, and when it ended.
    slow: Mutex<Option<(Instant, Duration)>>,
}

impl Health {
    pub fn check(&self) -> Result<()> {
        if self
            .active_since
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() >= self.hard_limit)
        {
            return Err(self.poison());
        }
        if self.poisoned.load(Ordering::Acquire) {
            Err(StoreError::Unknown)
        } else {
            Ok(())
        }
    }
    fn ended(&self) {
        let began = self.active_since.lock().unwrap().take();
        if let Some(took) = began.map(|t| t.elapsed()).filter(|took| *took >= SLOW) {
            *self.slow.lock().unwrap() = Some((Instant::now(), took));
        }
    }
    /// How long a write took lately, if that was too long.
    pub fn slow(&self) -> Option<Duration> {
        let slow = *self.slow.lock().unwrap();
        slow.filter(|(at, _)| at.elapsed() < LATELY)
            .map(|(_, took)| took)
    }
    fn poison(&self) -> StoreError {
        self.poisoned.store(true, Ordering::Release);
        StoreError::Unknown
    }
}

pub(super) struct Writer {
    sender: Option<mpsc::Sender<Job>>,
    pub health: Arc<Health>,
    pub maintenance: Arc<Maintenance>,
    writer: Option<thread::JoinHandle<()>>,
    stop: Option<mpsc::Sender<()>>,
    monitor: Option<thread::JoinHandle<()>>,
}

fn io_failure(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Io(_)
            | StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: rusqlite::ErrorCode::SystemIoFailure
                        | rusqlite::ErrorCode::DiskFull
                        | rusqlite::ErrorCode::FileLockingProtocolFailed,
                    ..
                },
                _
            ))
    )
}

fn run_transaction<T>(
    db: &mut Connection,
    health: &Health,
    room: Result<()>,
    f: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let result = (|| {
        health.check()?;
        room?;
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = match f(&transaction).and_then(|v| health.check().map(|_| v)) {
            Ok(v) => v,
            Err(e) => {
                if transaction.rollback().is_err() {
                    return Err(health.poison());
                }
                return Err(e);
            }
        };
        if let Err(e) = transaction.commit() {
            let error = StoreError::from(e);
            if io_failure(&error) || !db.is_autocommit() {
                return Err(health.poison());
            }
            return Err(error);
        }
        health.check()?;
        Ok(value)
    })();
    if result.as_ref().is_err_and(io_failure) {
        if health.failures.fetch_add(1, Ordering::AcqRel) >= 1 {
            health.poison();
        }
    } else {
        health.failures.store(0, Ordering::Release);
    }
    result
}

impl Writer {
    pub fn start(
        mut db: Connection,
        owner: File,
        maintenance: Arc<Maintenance>,
        hard_limit: Duration,
    ) -> Result<Self> {
        db.execute_batch("CREATE TEMP TABLE checked_prefix(segment_id INTEGER PRIMARY KEY,through_seq INTEGER NOT NULL);
            CREATE TEMP TABLE live_handoffs(intent_id TEXT PRIMARY KEY, path_version INTEGER NOT NULL,
                previous TEXT, reset_seq INTEGER NOT NULL, thread INTEGER NOT NULL)")?;
        let writer_maintenance = maintenance.clone();
        let (sender, rx) = mpsc::channel::<Job>();
        let health = Arc::new(Health {
            poisoned: AtomicBool::new(false),
            active_since: Mutex::new(None),
            failures: AtomicUsize::new(0),
            hard_limit,
            slow: Mutex::new(None),
        });
        let writer_health = health.clone();
        let writer = thread::Builder::new()
            .name("sei-sqlite-writer".into())
            .spawn(move || {
                let _owner = owner;
                let interval = Duration::from_secs(60);
                let mut sweep = Instant::now();
                let mut cursor = None;
                let mut idle = false;
                while writer_health.check().is_ok() {
                    if Instant::now() >= sweep {
                        *writer_health.active_since.lock().unwrap() = Some(Instant::now());
                        let room = writer_maintenance.check_space();
                        let result = run_transaction(&mut db, &writer_health, room, |tx| {
                            let next =
                                super::maintenance::prune_expired_receipts(tx, cursor.as_ref())?;
                            if idle && next.is_none() {
                                tx.execute_batch("PRAGMA optimize=0x10002")?;
                            }
                            Ok(next)
                        });
                        writer_health.ended();
                        let mut delay = interval;
                        if let Ok(next) = result {
                            cursor = next;
                            if cursor.is_some() {
                                delay = Duration::ZERO;
                            }
                        }
                        sweep = Instant::now() + delay;
                    }
                    let next = rx.recv_timeout(sweep.saturating_duration_since(Instant::now()));
                    if writer_health.check().is_err() {
                        break;
                    }
                    match next {
                        Ok(job) => {
                            *writer_health.active_since.lock().unwrap() = Some(Instant::now());
                            job(&mut db, &writer_health);
                            writer_health.ended();
                            idle = false;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => idle = true,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if writer_health.check().is_ok() {
                    let _ = db.execute_batch("PRAGMA optimize=0x10002");
                }
                drop(db);
                // The last write is done. A reader can prevent this; the next open then reads
                // the log, and nothing is lost.
                if writer_health.check().is_ok() {
                    let _ = writer_maintenance.truncate();
                }
            })?;
        let (stop, stopped) = mpsc::channel();
        let monitor_health = health.clone();
        let checkpoint = maintenance.clone();
        let monitor = thread::Builder::new()
            .name("sei-sqlite-monitor".into())
            .spawn(move || {
                let mut last = Instant::now();
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(Duration::from_millis(100))
                {
                    if monitor_health.check().is_err() {
                        break;
                    }
                    if last.elapsed() >= Duration::from_secs(30) {
                        if checkpoint.checkpoint().is_err_and(|e| io_failure(&e))
                            && monitor_health.failures.fetch_add(1, Ordering::AcqRel) >= 1
                        {
                            monitor_health.poison();
                        }
                        last = Instant::now();
                    }
                }
            })?;
        Ok(Self {
            maintenance,
            sender: Some(sender),
            health,
            writer: Some(writer),
            stop: Some(stop),
            monitor: Some(monitor),
        })
    }

    fn send<T: Send + 'static>(
        &self,
        stream: Option<sei_types::id::AgentId>,
        room: fn(&Maintenance) -> Result<()>,
        f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.health.check()?;
        let maintenance = self.maintenance.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.sender
            .as_ref()
            .unwrap()
            .send(Box::new(move |db, health| {
                let result = run_transaction(db, health, room(&maintenance), |tx| {
                    if let Some(agent) = stream {
                        super::upcast::fence_writer(tx, agent)?;
                    }
                    f(tx)
                });
                let _ = tx.send(result);
            }))
            .map_err(|_| self.health.poison())?;
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => {
                    self.health.check()?;
                    return result;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.health.check()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.health.poison()),
            }
        }
    }

    /// Write the whole database anew. `secure_delete` clears what is deleted, but not the old bytes
    /// that a page keeps in its unused part after SQLite moved rows to another page.
    // shortcut: writes wait about 4 s per GB; measure before a Space is expected to hold tens of GB.
    pub fn rewrite(&self) -> Result<()> {
        self.health.check()?;
        let maintenance = self.maintenance.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.sender
            .as_ref()
            .unwrap()
            .send(Box::new(move |db, health| {
                // This takes as long as the database is large; it is not a write that is stuck.
                *health.active_since.lock().unwrap() = None;
                let done = maintenance.check_rewrite();
                let _ = tx.send(done.and_then(|()| Ok(db.execute_batch("VACUUM")?)));
            }))
            .map_err(|_| self.health.poison())?;
        rx.recv().map_err(|_| self.health.poison())?
    }
}

/// The writer as one caller may use it.
#[derive(Clone)]
pub(super) struct Handle {
    pub writer: std::sync::Arc<Writer>,
    /// What a device was let in for. Checked again in every transaction made with this handle.
    pub acting: Option<super::authorization::Acting>,
}

impl From<Writer> for Handle {
    fn from(writer: Writer) -> Self {
        Self {
            writer: writer.into(),
            acting: None,
        }
    }
}

impl std::ops::Deref for Handle {
    type Target = Writer;

    fn deref(&self) -> &Writer {
        &self.writer
    }
}

impl Handle {
    pub fn transaction<T: Send + 'static>(
        &self,
        stream: Option<sei_types::id::AgentId>,
        f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.send(stream, Maintenance::check_space, f)
    }

    /// Store how work ended, also when too little is free for anything new.
    pub fn ending<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.send(None, Maintenance::check_reserve, f)
    }

    fn send<T: Send + 'static>(
        &self,
        stream: Option<sei_types::id::AgentId>,
        room: fn(&Maintenance) -> Result<()>,
        f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let Some(acting) = self.acting else {
            return self.writer.send(stream, room, f);
        };
        self.writer.send(stream, room, move |tx| {
            acting.check(tx)?;
            f(tx)
        })
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(h) = self.monitor.take() {
            let _ = h.join();
        }
        drop(self.sender.take());
        if self.health.check().is_ok()
            && let Some(h) = self.writer.take()
        {
            let _ = h.join();
        }
    }
}
