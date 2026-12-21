use super::{Result, StoreError, migrate};
use rusqlite::Connection;
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

pub(super) fn private_file(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options.open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(StoreError::UnsupportedDirectory(
                "expected a regular file".into(),
            ));
        }
        if meta.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    Ok(options.open(path)?)
}

#[derive(Clone)]
pub struct StorePool {
    pub(super) path: PathBuf,
    pub(super) writer: std::sync::Arc<super::writer::Writer>,
    pub(super) retry_source: Option<(String, std::sync::Arc<dyn super::RetryEvidenceSource>)>,
    readers: std::sync::Arc<std::sync::Mutex<Vec<Connection>>>,
}

impl StorePool {
    pub fn open(home: &Path) -> Result<Self> {
        Self::open_with_limits(home, 128 * 1024 * 1024, std::time::Duration::from_secs(60))
    }

    /// Set the available-space reserve and maximum duration of an active write.
    pub fn open_with_limits(
        home: &Path,
        reserve_bytes: u64,
        write_timeout: std::time::Duration,
    ) -> Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(home)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::symlink_metadata(home)?;
            if !meta.is_dir() {
                return Err(StoreError::UnsupportedDirectory(
                    "expected a directory".into(),
                ));
            }
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(StoreError::UnsupportedDirectory(
                    "set the space directory permissions to 0700".into(),
                ));
            }
        }
        let owner = private_file(&home.join("sei.lock"))?;
        owner.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => StoreError::WriterActive,
            std::fs::TryLockError::Error(e) => StoreError::Io(e),
        })?;
        migrate::probe(home).map_err(|e| StoreError::UnsupportedDirectory(e.to_string()))?;
        let path = home.canonicalize()?.join("sei.db");
        let writer = migrate::open(&path)?;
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
        };
        super::repos::agent::recover_deliveries(&pool)?;
        super::dispatch::pause_unconfirmed(&pool)?;
        Ok(pool)
    }

    pub(super) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.writer.health.check()?;
        let cached = self.readers.lock().unwrap().pop();
        let reader = match cached {
            Some(db) => db,
            None => {
                let db = migrate::read_only(&self.path)?;
                migrate::configure(&db, false)?;
                db
            }
        };
        let _active = self.writer.maintenance.reading();
        let result = f(&reader);
        self.writer.health.check()?;
        if reader.is_autocommit() {
            let mut cache = self.readers.lock().unwrap();
            if cache.len() < 4 {
                cache.push(reader);
            }
        }
        result
    }

    /// Atomically attach an independent task tree to a goal, preserving its ordinary parent edges.
    pub fn attach_task_tree(
        &self,
        root: sei_types::id::WorkItemId,
        goal: sei_types::id::WorkItemId,
    ) -> Result<()> {
        let root = root.to_string();
        let goal = goal.to_string();
        self.writer.transaction(None, move |tx| {
            let mut query=tx.prepare("WITH RECURSIVE tree(id,parent_id) AS (
                SELECT id,parent_id FROM work_items WHERE id=? AND kind='task' AND parent_id IS NULL AND goal_id IS NULL
                UNION ALL SELECT w.id,w.parent_id FROM work_items w JOIN tree t ON w.parent_id=t.id)
                SELECT id,parent_id FROM tree")?;
            let edges=query.query_map([root], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            drop(query);
            if edges.is_empty() {return Err(StoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows));}
            for (id,parent) in &edges {
                if parent.is_some() {tx.execute("UPDATE work_items SET parent_id=NULL WHERE id=?",[id])?;}
            }
            for (id,_) in &edges {tx.execute("UPDATE work_items SET goal_id=? WHERE id=?", [&goal,id])?;}
            for (id,parent) in edges {
                if let Some(parent)=parent {tx.execute("UPDATE work_items SET parent_id=? WHERE id=?",[parent,id])?;}
            }
            Ok(())
        })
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
        self.read(|db| {
            let tx = db.unchecked_transaction()?;
            let mut query =
                tx.prepare_cached("SELECT * FROM agent_events WHERE agent_id=? AND id=?")?;
            let mut rows = query.query((agent.to_string(), id.to_string()))?;
            if let Some(row) = rows.next()? {
                let purged = tx.prepare_cached(
                    "SELECT 1 FROM session_seals WHERE segment_id=? AND ? BETWEEN first_seq AND last_seq
                     AND purged_at IS NOT NULL LIMIT 1",
                )?.exists((row.get::<_, i64>("segment_id")?, row.get::<_, i64>("seq")?))?;
                if purged {
                    return Err(StoreError::Forbidden);
                }
                return Ok(Some(super::upcast::decode(row)?));
            }
            super::segment::require_hot_history(&tx, agent)?;
            Ok(None)
        })
    }

    pub fn wal_status(&self) -> Result<super::WalStatus> {
        self.writer.maintenance.status()
    }

    /// Run a passive checkpoint without disturbing existing readers.
    pub fn checkpoint(&self) -> Result<super::WalStatus> {
        self.writer.health.check()?;
        self.writer.maintenance.checkpoint()?;
        self.wal_status()
    }

    /// Publish a consistent snapshot without replacing any existing backup.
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
        let check = || {
            self.writer.health.check()?;
            if cancel() || std::time::Instant::now() >= deadline {
                Err(StoreError::BackupCancelled)
            } else {
                Ok(())
            }
        };
        check()?;
        let dir = target
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let tmp = tempfile::NamedTempFile::new_in(dir)?;
        self.read(|src| {
            let mut dst = Connection::open(tmp.path())?;
            let snapshot = src.unchecked_transaction()?;
            let backup = rusqlite::backup::Backup::new(&snapshot, &mut dst)?;
            loop {
                use rusqlite::backup::StepResult;
                check()?;
                self.writer.maintenance.check_space()?;
                match backup.step(64)? {
                    StepResult::Done => break,
                    StepResult::More => {}
                    _ => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
            drop(backup);
            snapshot.commit()?;
            dst.execute_batch("PRAGMA journal_mode=DELETE")?;
            drop(dst);
            Ok(())
        })?;
        tmp.as_file().sync_all()?;
        check()?;
        tmp.persist_noclobber(target).map_err(|e| e.error)?;
        Ok(())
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
}
