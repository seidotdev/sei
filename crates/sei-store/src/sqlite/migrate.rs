use super::{Result, StoreError};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) const INITIAL: &str = include_str!("../../migrations/0001_initial.sql");
const APPLICATION: i64 = 0x53454931;
/// Of the format that this version of Sei writes.
pub const DATABASE_VERSION: i64 = 2 + LATER.len() as i64;
/// Free space that a write leaves alone.
pub(super) const RESERVE: u64 = 128 * 1024 * 1024;
const BATCH_PROOF: &str = include_str!("../../migrations/0001_upgrade_batch_proof.sql");
const RUN_ENGINE: &str = include_str!("../../migrations/0002_run_engine.sql");

fn legacy_needs_batch_proof(db: &Connection, version: i64) -> Result<bool> {
    let found = layout(db)?;
    match found.as_str() {
        "6136a6c31c97a6389f9c5988d36a57a1df83f64d326d303d44a3281bd6c2ad28" if version == 1 => {
            Ok(true)
        }
        // Interim installations either created the proof inline or added it with ALTER TABLE.
        "f81597cdabcf7b1729b16b0fd00696749b95c0483c5d11813779029c35df6083"
        | "3365ad21218e6988a1e10247e8a8c47ac1c72d73d36ce76dcb4e89e2370d530a"
            if version == 1 || version == 2 =>
        {
            Ok(false)
        }
        "7c75acca6f465a0707cff431f9a84680a9e0629dd75c8b320a7e8ccae603c6ad"
        | "ee770836d6b7a227c9f8a1c52f1a26b708006dcef22db440d94a230b89bc4cc9"
            if version == 3 =>
        {
            Ok(false)
        }
        "77c4b168bebc8859b888acfefff4644627f991509661001b4a0be71419c9b860"
        | "1c9b92878c54a29a2e1554337e98ca5dc231091a983efeff2cede12faab0e25b"
            if version == 4 =>
        {
            Ok(false)
        }
        "f6156f3fb3d932cb2b4b5071c386859b73239e2e6c9f7a81c985fcafee4e6780"
        | "da88c1c1d6841b84f3c1b31916fa0a85f6d5d8120f84a229b4c79b147fba51e4"
            if version == 5 =>
        {
            Ok(false)
        }
        // A later one is what its steps make of either beginning.
        _ if version > 5 => {
            let first: String = (INITIAL.split_inclusive('\n'))
                .filter(|line| !line.contains("batch_request_sha256"))
                .collect();
            for beginning in [INITIAL.to_owned(), first + BATCH_PROOF] {
                let made = Connection::open_in_memory()?;
                made.execute_batch(&beginning)?;
                for step in &LATER[..steps(version)] {
                    made.execute_batch(step)?;
                }
                if layout(&made)? == found {
                    return Ok(false);
                }
            }
            Err(StoreError::ForeignDatabase)
        }
        _ => Err(StoreError::ForeignDatabase),
    }
}

