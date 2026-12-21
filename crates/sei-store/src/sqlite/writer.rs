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

type Job = Box<dyn FnOnce(&mut Connection, &Health) + Send>;

pub(super) struct Health {
    poisoned: AtomicBool,
    active_since: Mutex<Option<Instant>>,
    failures: AtomicUsize,
    hard_limit: Duration,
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

impl Writer {
    pub fn start(
        mut db: Connection,
        owner: File,
        maintenance: Arc<Maintenance>,
        hard_limit: Duration,
    ) -> Result<Self> {
        let (sender, rx) = mpsc::channel::<Job>();
        let health = Arc::new(Health {
            poisoned: AtomicBool::new(false),
            active_since: Mutex::new(None),
            failures: AtomicUsize::new(0),
            hard_limit,
        });
        let writer_health = health.clone();
        let writer = thread::Builder::new()
            .name("sei-sqlite-writer".into())
            .spawn(move || {
                let _owner = owner;
                loop {
                    match rx.recv_timeout(Duration::from_secs(60)) {
                        Ok(job) if writer_health.check().is_ok() => {
                            *writer_health.active_since.lock().unwrap() = Some(Instant::now());
                            job(&mut db, &writer_health);
                            *writer_health.active_since.lock().unwrap() = None;
                        }
                        Ok(_) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) if writer_health.check().is_ok() => {
                            *writer_health.active_since.lock().unwrap() = Some(Instant::now());
                            let result = db.execute_batch("PRAGMA optimize=0x10002");
                            if result.is_err_and(|e| io_failure(&StoreError::Sqlite(e)))
                                && writer_health.failures.fetch_add(1, Ordering::AcqRel) >= 1
                            {
                                writer_health.poison();
                            }
                            *writer_health.active_since.lock().unwrap() = None;
                        }
                        Err(_) => break,
                    }
                }
                if writer_health.check().is_ok() {
                    let _ = db.execute_batch("PRAGMA optimize=0x10002");
                }
                drop(db);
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

    pub fn transaction<T: Send + 'static>(
        &self,
        stream: Option<sei_types::id::AgentId>,
        f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.health.check()?;
        let maintenance = self.maintenance.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.sender
            .as_ref()
            .unwrap()
            .send(Box::new(move |db, health| {
                let result = (|| {
                    health.check()?;
                    maintenance.check_space()?;
                    let transaction =
                        db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let guard = stream.map_or(Ok(()), |agent| {
                        super::upcast::require_writable(&transaction, agent)
                    });
                    let value = match guard
                        .and_then(|_| f(&transaction))
                        .and_then(|v| health.check().map(|_| v))
                    {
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
