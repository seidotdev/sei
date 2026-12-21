use super::{Result, StoreError};
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::Path};

pub(super) const INITIAL: &str = include_str!("../../migrations/0001_initial.sql");
const APPLICATION: i64 = 0x53454931;

pub(super) fn read_only(path: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}

pub(super) fn configure(db: &Connection, writable: bool) -> Result<()> {
    db.execute_batch(
        "PRAGMA synchronous=FULL; PRAGMA checkpoint_fullfsync=ON;
        PRAGMA foreign_keys=ON; PRAGMA recursive_triggers=ON; PRAGMA busy_timeout=5000;",
    )?;
    #[cfg(target_os = "macos")]
    db.execute_batch("PRAGMA fullfsync=ON;")?;
    if writable {
        db.execute_batch("PRAGMA secure_delete=ON; PRAGMA journal_size_limit=134217728; PRAGMA wal_autocheckpoint=0;")?;
        if db.query_row("PRAGMA secure_delete", [], |r| r.get::<_, i64>(0))? != 1 {
            return Err(StoreError::UnsupportedDirectory(
                "secure deletion unavailable".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn wal(db: &Connection) -> Result<()> {
    let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    if mode != "wal" {
        return Err(StoreError::UnsupportedDirectory(format!(
            "SQLite selected {mode}"
        )));
    }
    Ok(())
}

/// Exercise the SQLite VFS on a disposable database before opening the user's file.
pub(super) fn probe(home: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use nix::sys::statfs;
        let mount = statfs::statfs(home).map_err(std::io::Error::from)?;
        #[cfg(target_os = "macos")]
        let remote = !mount.flags().contains(nix::mount::MntFlags::MNT_LOCAL);
        #[cfg(target_os = "linux")]
        let remote = matches!(
            mount.filesystem_type(),
            statfs::NFS_SUPER_MAGIC | statfs::CODA_SUPER_MAGIC | statfs::NCP_SUPER_MAGIC
        ) || matches!(
            mount.filesystem_type().0 as u32,
            0xff534d42 | 0xfe534d42 | 0x517b | 0x01021997
        );
        if remote {
            return Err(StoreError::UnsupportedDirectory(
                "network filesystem".into(),
            ));
        }
    }
    let probe = tempfile::tempdir_in(home)?;
    let path = probe.path().join("probe.db");
    let writer = Connection::open(&path)?;
    wal(&writer)?;
    writer.execute_batch("CREATE TABLE probe(n); BEGIN IMMEDIATE; INSERT INTO probe VALUES(1);")?;
    let peer = Connection::open(&path)?;
    peer.busy_timeout(std::time::Duration::ZERO)?;
    match peer.execute_batch("BEGIN IMMEDIATE") {
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {}
        _ => {
            return Err(StoreError::UnsupportedDirectory(
                "write lock not exclusive".into(),
            ));
        }
    }
    let count = || peer.query_row("SELECT count(*) FROM probe", [], |r| r.get::<_, i64>(0));
    peer.execute_batch("BEGIN")?;
    if count()? != 0 {
        return Err(StoreError::UnsupportedDirectory("uncommitted read".into()));
    }
    writer.execute_batch("COMMIT")?;
    if count()? != 0 {
        return Err(StoreError::UnsupportedDirectory(
            "read snapshot changed".into(),
        ));
    }
    peer.execute_batch("COMMIT")?;
    if count()? != 1 {
        return Err(StoreError::UnsupportedDirectory(
            "commit invisible to peer".into(),
        ));
    }
    Ok(())
}

pub(super) fn open(path: &Path) -> Result<Connection> {
    let empty = match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m.len() == 0,
        Ok(_) => return Err(StoreError::ForeignDatabase),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            super::pool::private_file(path)?;
            true
        }
        Err(e) => return Err(e.into()),
    };
    check_sidecars(path)?;
    let reader = read_only(path)?;
    let id: i64 = reader.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = reader.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if id != APPLICATION && !(empty && id == 0 && version == 0) {
        return Err(StoreError::ForeignDatabase);
    }
    if version > 1 {
        return Err(StoreError::NewerSchema);
    }
    if version < 0 {
        return Err(StoreError::ForeignDatabase);
    }
    drop(reader);
    super::pool::private_file(path)?;
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if version == 0 {
        db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; PRAGMA application_id=0x53454931;")?;
    }
    wal(&db)?;
    configure(&db, true)?;
    if version == 0 {
        let tx = db.transaction()?;
        tx.execute_batch(INITIAL)?;
        tx.pragma_update(None, "user_version", 1)?;
        tx.commit()?;
        db.execute_batch("PRAGMA optimize=0x10002")?;
    }
    check_sidecars(path)?;
    Ok(db)
}

fn check_sidecars(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    for ext in ["db-wal", "db-shm"] {
        use std::os::unix::fs::PermissionsExt;
        match fs::symlink_metadata(_path.with_extension(ext)) {
            Ok(m) if m.is_file() && m.permissions().mode() & 0o777 == 0o600 => {}
            Ok(_) => {
                return Err(StoreError::UnsupportedDirectory(
                    "database sidecars must be regular 0600 files".into(),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