/// A digest of the persisted DDL only. Statistics, root page numbers and user data can change.
fn layout(db: &Connection) -> Result<String> {
    let mut objects = db.prepare(
        "SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name",
    )?;
    let mut hash = Sha256::new();
    for sql in objects.query_map([], |row| row.get::<_, String>(0))? {
        hash.update(sql?.as_bytes());
        hash.update([0]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(super) fn read_only(path: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}

pub(super) fn configure(db: &Connection, writable: bool) -> Result<()> {
    super::dispatch::register_confirmation_check(db)?;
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
const REMOTE: &str = "network filesystem";

/// Why no database can be kept on this kind of filesystem. Windows does not see the locks that
/// Linux takes on its drives, so a second writer would not be kept out.
#[cfg(target_os = "linux")]
fn unfit(kind: u32, kernel: &str) -> Option<&'static str> {
    let wsl = kernel.to_ascii_lowercase().contains("microsoft");
    match kind {
        // All of WSL 1, which also keeps no process apart.
        0x5346_4846 => Some("Sei needs WSL 2, and this is WSL 1"),
        // 9P, and virtiofs where that is switched on.
        0x0102_1997 | 0x6573_5546 if wsl => {
            Some("this is a Windows drive; use a folder of Linux, such as ~/.sei")
        }
        // NFS, Coda, NCP, CIFS, SMB 2, SMB, 9P.
        0x6969 | 0x7375_7245 | 0x564c | 0xff53_4d42 | 0xfe53_4d42 | 0x517b | 0x0102_1997 => {
            Some(REMOTE)
        }
        _ => None,
    }
}

/// Refuse a filesystem that no database can be kept on.
pub(super) fn local(home: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use nix::sys::statfs;
        let mount = statfs::statfs(home).map_err(std::io::Error::from)?;
        #[cfg(target_os = "macos")]
        let unfit = (!mount.flags().contains(nix::mount::MntFlags::MNT_LOCAL)).then_some(REMOTE);
        #[cfg(target_os = "linux")]
        let unfit = unfit(
            mount.filesystem_type().0 as u32,
            &std::fs::read_to_string("/proc/sys/kernel/osrelease")?,
        );
        if let Some(why) = unfit {
            return Err(StoreError::UnsupportedDirectory(why.into()));
        }
    }
    Ok(())
}

/// Exercise the SQLite VFS on a disposable database before opening the user's file.
pub(super) fn probe(home: &Path) -> Result<()> {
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

/// The version of the database at `path`, or 0 without one. Fails if this program cannot serve
/// it, and never writes.
pub(super) fn inspect(path: &Path) -> Result<i64> {
    let empty = match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m.len() == 0,
        Ok(_) => return Err(StoreError::ForeignDatabase),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    check_sidecars(path)?;
    let reader = read_only(path)?;
    let id: i64 = reader.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = reader.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if id != APPLICATION && !(empty && id == 0 && version == 0) {
        return Err(StoreError::ForeignDatabase);
    }
    if version > DATABASE_VERSION {
        return Err(StoreError::NewerSchema);
    }
    if version < 0 {
        return Err(StoreError::ForeignDatabase);
    }
    if (1..DATABASE_VERSION).contains(&version) {
        legacy_needs_batch_proof(&reader, version)?;
    }
    // A restoring Space must remain isolated before migrations and dispatch recovery.
    if version > 0
        && reader
            .prepare("SELECT 1 FROM space_state WHERE singleton=1 AND transfer_state='recovering'")?
            .exists([])?
    {
        return Err(StoreError::Reconcile);
    }
    Ok(version)
}

/// Run the upgrade on a copy inside `scratch`, so that one that cannot work is found out while
/// the database is still in use.
pub(super) fn rehearse(path: &Path, scratch: &Path) -> Result<()> {
    let version = inspect(path)?;
    if version == 0 || version == DATABASE_VERSION {
        return Ok(());
    }
    let copy = tempfile::NamedTempFile::new_in(scratch)?;
    let space = super::maintenance::Maintenance::new(path.to_owned(), RESERVE);
    super::pool::copy(&read_only(path)?, copy.path(), || space.check_space())?;
    let mut db = Connection::open(copy.path())?;
    configure(&db, true)?;
    install_schema(&mut db, version)
}

/// The database as it was before an upgrade. It stays until the upgraded one has opened.
pub(super) fn kept_copy(path: &Path) -> PathBuf {
    path.with_extension("db.before-upgrade")
}

pub(super) fn open(path: &Path, reserve: u64) -> Result<Connection> {
    let version = inspect(path)?;
    super::pool::private_file(path)?;
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if version == 0 {
        db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; PRAGMA application_id=0x53454931;")?;
    }
    wal(&db)?;
    configure(&db, true)?;
    if version < DATABASE_VERSION {
        if version > 0 {
            let space = super::maintenance::Maintenance::new(path.to_owned(), reserve);
            let new = path.with_extension("db.before-upgrade.new");
            let file = super::pool::private_file(&new)?;
            file.set_len(0)?;
            super::pool::copy(&db, &new, || space.check_space())?;
            file.sync_all()?;
            // An older copy gives way only to a complete one.
            fs::rename(new, kept_copy(path))?;
        }
        install_schema(&mut db, version)?;
        if version == 0 {
            db.execute_batch("PRAGMA optimize=0x10002")?;
        }
    }
    check_sidecars(path)?;
    Ok(db)
}

/// Each leads from one version to the next. One that was published is never changed.
const LATER: [&str; 33] = [
    RUN_ENGINE,
    include_str!("../../migrations/0003_session_seals.sql"),
    include_str!("../../migrations/0004_governance_ledgers.sql"),
    include_str!("../../migrations/0005_queue_origin.sql"),
    include_str!("../../migrations/0006_usage_details.sql"),
    include_str!("../../migrations/0007_fork_reset.sql"),
    include_str!("../../migrations/0008_goal_limits.sql"),
    include_str!("../../migrations/0009_duties.sql"),
    include_str!("../../migrations/0010_purge_grants.sql"),
    include_str!("../../migrations/0011_budgets.sql"),
    include_str!("../../migrations/0012_bots.sql"),
    include_str!("../../migrations/0013_cards.sql"),
    include_str!("../../migrations/0014_takeover.sql"),
    include_str!("../../migrations/0015_observed.sql"),
    include_str!("../../migrations/0016_attention.sql"),
    include_str!("../../migrations/0017_workers.sql"),
    include_str!("../../migrations/0018_memory.sql"),
    include_str!("../../migrations/0019_trace.sql"),
    include_str!("../../migrations/0020_plugins.sql"),
    include_str!("../../migrations/0021_plugin_hooks.sql"),
    include_str!("../../migrations/0022_harness_checks.sql"),
    include_str!("../../migrations/0023_plugin_requests.sql"),
    include_str!("../../migrations/0024_plugin_versions.sql"),
    include_str!("../../migrations/0025_plugin_notes.sql"),
    include_str!("../../migrations/0026_plugin_panels.sql"),
    include_str!("../../migrations/0027_attachments_accounts.sql"),
    include_str!("../../migrations/0028_device_rights.sql"),
    include_str!("../../migrations/0029_panels.sql"),
    include_str!("../../migrations/0030_drafts.sql"),
    include_str!("../../migrations/0031_client_calls.sql"),
    include_str!("../../migrations/0032_push.sql"),
    include_str!("../../migrations/0033_plugin_retries.sql"),
    include_str!("../../migrations/0034_request_devices.sql"),
];

/// How many of [`LATER`] a database of this version has behind it. The first leads to version 3.
fn steps(version: i64) -> usize {
    (version - 2).max(0) as usize
}

fn install_schema(db: &mut Connection, version: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if version == 0 {
        tx.execute_batch(INITIAL)?;
    } else if legacy_needs_batch_proof(&tx, version)? {
        tx.execute_batch(BATCH_PROOF)?;
    }
    for step in &LATER[steps(version)..] {
        tx.execute_batch(step)?;
    }
    if tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(StoreError::ForeignDatabase);
    }
    tx.pragma_update(None, "user_version", DATABASE_VERSION)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn check_sidecars(_path: &Path) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrading_seal_and_governance_layouts_preserves_the_deletion_boundary() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        db.execute_batch(RUN_ENGINE).unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/legacy_append.sql"))
            .unwrap();
        db.pragma_update(None, "user_version", 3).unwrap();
        db.commit_hook(Some(|| true)).unwrap();
        assert!(install_schema(&mut db, 3).is_err());
        db.commit_hook(None::<fn() -> bool>).unwrap();
        assert!(db.prepare("SELECT id FROM effect_receipts").is_err());
        assert!(db.prepare("SELECT seal_id FROM session_seals").is_err());
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
        assert!(db.execute("DELETE FROM timeline_events", []).is_err());

        db.execute_batch(include_str!("../../migrations/0003_session_seals.sql"))
            .unwrap();
        db.pragma_update(None, "user_version", 4).unwrap();
        // A catalog entry already present when the governance migration starts.
        db.execute("INSERT INTO session_seals(seal_id,agent_id,segment_id,first_seq,last_seq,last_stream_seq,
            event_count,step_count,signal_count,blob_key,byte_len,sha256,title,outcome,usage_json,sealed_at)
            SELECT 'sel_fixture',agent_id,segment_id,seq,seq,stream_seq,1,0,0,'fixture',1,content_sha256,'fixture','completed','{}','now'
            FROM timeline_events",[]).unwrap();
        db.commit_hook(Some(|| true)).unwrap();
        assert!(install_schema(&mut db, 4).is_err());
        db.commit_hook(None::<fn() -> bool>).unwrap();
        assert!(db.prepare("SELECT id FROM effect_receipts").is_err());
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            4
        );
        install_schema(&mut db, 4).unwrap();
        assert!(
            db.execute("UPDATE session_seals SET last_seq=2", [])
                .is_err()
        );
        assert!(db.execute("DELETE FROM session_seals", []).is_err());
        db.execute("INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
            SELECT 'evt_outside',segment_id,2,2,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at FROM timeline_events WHERE seq=1",[]).unwrap();
        assert!(
            db.execute("DELETE FROM timeline_events WHERE seq=2", [])
                .is_err()
        );
        // An old catalog entry over a Bot's segment cannot retire permanent history.
        assert!(
            db.execute("DELETE FROM timeline_events WHERE seq=1", [])
                .is_err()
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM timeline_events", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn queued_inputs_from_before_origins_were_kept_belong_to_nobody() {
        let legacy: String = INITIAL
            .split_inclusive('\n')
            .filter(|line| !line.contains("batch_request_sha256"))
            .collect();
        let proof = include_str!("../../migrations/0001_upgrade_batch_proof.sql");
        for initial in [INITIAL.to_owned(), legacy + proof] {
            let mut db = Connection::open_in_memory().unwrap();
            for part in [
                initial.as_str(),
                RUN_ENGINE,
                include_str!("../../migrations/0003_session_seals.sql"),
                include_str!("../../migrations/0004_governance_ledgers.sql"),
                include_str!("../../tests/fixtures/legacy_append.sql"),
            ] {
                db.execute_batch(part).unwrap();
            }
            db.execute(
                "INSERT INTO agent_queue_items(id,agent_id,position,content,created_at,updated_at)
                SELECT 'que_old',id,1,'old','now','now' FROM agents",
                [],
            )
            .unwrap();
            db.execute(
                r#"UPDATE agents SET persona_json='{"specialty":"Old words.","a":1}'"#,
                [],
            )
            .unwrap();
            assert!(!legacy_needs_batch_proof(&db, 5).unwrap());
            install_schema(&mut db, 5).unwrap();
            let kept: (String, i64, i64, String) = db
                .query_row(
                    "SELECT n.text,n.from_version,b.notes_version,b.persona_json FROM bot_notes n JOIN agents b ON b.id=n.bot_id",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(kept, ("Old words.".into(), 1, 1, r#"{"a":1}"#.into()));
            let origin: (Option<String>, Option<u32>) = db
                .query_row(
                    "SELECT origin_device_id,origin_local_uid FROM agent_queue_items",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(origin, (None, None));
        }
    }

    #[test]
    fn grant_upgrade_is_atomic_and_preserves_legacy_policy_bytes() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/legacy_append.sql"))
            .unwrap();
        let legacy = r#"{ "diaryReadGrants": [{"sourceSessionId":"agt_01ARZ3NDEKTSV4RRFFQ69G5FAV","taskId":"wrk_01ARZ3NDEKTSV4RRFFQ69G5FAV"}] }"#;
        db.execute("UPDATE agents SET policy_json=?", [legacy])
            .unwrap();
        db.execute_batch("PRAGMA user_version=2").unwrap();
        db.commit_hook(Some(|| true)).unwrap();
        assert!(install_schema(&mut db, 2).is_err());
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert!(
            db.prepare("SELECT diary_read_grants_json FROM agents")
                .is_err()
        );
        assert!(db.prepare("SELECT * FROM runs").is_err());
        db.commit_hook(None::<fn() -> bool>).unwrap();
        install_schema(&mut db, 2).unwrap();
        let saved: (String,Option<String>,i64) = db.query_row(
            "SELECT policy_json,diary_read_grants_json,(SELECT count(*) FROM timeline_events) FROM agents",
            [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(saved, (legacy.into(), None, 1));
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            DATABASE_VERSION
        );
    }

    /// Every version that a Space can have goes on, however it began, and none with a table that
    /// Sei did not make.
    #[test]
    fn a_space_of_any_version_is_upgraded() {
        let first: String = (INITIAL.split_inclusive('\n'))
            .filter(|line| !line.contains("batch_request_sha256"))
            .collect();
        for beginning in [INITIAL.to_owned(), first + BATCH_PROOF] {
            for version in 2..DATABASE_VERSION {
                let mut db = Connection::open_in_memory().unwrap();
                db.execute_batch(&beginning).unwrap();
                for step in &LATER[..steps(version)] {
                    db.execute_batch(step).unwrap();
                }
                db.pragma_update(None, "user_version", version).unwrap();
                install_schema(&mut db, version).unwrap_or_else(|e| panic!("{version}: {e}"));
                let now: i64 = db
                    .query_row("PRAGMA user_version", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(now, DATABASE_VERSION);
            }
        }
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        for step in &LATER[..steps(12)] {
            db.execute_batch(step).unwrap();
        }
        db.execute_batch("CREATE TABLE stray(x)").unwrap();
        assert!(matches!(
            install_schema(&mut db, 12),
            Err(StoreError::ForeignDatabase)
        ));
    }

    /// Devices that were paired before each right was given by itself can do what they could.
    #[test]
    fn paired_devices_keep_what_they_could_do_and_get_nothing_more() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        for step in &LATER[..steps(27)] {
            db.execute_batch(step).unwrap();
        }
        db.execute_batch("PRAGMA user_version=27").unwrap();
        let old = r#"[{"permission":"workspace.read","target":{"space":"s"}},
            {"permission":"workspace.write","target":{"space":"s"}},
            {"permission":"workspace.manage","target":{"space":"s"}},
            {"permission":"automation.manage","target":{"space":"s"}}]"#;
        let odd = r#"["workspace.write"]"#;
        for (id, scopes) in [
            ("a", Some(old)),
            ("b", Some(odd)),
            ("c", Some("[]")),
            ("d", None),
        ] {
            db.execute(
                "INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_'||?1,?1,'local','now')",
                [id],
            )
            .unwrap();
            db.execute("INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,noise_public_key,role,scopes_json,paired_via,created_at)
                VALUES('dev_'||?1,'hst_'||?1,'o',?1,'cli',?1,'owner',?2,'cli_token','now')", (id, scopes)).unwrap();
        }
        install_schema(&mut db, 27).unwrap();
        let has = |id: &str| -> Option<String> {
            let found = "SELECT scopes_json FROM paired_devices WHERE label=?";
            db.query_row(found, [id], |r| r.get(0)).unwrap()
        };
        let kept: serde_json::Value = serde_json::from_str(&has("a").unwrap()).unwrap();
        let names: Vec<_> = (kept.as_array().unwrap().iter())
            .map(|grant| {
                (
                    grant["permission"].as_str().unwrap(),
                    &grant["target"]["space"],
                )
            })
            .collect();
        let s = &serde_json::json!("s");
        assert_eq!(
            names,
            [
                ("workspace.read", s),
                ("workspace.write", s),
                ("terminal.read", s),
                ("terminal.write", s)
            ]
        );
        assert_eq!(has("b").as_deref(), Some("[]"), "it never gave anything");
        assert_eq!((has("c").as_deref(), has("d")), (Some("[]"), None));
    }

    #[test]
    fn refusing_the_migration_commit_restores_history_guard_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let mut db = Connection::open(&path).unwrap();
        wal(&db).unwrap();
        let legacy: String = INITIAL
            .split_inclusive('\n')
            .filter(|line| !line.contains("batch_request_sha256"))
            .collect();
        db.execute_batch(&legacy).unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/legacy_append.sql"))
            .unwrap();
        db.execute_batch("PRAGMA user_version=1").unwrap();
        db.commit_hook(Some(|| true)).unwrap();
        assert!(install_schema(&mut db, 1).is_err());
        drop(db);

        let db = read_only(&path.canonicalize().unwrap()).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            1
        );
        assert!(
            db.prepare("SELECT batch_request_sha256 FROM timeline_events")
                .is_err()
        );
        assert_eq!(
            db.query_row(
                "SELECT stream_seq,payload_json FROM timeline_events",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            )
            .unwrap(),
            (1, r#"{"content_blocks":[],"text":"hello"}"#.to_owned())
        );
        let guard: String = db
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name='trg_timeline_events_no_update'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(legacy.contains(&guard));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_filesystem_whose_locks_do_not_hold_gets_no_database() {
        let (linux, wsl) = ("7.0.0-48-generic", "6.6.87.2-microsoft-standard-WSL2");
        // ext4, btrfs and tmpfs, there and here.
        for kind in [0xef53, 0x9123_683e, 0x0102_1994] {
            assert_eq!((unfit(kind, linux), unfit(kind, wsl)), (None, None));
        }
        for kind in [0x6969, 0xff53_4d42, 0xfe53_4d42, 0x0102_1997] {
            assert_eq!(unfit(kind, linux), Some(REMOTE));
        }
        // A folder shared by FUSE is a drive of Windows only there.
        assert_eq!(unfit(0x6573_5546, linux), None);
        for kind in [0x0102_1997, 0x6573_5546] {
            assert!(unfit(kind, wsl).unwrap().contains("Windows drive"));
        }
        // The first WSL calls itself Microsoft too.
        assert!(
            unfit(0x5346_4846, "4.4.0-26100-Microsoft")
                .unwrap()
                .contains("WSL 2")
        );
    }
}
