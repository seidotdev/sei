use super::{Result, StoreError, migrate};
use rusqlite::Connection;
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

pub(super) fn private_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    let file = match sei_os::fs::create(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            sei_os::fs::private(options.read(true).write(true)).open(path)?
        }
        made => made?,
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(StoreError::UnsupportedDirectory(
            "expected a regular file".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(windows)]
    if !sei_os::fs::is_private_file(&file)? {
        return Err(StoreError::UnsupportedDirectory(format!(
            "{} is not yours, or others on this computer get at it",
            path.display()
        )));
    }
    Ok(file)
}

/// A file in `dir` for this user alone that is gone when it is dropped.
pub(super) fn temporary(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().make_in(dir, sei_os::fs::create)
}

/// Copy what `src` shows now into the empty file at `to`. `check` runs before each step.
pub(super) fn copy(src: &Connection, to: &Path, check: impl Fn() -> Result<()>) -> Result<()> {
    use rusqlite::backup::{Backup, StepResult};
    let mut dst = Connection::open(to)?;
    let snapshot = src.unchecked_transaction()?;
    // The view is fixed by the first read. Without one, each write from elsewhere would make the
    // copy start over.
    snapshot.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
    let backup = Backup::new(&snapshot, &mut dst)?;
    loop {
        check()?;
        match backup.step(64)? {
            StepResult::Done => break,
            StepResult::More => {}
            _ => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
    drop(backup);
    snapshot.commit()?;
    dst.execute_batch("PRAGMA journal_mode=DELETE")?;
    Ok(())
}

/// How many connections for reading are open at once. To open one costs more than most reads.
const READERS: usize = 8;
/// How long a read waits for one of them. It gets its own after that, so nothing can stand still
/// for good. That must stay rare: many that each open one make all of them slower.
const PATIENCE: Duration = Duration::from_secs(5);

thread_local! {
    /// How many readers this thread has. A read inside of another one must not wait for it.
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
struct Readers {
    /// Those that nobody uses, and how many are in use.
    state: Mutex<(Vec<Connection>, usize)>,
    back: Condvar,
}

/// Goes back when it is dropped.
struct Reader {
    /// `None` until its user has opened it.
    db: Option<Connection>,
    of: Arc<Readers>,
}

impl Readers {
    fn lend(self: &Arc<Self>) -> Reader {
        let state = self.state.lock().unwrap();
        let inside = HELD.get() > 0;
        let busy = |(idle, used): &mut (Vec<Connection>, usize)| {
            !inside && idle.is_empty() && *used >= READERS
        };
        let mut state = (self.back.wait_timeout_while(state, PATIENCE, busy))
            .unwrap()
            .0;
        state.1 += 1;
        HELD.set(HELD.get() + 1);
        Reader {
            db: state.0.pop(),
            of: Arc::clone(self),
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        HELD.set(HELD.get() - 1);
        let usable = |db: &Connection| db.is_autocommit() && !std::thread::panicking();
        let db = self.db.take().filter(usable);
        let Ok(mut state) = self.of.state.lock() else {
            return;
        };
        state.1 -= 1;
        if state.0.len() + state.1 < READERS {
            state.0.extend(db);
        }
        drop(state);
        self.of.back.notify_one();
    }
}

#[derive(Clone)]
pub struct StorePool {
    pub(super) path: PathBuf,
    pub(super) writer: super::writer::Handle,
    pub(super) retry_source: Option<(String, std::sync::Arc<dyn super::RetryEvidenceSource>)>,
    readers: Arc<Readers>,
    pub(super) purge_lock: std::sync::Arc<std::sync::Mutex<()>>,
    accounts: std::sync::Arc<std::sync::OnceLock<Accounts>>,
    /// Serializes mirror writes, and holds the last event each Bot's mirror includes.
    pub(super) mirror:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<sei_types::id::AgentId, i64>>>,
}

/// The accounts for models, as they are configured.
#[derive(Clone, Default)]
pub(super) struct Accounts {
    pub lanes: std::sync::Arc<[sei_types::store::Lane]>,
    /// How many percent of a login's allowance are left for whoever is there.
    pub keeps: Option<u8>,
}

#[cfg(unix)]
fn others_get_at(_: &Path, home: &fs::Metadata) -> Result<bool> {
    Ok(std::os::unix::fs::PermissionsExt::mode(&home.permissions()) & 0o077 != 0)
}

#[cfg(windows)]
fn others_get_at(home: &Path, _: &fs::Metadata) -> Result<bool> {
    Ok(!sei_os::fs::is_private(home)?)
}

/// Nobody else on this machine may look into a Space.
fn check_directory(home: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(home)?;
    if meta.is_dir() {
        // First, because permissions cannot be set on a Windows drive.
        migrate::local(home)?;
    }
    let wrong = if !meta.is_dir() {
        "expected a directory"
    } else if others_get_at(home, &meta)? {
        if cfg!(windows) {
            "others on this computer get at the space directory; name one that is not there yet"
        } else {
            "set the space directory permissions to 0700"
        }
    } else {
        return Ok(());
    };
    Err(StoreError::UnsupportedDirectory(wrong.into()))
}

impl StorePool {
    /// Say once which credentials for models there are, and how many percent of a login's allowance
    /// nothing uses that starts by itself.
    pub fn set_accounts(&self, lanes: Vec<sei_types::store::Lane>, keeps: Option<u8>) {
        let _ = self.accounts.set(Accounts {
            lanes: lanes.into(),
            keeps,
        });
    }

    pub(super) fn accounts_set(&self) -> Accounts {
        self.accounts.get().cloned().unwrap_or_default()
    }

    pub fn open(home: &Path) -> Result<Self> {
        Self::open_with_limits(home, migrate::RESERVE, std::time::Duration::from_secs(60))
    }

    /// Set the available-space reserve and maximum duration of an active write.
    pub fn open_with_limits(
        home: &Path,
        reserve_bytes: u64,
        write_timeout: std::time::Duration,
    ) -> Result<Self> {
        sei_os::fs::home(home)?;
        check_directory(home)?;
        let owner = private_file(&home.join("sei.lock"))?;
        owner.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => StoreError::WriterActive,
            std::fs::TryLockError::Error(e) => StoreError::Io(e),
        })?;
        migrate::probe(home).map_err(|e| StoreError::UnsupportedDirectory(e.to_string()))?;
        let path = sei_os::fs::full(home)?.join("sei.db");
        let writer = migrate::open(&path, reserve_bytes)?;
        let writer = super::writer::Writer::start(
            writer,
            owner,
            std::sync::Arc::new(super::maintenance::Maintenance::new(
                path.clone(),
                reserve_bytes,
            )),
            write_timeout,
        )?;
        let pool = Self {
            path,
            writer: writer.into(),
            readers: Default::default(),
            retry_source: None,
            purge_lock: Default::default(),
            accounts: Default::default(),
            mirror: Default::default(),
        };
        // Apply durable purge records before any recovery path can read or deliver history.
        super::purge::recover(&pool)?;
        super::transfer::recover(&pool)?;
        pool.drop_unnamed_archive()?;
        // A copy shows its queue and its turns as they were.
        if !pool.frozen()? {
            super::repos::agent::recover_deliveries(&pool)?;
            super::dispatch::pause_unconfirmed(&pool)?;
        }
        // It may hold text that was purged since, so it goes as soon as nobody needs it.
        migrate::drop_copies(&pool.path)?;
        Ok(pool)
    }

    /// The same store for one request of a device, which must hold `permission` on `target`, and
    /// what it takes to have something run there if the request `runs` any. That is checked again
    /// by every read and inside every write made with it.
    pub fn acting(
        &self,
        device: sei_types::id::DeviceId,
        permission: sei_types::schema::Permission,
        target: sei_types::schema::GrantTarget,
        runs: bool,
    ) -> Self {
        let mut pool = self.clone();
        pool.writer.acting = Some(super::authorization::Acting {
            device,
            permission,
            target,
            runs,
        });
        pool
    }

    /// Whether this program can serve the Space at `home`. Reads only, also while it is served.
    pub fn inspect(home: &Path) -> Result<()> {
        match sei_os::fs::full(home) {
            Ok(real) => {
                check_directory(home)?;
                migrate::inspect(&real.join("sei.db")).map(drop)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// The format of the Space's database, whoever can serve it, and whether it was written down which
    /// program may. `None` without a database.
    pub fn chosen(home: &Path) -> Result<Option<(i64, bool)>> {
        migrate::chosen(&home.join("sei.db"))
    }

    /// Whether a version that knows databases up to `database`, and events up to `events`, understands
    /// all that is stored. Nothing else has the Space open.
    pub fn fits(home: &Path, database: i64, events: u32) -> Result<bool> {
        migrate::fits(&home.join("sei.db"), database, events)
    }

    /// Remove the copies that an upgrade made and did not remove itself. The database has to be readable:
    /// else one of them could be all that is left.
    pub fn drop_copies(home: &Path) -> Result<()> {
        let path = home.join("sei.db");
        if migrate::chosen(&path)?.is_none() {
            return Err(migrate::only_a_copy(&path));
        }
        migrate::drop_copies(&path)
    }

    /// From now on this Space is opened only by the program that was written down.
    pub fn program_chosen(&self) -> Result<()> {
        self.writer
            .transaction(None, |tx: &rusqlite::Transaction<'_>| {
                let sql = "UPDATE space_state SET program_chosen=1 WHERE program_chosen=0";
                tx.execute(sql, [])?;
                Ok(())
            })
    }

    /// What else somebody has to know about, until this is said anew.
    pub fn set_notices(&self, notices: Vec<super::Problem>) {
        *self.writer.maintenance.notices.lock().unwrap() = notices;
    }

    /// The abilities towards the outside that this version was withdrawn for. What has begun goes on.
    pub fn set_barred(&self, abilities: Vec<String>) -> Result<()> {
        self.writer
            .transaction(None, move |tx: &rusqlite::Transaction<'_>| {
                tx.execute("DELETE FROM barred", [])?;
                for ability in &abilities {
                    tx.execute("INSERT OR IGNORE INTO barred(ability) VALUES(?)", [ability])?;
                }
                Ok(())
            })
    }

    /// Numbers about the Space at `home`, and why this program cannot serve it, if it cannot.
    /// Reads only, also while it is served.
    pub fn census(home: &Path) -> Result<(super::Census, Option<super::StoreError>)> {
        super::census::take(home)
    }

    /// Whether it can also be upgraded to this version, tried on a copy inside `scratch`.
    pub fn rehearse_upgrade(home: &Path, scratch: &Path) -> Result<()> {
        migrate::rehearse(&sei_os::fs::full(home)?.join("sei.db"), scratch)
    }

    /// All that `f` reads is of one moment, whatever is written meanwhile.
    pub(super) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.read_in_own_transaction(|db| f(&*db.unchecked_transaction()?))
    }

    /// Like `read`, for one that begins its own transaction.
    pub(super) fn read_in_own_transaction<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.writer.health.check()?;
        let mut reader = self.readers.lend();
        if reader.db.is_none() {
            let db = migrate::read_only(&self.path)?;
            migrate::configure(&db, false)?;
            reader.db = Some(db);
        }
        let db = reader.db.as_ref().expect("it was just opened");
        let _active = self.writer.maintenance.reading();
        let allowed = (self.writer.acting).map_or(Ok(()), |acting| acting.check(db));
        let result = allowed.and_then(|()| f(db));
        self.writer.health.check()?;
        result
    }

    /// Atomically let an independent task tree work towards a goal, as a person does it.
    pub fn attach_task_tree(
        &self,
        root: sei_types::id::WorkItemId,
        goal: sei_types::id::WorkItemId,
    ) -> Result<()> {
        let (root, goal) = (root.to_string(), goal.to_string());
        self.writer
            .transaction(None, move |tx| super::graph::link(tx, &root, &goal))
    }

    /// Report a stream's schema fence. Writers repeat this check inside their transaction.
    pub fn require_writable_stream(&self, agent: sei_types::id::AgentId) -> Result<()> {
        self.read(|db| super::upcast::require_writable(db, agent))
    }

    /// Read from the selected agent's visible branch. Preserve a newer envelope without interpreting it.
    pub fn read_event(
        &self,
        agent: sei_types::id::AgentId,
        id: sei_types::id::EventId,
    ) -> Result<Option<sei_types::schema::ReadEvent>> {
        super::cold::read(self, agent, super::cold::Selection::Event(id), |tx, _| {
            let mut query = tx.prepare_cached(
                "SELECT e.* FROM agent_events e JOIN agents a ON a.id=e.agent_id
                WHERE a.id=? AND a.deleted_at IS NULL AND e.id=?",
            )?;
            let mut rows = query.query((agent.to_string(), id.to_string()))?;
            rows.next()?.map(super::upcast::decode).transpose()
        })
    }

    /// Which version of history readers see: it changes when a restored backup starts a new
    /// generation and with every purge. Text read under one version may be gone in the next.
    pub fn history_version(&self) -> Result<String> {
        self.read(|db| {
            db.query_row(
                "SELECT (SELECT space_generation FROM space_state WHERE singleton=1) || '.' ||
                 (SELECT count(*) FROM rpc_idempotency_receipts WHERE kind='purge_outbox'
                  AND caller_key LIKE 'purge/%' AND response_json IS NOT NULL)",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
    }

    /// Whether what `agent` was shown under this history version is all still there.
    pub fn still_shown(&self, agent: sei_types::id::AgentId, version: &str) -> Result<bool> {
        let now = self.history_version()?;
        let parts = |text: &str| {
            let (generation, purges) = text.split_once('.')?;
            Some((generation.to_owned(), purges.parse::<u64>().ok()?))
        };
        let (Some((then, seen)), Some((generation, _))) = (parts(version), parts(&now)) else {
            return Ok(version == now);
        };
        if version == now || then != generation {
            return Ok(version == now);
        }
        let since = self.read(|db| super::purge::applied_since(db, seen))?;
        Ok(since
            .iter()
            .all(|(_, scope)| !scope.readers().contains(&agent)))
    }

    pub fn wal_status(&self) -> Result<super::WalStatus> {
        self.writer.maintenance.status()
    }

    pub fn set_floor(&self, bytes: u64) {
        let floor = &self.writer.maintenance.floor;
        floor.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the disk is so full that what agents run has to stand still.
    pub fn short_of_space(&self, was: bool) -> Result<Option<u64>> {
        self.writer.maintenance.short(was)
    }

    /// What is wrong with the storage, also when the database itself says nothing any more.
    pub fn problems(&self) -> Vec<super::Problem> {
        let health = &self.writer.health;
        if health.check().is_err() {
            let text = "Sei does not know whether its last write was kept, or that write never ends. \
                 It stores nothing more, so that nothing gets lost unseen. Look after the disk, then \
                 restart Sei: `sei daemon stop`. What was stored is still there.";
            return vec![super::Problem::new("stopped", text.into())];
        }
        let mut problems = self.writer.maintenance.problems();
        if let Some(took) = health.slow() {
            let took = took.as_secs();
            problems.push(super::Problem::new("slow", format!(
                "Storing something took {took} seconds lately, and everything waits for that. The \
                 disk may be overloaded or failing."
            )));
        }
        problems
    }

    /// Run a passive checkpoint without disturbing existing readers.
    pub fn checkpoint(&self) -> Result<super::WalStatus> {
        self.writer.health.check()?;
        self.writer.maintenance.checkpoint()?;
        self.wal_status()
    }

    /// Publish a consistent snapshot without replacing any existing backup. It says of itself that
    /// it is a copy: put in the place of the database, it can be read, but nothing in it goes on.
    pub fn backup(&self, target: &Path) -> Result<()> {
        self.backup_until(
            target,
            std::time::Instant::now() + std::time::Duration::from_secs(300),
            || false,
        )
    }

    pub fn backup_until(
        &self,
        target: &Path,
        deadline: std::time::Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<()> {
        let dir = target
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let copy = self.snapshot(dir, deadline, cancel)?;
        copy.persist_noclobber(target).map_err(|e| e.error)?;
        Ok(())
    }

    pub(super) fn snapshot(
        &self,
        dir: &Path,
        deadline: std::time::Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<tempfile::NamedTempFile> {
        let check = || {
            self.writer.health.check()?;
            if cancel() || std::time::Instant::now() >= deadline {
                Err(StoreError::BackupCancelled)
            } else {
                Ok(())
            }
        };
        check()?;
        let tmp = temporary(dir)?;
        self.read_in_own_transaction(|src| {
            copy(src, tmp.path(), || {
                check()?;
                self.writer.maintenance.check_space()
            })
        })?;
        let made = Connection::open(tmp.path())?;
        super::transfer::set_frozen(&made, true)?;
        // Which program it had is written down beside the original only.
        made.execute("UPDATE space_state SET program_chosen=0", [])?;
        drop(made);
        tmp.as_file().sync_all()?;
        check()?;
        Ok(tmp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_types::{error::ErrorCode, schema::ReadEvent};

    #[test]
    fn newer_record_fences_only_its_visible_stream() {
        let dir = tempfile::tempdir().unwrap();
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        let one: sei_types::id::AgentId = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        let two = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAW".parse().unwrap();
        let id: sei_types::id::EventId = "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        pool.writer.transaction(None,move|tx|{
            tx.execute_batch(include_str!("../../tests/fixtures/session_history.sql"))?;
            tx.execute("INSERT INTO timeline_events(id,agent_id,schema_version,segment_id,stream_seq,batch_end_stream_seq,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
                VALUES(?,?,999,1,4,4,'cli','owner','system','future.kind','{\"future\":[1,2]}','digest','now')",(id.to_string(),one.to_string()))?;
            Ok(())
        }).unwrap();
        let Some(ReadEvent::Newer(fields)) = pool.read_event(one, id).unwrap() else {
            panic!("expected raw future event")
        };
        assert_eq!(fields["payload_json"], serde_json::json!({"future":[1,2]}));
        assert!(pool.read_event(two, id).unwrap().is_none());
        assert_eq!(
            pool.require_writable_stream(one).unwrap_err().code(),
            ErrorCode::SchemaReadOnly
        );
        pool.require_writable_stream(two).unwrap();
        let touch = |agent| {
            pool.writer.transaction(Some(agent), move |tx| {
                tx.execute(
                    "UPDATE agents SET title='changed' WHERE id=?",
                    [agent.to_string()],
                )?;
                Ok(())
            })
        };
        assert_eq!(touch(one).unwrap_err().code(), ErrorCode::SchemaReadOnly);
        touch(two).unwrap();
        pool.read(|db| {
            assert_eq!(
                db.query_row(
                    "SELECT title FROM agents WHERE id=?",
                    [one.to_string()],
                    |r| r.get::<_, String>(0)
                )?,
                "a"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn what_is_written_during_a_read_is_not_seen_by_it() {
        let dir = tempfile::tempdir().unwrap();
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        let write = |sql: &'static str| {
            (pool.writer).transaction(None, move |tx| Ok(tx.execute_batch(sql)?))
        };
        write("CREATE TABLE noted(n)").unwrap();
        let count = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT count(*) FROM noted", [], |r| r.get(0))?)
        };
        let seen = pool.read(|db| {
            let before = count(db)?;
            write("INSERT INTO noted VALUES(1)")?;
            Ok((before, count(db)?))
        });
        assert_eq!(seen.unwrap(), (0, 0));
        assert_eq!(pool.read(count).unwrap(), 1);
    }

    #[test]
    fn every_commit_is_flushed_before_ack() {
        let dir = tempfile::tempdir().unwrap();
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        // Read the settings on the sole writer connection that issues every receipt.
        let (sync, checkpoint, full) = pool
            .writer
            .transaction(None, |tx| {
                let get = |pragma: &str| {
                    tx.query_row(&format!("PRAGMA {pragma}"), [], |r| r.get::<_, i64>(0))
                };
                Ok((
                    get("synchronous")?,
                    get("checkpoint_fullfsync")?,
                    get("fullfsync")?,
                ))
            })
            .unwrap();
        assert_eq!(
            (sync, checkpoint),
            (2, 1),
            "synchronous=FULL and checkpoint_fullfsync=ON"
        );
        if cfg!(target_os = "macos") {
            assert_eq!(full, 1, "macOS needs fullfsync for ordinary commits");
        }
    }

    #[test]
    fn many_reads_share_a_few_connections_and_one_inside_another_never_waits_for_itself() {
        let dir = tempfile::tempdir().unwrap();
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        let one = |db: &Connection| Ok(db.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?);
        let started = std::time::Instant::now();
        std::thread::scope(|all| {
            for _ in 0..4 * READERS {
                all.spawn(|| {
                    let both = pool.read(|db| {
                        std::thread::sleep(Duration::from_millis(10));
                        Ok(one(db)? + pool.read(one)?)
                    });
                    assert_eq!(both.unwrap(), 2);
                });
            }
        });
        assert!(started.elapsed() < PATIENCE);
        let state = pool.readers.state.lock().unwrap();
        assert!((1..=READERS).contains(&state.0.len()) && state.1 == 0);
    }
}
