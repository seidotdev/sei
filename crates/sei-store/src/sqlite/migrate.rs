use super::{Result, StoreError};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) const INITIAL: &str = include_str!(concat!(env!("OUT_DIR"), "/0001_initial.sql"));
const APPLICATION: i64 = 0x53454931;
/// Of the format that this version of Sei writes.
pub const DATABASE_VERSION: i64 = 2 + LATER.len() as i64;
/// Free space that a write leaves alone.
pub(super) const RESERVE: u64 = 128 * 1024 * 1024;
const BATCH_PROOF: &str = include_str!(concat!(env!("OUT_DIR"), "/0001_upgrade_batch_proof.sql"));
const RUN_ENGINE: &str = include_str!(concat!(env!("OUT_DIR"), "/0002_run_engine.sql"));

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

/// A digest of the persisted DDL only. Statistics, root page numbers and user data can change, and
/// a program that was built from a checkout with other line endings left those in the DDL.
fn layout(db: &Connection) -> Result<String> {
    let mut objects = db.prepare(
        "SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name",
    )?;
    let mut hash = Sha256::new();
    for sql in objects.query_map([], |row| row.get::<_, String>(0))? {
        hash.update(sql?.replace("\r\n", "\n"));
        hash.update([0]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Whether the database keeps its log beside it. SQLite makes the two files for that by itself, and
/// of what an elevated process makes, Windows calls the administrators the owner. So they are there
/// before SQLite looks.
#[cfg(windows)]
fn make_sidecars(path: &Path) -> Result<bool> {
    use std::io::{ErrorKind, Read};
    let mut header = [0; 20];
    match fs::File::open(path).and_then(|mut file| file.read_exact(&mut header)) {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::UnexpectedEof) => {
            return Ok(false);
        }
        read => read?,
    }
    if header[18..] != [2, 2] {
        return Ok(false);
    }
    for ext in ["db-wal", "db-shm"] {
        match sei_os::fs::create(&path.with_extension(ext)) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
            _ => {}
        }
    }
    Ok(true)
}

pub(super) fn read_only(path: &Path) -> Result<Connection> {
    #[cfg(windows)]
    make_sidecars(path)?;
    // SQLite refuses a link anywhere on the way. Only the file itself may not be one: on a Mac,
    // `/tmp` and `/var` are.
    let path = match (path.parent(), path.file_name()) {
        (Some(home), Some(file)) => home.canonicalize()?.join(file),
        _ => path.to_owned(),
    };
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}

/// To read what belongs together, while another process may be making or upgrading it.
fn snapshot(path: &Path) -> Result<Connection> {
    let db = read_only(path)?;
    db.execute_batch("BEGIN")?;
    Ok(db)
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

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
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
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let real = home.canonicalize()?;
        // Also where a drive letter or a link leads to another computer, or into Linux.
        let is_here = matches!(real.components().next(), Some(Component::Prefix(first))
            if matches!(first.kind(), Prefix::VerbatimDisk(_) | Prefix::Disk(_)));
        if !is_here {
            return Err(StoreError::UnsupportedDirectory(REMOTE.into()));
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
    let reader = snapshot(path)?;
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
    if version > 0 {
        super::owner::check(&reader, version)?;
    }
    Ok(version)
}

/// The format of the database at `path`, whoever can serve it, and whether it was written down which
/// program may. `None` without one. Never writes.
pub(super) fn chosen(path: &Path) -> Result<Option<(i64, bool)>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(file) if file.len() == 0 => return Ok(None),
        Ok(_) => {}
    }
    check_sidecars(path)?;
    let db = snapshot(path)?;
    let format = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let sql =
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('space_state') WHERE name='program_chosen')";
    let knows: bool = db.query_row(sql, [], |r| r.get(0))?;
    let sql = "SELECT EXISTS(SELECT 1 FROM space_state WHERE program_chosen=1)";
    Ok(Some((
        format,
        knows && db.query_row(sql, [], |r| r.get(0))?,
    )))
}

/// Run the upgrade on a copy inside `scratch`, so that one that cannot work is found out while
/// the database is still in use.
pub(super) fn rehearse(path: &Path, scratch: &Path) -> Result<()> {
    let version = inspect(path)?;
    if version == 0 || version == DATABASE_VERSION {
        return Ok(());
    }
    let copy = super::pool::temporary(scratch)?;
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

fn new_copy(path: &Path) -> PathBuf {
    path.with_extension("db.before-upgrade.new")
}

pub(super) fn drop_copies(path: &Path) -> Result<()> {
    for copy in [new_copy(path), kept_copy(path)] {
        match fs::remove_file(copy) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn fits(path: &Path, database: i64, events: u32) -> Result<bool> {
    // One that is gone fits nobody: whoever had it would begin an empty one.
    let Some((format, _)) = chosen(path)? else {
        return Ok(false);
    };
    if format > database {
        return Ok(false);
    }
    let sql = "SELECT max(coalesce((SELECT max(schema_version) FROM timeline_events),0),
                          coalesce((SELECT max(max_schema_version) FROM session_seals),0))";
    let newest: i64 = snapshot(path)?.query_row(sql, [], |r| r.get(0))?;
    Ok(newest <= i64::from(events))
}

/// Open a database to write to it, after `first`, and have it keep its log beside it.
pub(super) fn with_log(
    path: &Path,
    first: impl FnOnce(&Connection) -> Result<()>,
) -> Result<Connection> {
    let connect = || Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE);
    #[cfg(windows)]
    let had_log = make_sidecars(path)?;
    let db = connect()?;
    first(&db)?;
    wal(&db)?;
    #[cfg(windows)]
    if !had_log {
        drop(db);
        make_sidecars(path)?;
        return Ok(connect()?);
    }
    Ok(db)
}

/// What makes an empty file a database of Sei's. All at once: whoever looks in between, or after a
/// crash there, would take it for another application's.
const MARK: &str = "BEGIN; PRAGMA auto_vacuum=INCREMENTAL; \
                    PRAGMA application_id=0x53454931; COMMIT;";

/// The database is gone, and a copy from before an upgrade may be all that is left of it.
pub(super) fn only_a_copy(path: &Path) -> StoreError {
    StoreError::Refused(format!(
        "the database {} is gone or empty. Its copy from before an upgrade is kept: {}",
        path.display(),
        kept_copy(path).display()
    ))
}

pub(super) fn open(path: &Path, reserve: u64) -> Result<Connection> {
    let version = inspect(path)?;
    if version == 0 && kept_copy(path).exists() {
        return Err(only_a_copy(path));
    }
    super::pool::private_file(path)?;
    let mut db = with_log(path, |db| {
        if version == 0 {
            db.execute_batch(MARK)?;
        }
        Ok(())
    })?;
    configure(&db, true)?;
    if version < DATABASE_VERSION {
        if version > 0 {
            let space = super::maintenance::Maintenance::new(path.to_owned(), reserve);
            let new = new_copy(path);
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
const LATER: [&str; 65] = [
    RUN_ENGINE,
    include_str!(concat!(env!("OUT_DIR"), "/0003_session_seals.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0004_governance_ledgers.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0005_queue_origin.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0006_usage_details.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0007_fork_reset.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0008_goal_limits.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0009_duties.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0010_purge_grants.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0011_budgets.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0012_bots.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0013_cards.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0014_takeover.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0015_observed.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0016_attention.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0017_workers.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0018_memory.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0019_trace.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0020_plugins.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0021_plugin_hooks.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0022_harness_checks.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0023_plugin_requests.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0024_plugin_versions.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0025_plugin_notes.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0026_plugin_panels.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0027_attachments_accounts.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0028_device_rights.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0029_panels.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0030_drafts.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0031_client_calls.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0032_push.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0033_plugin_retries.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0034_request_devices.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0035_endpoint_id.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0036_local_owner.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0037_result_versions.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0038_follow_up.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0039_work_origins.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0040_work_inputs.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0041_bot_files.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0042_ways.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0043_look_later.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0044_beside.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0045_told_results.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0046_delegations.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0047_routes.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0048_bot_folder.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0049_scopes.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0050_projects.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0051_project_context.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0052_library.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0053_pulls.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0054_chosen_program.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0055_telemetry_choice.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0056_receipts_are_json.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0057_reviews_on_demand.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0058_talk.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0059_indexes.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0060_agent_sessions.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0061_work_graph.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0062_hand_over.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0063_barred.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0064_engines.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0065_event_indexes.sql")),
    include_str!(concat!(env!("OUT_DIR"), "/0066_automations.sql")),
];

/// How many of [`LATER`] a database of this version has behind it. The first leads to version 3.
fn steps(version: i64) -> usize {
    (version - 2).max(0) as usize
}

fn install_schema(db: &mut Connection, version: i64) -> Result<()> {
    // A table that others refer to can only be made anew without them, and no transaction can switch
    // them off. All of them are checked before it commits.
    db.pragma_update(None, "foreign_keys", false)?;
    let done = upgrade(db, version);
    db.pragma_update(None, "foreign_keys", true)?;
    done
}

fn upgrade(db: &mut Connection, version: i64) -> Result<()> {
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

#[cfg(windows)]
pub(super) fn check_sidecars(path: &Path) -> Result<()> {
    for ext in ["db-wal", "db-shm"] {
        let mut options = fs::OpenOptions::new();
        match sei_os::fs::private(options.read(true)).open(path.with_extension(ext)) {
            Ok(file) if sei_os::fs::is_private_file(&file)? => {}
            Ok(_) => {
                return Err(StoreError::UnsupportedDirectory(
                    "others on this computer get at what belongs to the database".into(),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn check_sidecars(_path: &Path) -> Result<()> {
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
    use std::collections::BTreeMap;

    /// A Task that went to another Bot took its Session along. Who made that is known only from the
    /// receipt of its first run.
    #[test]
    fn what_stood_in_a_goal_is_a_part_of_it_after_the_upgrade_and_nothing_else_moves() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        for step in &LATER[..steps(60)] {
            db.execute_batch(step).unwrap();
        }
        db.execute_batch(
            "INSERT INTO segments(segment_uuid,created_at) VALUES('1','now');
             INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at) VALUES('prj_1','k','folder','p','now','now');
             INSERT INTO agents(id,kind,project_id,bot_role,head_segment_id,title,model_config_json,created_at,updated_at)
               VALUES('agt_1','bot','prj_1','project_coordinator',1,'b','{}','now','now');
             INSERT INTO work_items(id,kind,origin_role,title,project_id,owner_agent_id,max_open,max_drafts,created_at,updated_at)
               VALUES('wrk_goal','goal','owner','g','prj_1','agt_1',2,1,'now','now');
             INSERT INTO work_items(id,kind,origin_role,title,project_id,owner_agent_id,goal_id,parent_id,plan_status,execution_mode,created_at,updated_at) VALUES
               ('wrk_a','task','owner','a','prj_1','agt_1','wrk_goal',NULL,'ready','deliver','now','now'),
               ('wrk_b','task','owner','b','prj_1','agt_1','wrk_goal',NULL,'rejected','deliver','now','now'),
               ('wrk_in_a','task','owner','in a','prj_1','agt_1','wrk_goal','wrk_a','ready','deliver','now','now'),
               ('wrk_watch','task','owner','w','prj_1','agt_1','wrk_goal',NULL,'ready','wake_bot','now','now'),
               ('wrk_alone','task','owner','x','prj_1','agt_1',NULL,NULL,'ready','deliver','now','now'),
               ('wrk_in_x','task','owner','in x','prj_1','agt_1',NULL,'wrk_alone','ready','deliver','now','now');
             INSERT INTO budget_ledgers(scope_kind,scope_id,window_key,limit_microusd,spent_microusd,updated_at) VALUES('work_item','wrk_goal','lifetime',9,0,'now');
             INSERT INTO usage_attempts(attempt_id,agent_id,work_item_id,provider,model,cost_microusd,usage_status,occurred_at) VALUES
               ('u1','agt_1','wrk_in_a','codex','m',3,'reported','now'),('u2','agt_1','wrk_in_x','codex','m',5,'reported','now');
             PRAGMA user_version=60;",
        )
        .unwrap();
        let all = |db: &Connection, sql: &str| -> Vec<String> {
            let mut query = db.prepare(sql).unwrap();
            let found = query.query_map([], |r| r.get(0)).unwrap();
            found.collect::<rusqlite::Result<_>>().unwrap()
        };
        const REST: &str = "SELECT json_array(id,kind,goal_id,plan_status,execution_mode,owner_agent_id,max_open,max_drafts,revision) FROM work_items ORDER BY rowid";
        const PARENTS: &str = "SELECT id||' '||coalesce(parent_id,'-')||' '||coalesce(goal_id,'-') FROM work_items ORDER BY rowid";
        const SPENT: &str = "SELECT json_array(scope_id,limit_microusd,spent_microusd,has_unknown) FROM budget_ledgers";
        let (rest, parents, spent) = (all(&db, REST), all(&db, PARENTS), all(&db, SPENT));

        // One that is not in the Goal of what it is a part of: nothing changes at all.
        let set = |db: &Connection, goal: &str| {
            use rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER;
            db.set_db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER, false)
                .unwrap();
            let sql = format!("UPDATE work_items SET goal_id={goal} WHERE id='wrk_in_a'");
            db.execute_batch(&sql).unwrap();
            db.set_db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER, true)
                .unwrap();
        };
        set(&db, "NULL");
        let broken = all(&db, PARENTS);
        install_schema(&mut db, 60).unwrap_err();
        assert_eq!(all(&db, PARENTS), broken);
        assert_eq!(
            all(
                &db,
                "SELECT name FROM sqlite_schema WHERE name IN ('usage_scopes','work_items_new')"
            ),
            [""; 0]
        );
        assert_eq!(
            all(&db, "SELECT user_version||'' FROM pragma_user_version"),
            ["60"]
        );
        set(&db, "'wrk_goal'");
        assert_eq!(all(&db, PARENTS), parents);
        // Nor when somebody outside wrote the Goal that a Task of the user is in.
        let wrote = |db: &Connection, who: &str| {
            let was: String = (db.query_row(
                "SELECT sql FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%origin_role is immutable%' AND tbl_name='work_items'",
                [],
                |r| r.get(0),
            ))
            .unwrap();
            let name = was.split_whitespace().nth(2).unwrap();
            db.execute_batch(&format!(
                "DROP TRIGGER {name}; UPDATE work_items SET origin_role='{who}' WHERE id='wrk_goal'; {was}"
            ))
            .unwrap();
        };
        wrote(&db, "member");
        let why = install_schema(&mut db, 60).unwrap_err().to_string();
        assert!(why.contains("a Goal that somebody outside wrote"), "{why}");
        assert_eq!(all(&db, PARENTS), parents);
        assert!(why.contains(": wrk_a. With"), "{why}");
        // Done as it says, the upgrade goes through, and these stay where they were.
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy.db");
        db.execute("VACUUM INTO ?", [copy.to_str().unwrap()])
            .unwrap();
        let mut ended = Connection::open(&copy).unwrap();
        // The other one was turned down, and nobody could cancel it any more.
        let end = "UPDATE work_items SET lifecycle='archived' WHERE id='wrk_a'";
        ended.execute_batch(end).unwrap();
        install_schema(&mut ended, 60).unwrap();
        let theirs = "SELECT parent_id||' '||origin_role FROM work_items WHERE id='wrk_a'";
        assert_eq!(all(&ended, theirs), ["wrk_goal owner"]);
        wrote(&db, "owner");

        install_schema(&mut db, 60).unwrap();
        assert_eq!(all(&db, REST), rest);
        assert_eq!(all(&db, SPENT), spent);
        assert_eq!(
            all(&db, PARENTS),
            [
                "wrk_goal - -",
                "wrk_a wrk_goal wrk_goal",
                "wrk_b wrk_goal wrk_goal",
                "wrk_in_a wrk_a wrk_goal",
                "wrk_watch - wrk_goal",
                "wrk_alone - -",
                "wrk_in_x wrk_alone -",
            ]
        );
        assert_eq!(
            all(
                &db,
                "SELECT scope_id||' '||attempt_id FROM usage_scopes ORDER BY 1"
            ),
            [
                "wrk_a u1",
                "wrk_alone u2",
                "wrk_goal u1",
                "wrk_in_a u1",
                "wrk_in_x u2"
            ]
        );
        // Only a part of a Task is known to follow: nobody could be named for one.
        assert_eq!(
            all(
                &db,
                "SELECT id FROM work_items WHERE lead_named=0 ORDER BY rowid"
            ),
            ["wrk_in_a", "wrk_in_x"]
        );
    }

    #[test]
    fn sessions_go_back_to_whoever_made_them_and_are_nobodys_without_proof() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        for step in &LATER[..steps(59)] {
            db.execute_batch(step).unwrap();
        }
        let agt = |n: char| format!("agt_01ARZ3NDEKTSV4RRFFQ69G5F0{n}");
        let (one, two) = (agt('1'), agt('2'));
        db.execute_batch(
            "INSERT INTO segments(segment_uuid,created_at) VALUES('1','now'),('2','now'),('3','now'),('4','now'),('5','now');
             INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_1','h','local','now');",
        )
        .unwrap();
        for (id, project) in [(&one, "prj_1"), (&two, "prj_2")] {
            db.execute_batch(&format!(
                "INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at) VALUES('{project}','{project}','folder','{project}','now','now');
                 INSERT INTO agents(id,kind,project_id,bot_role,head_segment_id,title,model_config_json,created_at,updated_at)
                   VALUES('{id}','bot','{project}','project_coordinator',{},'b','{{}}','now','now');",
                &project[4..]
            ))
            .unwrap();
        }
        db.execute_batch(
            "INSERT INTO project_hosts(id,project_id,host_id,root_path,updated_at) VALUES('phs_1','prj_1','hst_1','/x','now');
             INSERT INTO checkouts(id,project_host_id,kind,root_path,created_at) VALUES('chk_1','phs_1','directory','/x','now');
             INSERT INTO workspaces(id,project_id,host_id,checkout_id,title,created_at,updated_at)
               VALUES('wks_1','prj_1','hst_1','chk_1','w','now','now');",
        )
        .unwrap();
        // All of them are with the second Bot now.
        for n in ['3', '4', '5'] {
            db.execute_batch(&format!(
                "INSERT INTO agents(id,kind,parent_agent_id,workspace_id,head_segment_id,title,model_config_json,created_at,updated_at)
                 VALUES('{0}','session','{two}','wks_1',{n},'s','{{}}','now','now');
                 INSERT INTO agent_queue_items(id,agent_id,position,content,created_at,updated_at) VALUES('que_{n}','{0}',1,'x','now','now');",
                agt(n)
            ))
            .unwrap();
        }
        for (n, run) in [('3', "run_3"), ('4', "run_4")] {
            db.execute_batch(&format!(
                "INSERT INTO work_items(id,kind,origin_role,owner_agent_id,bound_agent_id,title,created_at,updated_at)
                   VALUES('wrk_{n}','task','owner','{two}','{0}','t','now','now');
                 INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,agent_id,initiator_member_id,input_sha256,admitted_at)
                   VALUES('{run}','wrk_{n}',1,'{{\"goal_id\":null}}','k','{0}','owner','d','2026-01-01');",
                agt(n)
            ))
            .unwrap();
        }
        db.execute_batch(
            "INSERT INTO work_items(id,kind,origin_role,title,created_at,updated_at)
               VALUES('wrk_whole','task','owner','t','now','now'),('wrk_goal','goal','owner','g','now','now');
             UPDATE work_items SET parent_id='wrk_whole' WHERE id='wrk_4';
             INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,agent_id,initiator_member_id,input_sha256,admitted_at,outcome,ended_at)
               SELECT 'run_6',task_id,1,'{\"goal_id\":\"wrk_was\"}','k2',agent_id,'owner','d','2026-01-02','completed','2026-01-02' FROM runs WHERE id='run_3'
               UNION ALL SELECT 'run_5',task_id,1,'{\"purged\":true}','k3',agent_id,'owner','d','2026-01-02','completed','2026-01-02' FROM runs WHERE id='run_3';
             -- These joined the Goal after they ran, with their Sessions.
             BEGIN;
             UPDATE work_items SET parent_id=NULL WHERE id='wrk_4';
             UPDATE work_items SET goal_id='wrk_goal' WHERE id IN ('wrk_3','wrk_4','wrk_whole');
             UPDATE work_items SET parent_id='wrk_whole' WHERE id='wrk_4';
             UPDATE agents SET goal_id='wrk_goal' WHERE id IN (SELECT bound_agent_id FROM work_items WHERE goal_id='wrk_goal');
             COMMIT;",
        )
        .unwrap();
        let receipt = serde_json::json!({ "run_id": "run_3",
            "session": { "session_id": agt('3'), "coordinator_id": one } });
        db.execute(
            "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
             VALUES('run_lifetime','run_3','run_3','run','d','completed',?,NULL)",
            [receipt.to_string()],
        )
        .unwrap();
        let of = |db: &Connection| -> Vec<(Option<String>, bool, bool)> {
            db.prepare("SELECT parent_agent_id,legacy_isolated,origin_event_id IS NULL FROM agents ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        db.execute_batch(&format!(
            "INSERT INTO physical_sessions(id,agent_id,ordinal,provider,native_session_id,native_thread_id,created_at,updated_at)
             VALUES('psn_1','{0}',1,'claude','s',NULL,'now','now'),('psn_2','{0}',2,'codex',NULL,'t','now','now'),('psn_3','{0}',3,'pi',NULL,NULL,'now','now');",
            agt('3')
        ))
        .unwrap();
        // An upgrade that does not get to its end changes nothing.
        db.execute_batch("PRAGMA user_version=59").unwrap();
        db.commit_hook(Some(|| true)).unwrap();
        install_schema(&mut db, 59).unwrap_err();
        db.commit_hook(None::<fn() -> bool>).unwrap();
        db.prepare("SELECT legacy_isolated FROM agents")
            .unwrap_err();

        install_schema(&mut db, 59).unwrap();
        let native: String = db
            .query_row("SELECT group_concat(coalesce(native_session_id,'-'),' ' ORDER BY ordinal) FROM physical_sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(native, "s t -", "both names of it are one");
        assert_eq!(
            of(&db),
            [
                (None, false, true),
                (None, false, true),
                (Some(one), false, true),
                (Some(two.clone()), true, true),
                (Some(two), false, true),
            ]
        );
        let now: (String, String) = db
            .query_row(
                "SELECT a.session_id,response_json->>'$.session.session_id' FROM agents a,rpc_idempotency_receipts WHERE a.id=?",
                [agt('3')],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let session = agt('3').replace("agt_", "ses_");
        assert_eq!(now, (session.clone(), session));
        let ran_for: Vec<Option<String>> = db
            .prepare("SELECT nearest_goal FROM runs ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let is = |text: &str| Some(text.to_owned());
        assert_eq!(
            ran_for,
            [
                None,
                is("a part of wrk_whole"),
                is("unknown"),
                is("wrk_was")
            ]
        );
        let waits: Vec<String> = db
            .prepare("SELECT status FROM agent_queue_items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(waits, ["pending", "paused", "pending"]);
    }

    #[test]
    fn an_answer_that_was_kept_as_plain_text_becomes_json() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        for step in &LATER[..steps(56)] {
            db.execute_batch(step).unwrap();
        }
        db.execute_batch(
            r#"INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at) VALUES
              ('rpc','host','one','workspace.create','d','completed','wks_one','later'),
              ('rpc','host','two','work_item.create','d','completed','{"id":"wrk_two"}','later'),
              ('rpc','host','three','work_item.create','d','pending',NULL,'later');"#,
        )
        .unwrap();
        install_schema(&mut db, 56).unwrap();
        let mut kept = db
            .prepare("SELECT response_json FROM rpc_idempotency_receipts ORDER BY seq")
            .unwrap();
        let kept = kept.query_map([], |r| r.get(0)).unwrap();
        let kept: Vec<Option<String>> = kept.map(|one| one.unwrap()).collect();
        let is = [Some(r#""wks_one""#), Some(r#"{"id":"wrk_two"}"#), None];
        assert_eq!(kept, is.map(|one| one.map(Into::into)));
    }

    #[test]
    fn upgrading_duties_keeps_the_exact_open_deliveries() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(INITIAL).unwrap();
        for step in &LATER[..steps(38)] {
            db.execute_batch(step).unwrap();
        }
        db.execute_batch("PRAGMA foreign_keys=ON;
            INSERT INTO segments(segment_uuid,created_at) VALUES('root','now');
            INSERT INTO agents(id,kind,bot_role,head_segment_id,title,model_config_json,created_at,updated_at)
              VALUES('agt_one','bot','specialist',1,'watch','{}','now','now');
            INSERT INTO work_items(id,kind,origin_role,owner_agent_id,title,created_at,updated_at)
              VALUES('wrk_one','task','owner','agt_one','task','now','now');").unwrap();
        for (kind, status) in [
            ("batch_fanin", "watching_batch"),
            ("exception", "awaiting_fulfillment"),
            ("patrol", "escalated"),
        ] {
            db.execute("INSERT INTO coordination_duties
                (id,work_item_id,batch_id,duty_kind,lead_agent_id,status,created_at,updated_at,
                members_json,trigger_key,woken_at,deliveries,next_delivery_at,admitted_ref,left_ms,since_seq,read_at,go_at)
                VALUES('dty_'||?1,'wrk_one','batch',?1,'agt_one',?2,'start','end',
                '[1]',?1,'wake',3,'next','queue',417,71,'read','go')",(kind,status)).unwrap();
        }
        let old = db
            .prepare("SELECT * FROM coordination_duties")
            .unwrap()
            .column_names()
            .collect::<Vec<_>>()
            .join(",");
        let snapshot = |db: &Connection| {
            let mut query = db
                .prepare(&format!(
                    "SELECT {old} FROM coordination_duties ORDER BY id"
                ))
                .unwrap();
            query
                .query_map([], |row| {
                    (0..24)
                        .map(|i| row.get::<_, rusqlite::types::Value>(i))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        // What a service named, what Sei named itself for it, and what it could be mistaken for.
        db.execute_batch(r#"INSERT INTO connectors(id,kind,auth_ref,filter_config_json,created_at) VALUES('con_1','github','repo','{}','now'),('con_2','webhook','alerts','{}','now');
            INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at) VALUES
              ('webhook_replay','con_1','event:own','channel.message','d','completed','{"kind":"push"}','then'),
              ('webhook_replay','con_1','odd','channel.message','e','completed','{}','then'),
              ('webhook_replay','con_2','one','channel.message','d','completed','{"kind":"push"}','then'),
              ('webhook_replay','con_1','event:k','channel.message','','completed','null','later');"#).unwrap();
        let before = snapshot(&db);
        install_schema(&mut db, 38).unwrap();
        assert_eq!(snapshot(&db), before);
        let kept: Vec<String> = db
            .prepare("SELECT caller_key||' '||idempotency_key||' '||expires_at FROM rpc_idempotency_receipts ORDER BY seq")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            kept,
            [
                "con_1 event:own then",
                "con_1 odd then",
                "con_2 one then",
                "con_1/own event:k later",
                "con_1/own body:push:d then"
            ]
        );
        db.execute("UPDATE work_items SET lifecycle='parked'", [])
            .unwrap();
        db.execute("UPDATE work_items SET lifecycle='open'", [])
            .unwrap();
        assert!(db.prepare("SELECT 1 FROM coordination_duties WHERE id='dty_exception' AND deadline_at IS NOT NULL AND left_ms IS NULL").unwrap().exists([]).unwrap());
    }

    #[test]
    fn a_new_database_is_seis_from_its_first_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sei.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(MARK).unwrap();
        let header = fs::read(&path).unwrap();
        // SQLite counts there how often the file was changed.
        assert_eq!(header[24..28], 1u32.to_be_bytes());
        let number = |name| db.pragma_query_value(None, name, |r| r.get::<_, i64>(0));
        assert_eq!(number("application_id").unwrap(), APPLICATION);
        assert_eq!(number("auto_vacuum").unwrap(), 2);
    }

    #[test]
    fn a_database_made_meanwhile_is_not_read_as_half_of_each() {
        let dir = tempfile::tempdir().unwrap();
        let path = sei_os::fs::full(dir.path()).unwrap().join("sei.db");
        fs::write(&path, "").unwrap();
        let reader = snapshot(&path).unwrap();
        let number = |name| reader.pragma_query_value(None, name, |r| r.get::<_, i64>(0));
        assert_eq!(number("application_id").unwrap(), 0);
        let maker = Connection::open(&path).unwrap();
        maker.busy_timeout(std::time::Duration::ZERO).unwrap();
        // It may have to wait for the reader.
        let _ = maker.execute_batch(MARK);
        let _ = maker.execute_batch("PRAGMA user_version=2");
        assert_eq!(number("user_version").unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_may_be_reached_by_a_link_and_the_file_may_not_be_one() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (home, link) = (dir.path().join("home"), dir.path().join("link"));
        fs::create_dir(&home).unwrap();
        let db = Connection::open(home.join("sei.db")).unwrap();
        db.execute_batch("PRAGMA user_version=7").unwrap();
        symlink(&home, &link).unwrap();
        assert_eq!(chosen(&link.join("sei.db")).unwrap(), Some((7, false)));
        symlink(home.join("sei.db"), home.join("other.db")).unwrap();
        assert!(chosen(&link.join("other.db")).is_err());
    }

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

        db.execute_batch(include_str!(concat!(
            env!("OUT_DIR"),
            "/0003_session_seals.sql"
        )))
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
        let proof = include_str!(concat!(env!("OUT_DIR"), "/0001_upgrade_batch_proof.sql"));
        for initial in [INITIAL.to_owned(), legacy + proof] {
            let mut db = Connection::open_in_memory().unwrap();
            for part in [
                initial.as_str(),
                RUN_ENGINE,
                include_str!(concat!(env!("OUT_DIR"), "/0003_session_seals.sql")),
                include_str!(concat!(env!("OUT_DIR"), "/0004_governance_ledgers.sql")),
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
        for (beginning, line) in [
            (INITIAL.to_owned(), "\n"),
            (first + BATCH_PROOF, "\n"),
            (INITIAL.to_owned(), "\r\n"),
        ] {
            for version in 2..DATABASE_VERSION {
                let mut db = Connection::open_in_memory().unwrap();
                db.execute_batch(&beginning.replace('\n', line)).unwrap();
                for step in &LATER[..steps(version)] {
                    db.execute_batch(&step.replace('\n', line)).unwrap();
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

    /// A Space with every row as version 0.1.0 wrote it. A phone approved an answer that the
    /// service then put off, and set a schedule. Another machine has a Session with a checkout.
    fn made_by_the_first_release() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("space");
        fs::create_dir(&home).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let db = Connection::open(home.join("sei.db")).unwrap();
        db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; PRAGMA application_id=0x53454931;")
            .unwrap();
        db.execute_batch(INITIAL).unwrap();
        for step in &LATER[..steps(35)] {
            db.execute_batch(step).unwrap();
        }
        // These rows are as they became. Nothing may follow from them again.
        db.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
            false,
        )
        .unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/made-by-0.1.0.sql"))
            .unwrap();
        db.execute_batch("PRAGMA user_version=35").unwrap();
        (dir, home)
    }

    /// All that is in these tables.
    fn rows(home: &Path, tables: &[&str]) -> Vec<BTreeMap<String, rusqlite::types::Value>> {
        let db = read_only(&home.canonicalize().unwrap().join("sei.db")).unwrap();
        let mut all = Vec::new();
        for table in tables {
            let mut query = db
                .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
                .unwrap();
            // One that a turn ran in had two names, and has one now.
            let names: Vec<String> = query.column_names().map(String::from).collect();
            let (native, others): (Vec<usize>, Vec<usize>) =
                (0..names.len()).partition(|n| names[*n].starts_with("native_"));
            let of = |r: &rusqlite::Row<'_>| {
                let mut row: BTreeMap<_, _> = (others.iter())
                    .map(|n| Ok((names[*n].clone(), r.get(*n)?)))
                    .collect::<rusqlite::Result<_>>()?;
                let ids = native.iter().map(|n| r.get(*n));
                let ids = ids.collect::<rusqlite::Result<Vec<rusqlite::types::Value>>>()?;
                let id = (ids.into_iter()).find(|id| *id != rusqlite::types::Value::Null);
                row.insert("native".into(), id.unwrap_or(rusqlite::types::Value::Null));
                Ok(row)
            };
            let found: rusqlite::Result<Vec<_>> = query.query_map([], of).unwrap().collect();
            let found = found.unwrap();
            assert!(!found.is_empty(), "{table}");
            all.extend(found);
        }
        all
    }

    #[cfg_attr(windows, ignore = "an older Space is nobody's there")]
    #[test]
    fn what_a_device_set_up_outlives_the_upgrade_and_goes_on_under_its_new_key() {
        use futures_lite::future::block_on;
        use sei_types::{error::ErrorCode, schema::DeviceKind, store::*};
        const SET_UP: [&str; 9] = [
            "effect_receipts",
            "gates",
            "work_items",
            "projects",
            "agents",
            "workspaces",
            "checkouts",
            "physical_sessions",
            "timeline_events",
        ];
        const PHONE: &str = "a key of the phone";
        const BUILD: &str = "a key of the other machine";
        let (_dir, home) = made_by_the_first_release();
        let mut before = rows(&home, &SET_UP);
        // What is part of a Goal is said in one place now, and a Session has none of its own.
        for row in &mut before {
            row.retain(|name, _| !matches!(&**name, "bound_goal_key" | "session_goal_key"));
        }
        let keys = || -> Vec<(String, String, Option<String>)> {
            let db = read_only(&home.canonicalize().unwrap().join("sei.db")).unwrap();
            let column = match db.prepare("SELECT endpoint_id FROM hosts") {
                Ok(_) => "endpoint_id",
                Err(_) => "noise_public_key",
            };
            let mut query = db
                .prepare(&format!(
                    "SELECT d.id,d.{column},h.{column} FROM paired_devices d
                     LEFT JOIN hosts h ON h.device_id=d.id WHERE d.revoked_at IS NULL ORDER BY d.device_kind"
                ))
                .unwrap();
            let of = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
            let all: rusqlite::Result<_> = query.query_map([], of).unwrap().collect();
            all.unwrap()
        };
        let old = keys();
        assert_eq!(old.len(), 2);

        let pool = super::super::StorePool::open(&home).unwrap();
        let after = || {
            let mut after = rows(&home, &SET_UP);
            for (now, old) in after.iter_mut().zip(&before) {
                now.retain(|name, _| old.contains_key(name));
            }
            after
        };
        assert_eq!(after(), before);
        // Where that would send what it is told was not noted then, so it is asked about again.
        let why: Vec<String> = read_only(&home.canonicalize().unwrap().join("sei.db"))
            .unwrap()
            .prepare("SELECT revoked_reason FROM standing_grants")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(why, ["destination_unknown"]);
        let marked = |key: &String| format!("x25519:{key}");
        let expected: Vec<_> = (old.iter())
            .map(|(id, key, host)| (id.clone(), marked(key), host.as_ref().map(marked)))
            .collect();
        assert_eq!(keys(), expected, "still paired, each with its old key");
        for (_, key, _) in &old {
            assert!(block_on(pool.device_by_key(key)).unwrap().is_none());
        }

        let devices = block_on(pool.devices()).unwrap();
        let of = |worker: bool| {
            let mut all = devices.iter();
            all.find(|d| (d.device_kind == DeviceKind::Worker) == worker)
                .unwrap()
        };
        let (phone, build) = (of(false), of(true));
        let replace = |id, kind, key: &str| {
            let done = block_on(pool.replace_device(id, kind, key));
            done.map_err(|e| e.code)
        };
        let no = Err(ErrorCode::Conflict);
        assert_eq!(replace(phone.id, DeviceKind::Worker, PHONE), no);
        assert_eq!(replace(phone.id, phone.device_kind, "x25519:other"), no);
        assert_eq!(replace(phone.id, phone.device_kind, PHONE), Ok(()));
        assert_eq!(replace(build.id, build.device_kind, PHONE), no, "in use");
        assert_eq!(replace(build.id, build.device_kind, BUILD), Ok(()));
        // Nor one in normal use, which it is now.
        assert_eq!(replace(phone.id, phone.device_kind, "another"), no);
        let found = block_on(pool.device_by_key(PHONE)).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&found).unwrap(),
            serde_json::to_value(sei_types::schema::PairedDevice {
                endpoint_id: PHONE.into(),
                ..phone.clone()
            })
            .unwrap()
        );
        assert_eq!(after(), before);

        // The time of the answer and of the schedule comes.
        Connection::open(home.join("sei.db"))
            .unwrap()
            .execute_batch(
                "UPDATE effect_receipts SET next_attempt_at=strftime('%Y-%m-%dT%H:%M:%fZ','now');
                 UPDATE work_items SET next_run_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 minute'),
                   trigger_config_json=json_set(trigger_config_json,'$.from',strftime('%Y-%m-%dT%H:%M:%fZ','now','-61 minutes'))
                  WHERE next_run_at IS NOT NULL",
            )
            .unwrap();
        let channel = block_on(pool.channels()).unwrap().remove(0);
        let next = block_on(pool.next_part(channel.channel_id.parse().unwrap())).unwrap();
        let NextPart::Send {
            operation, text, ..
        } = next
        else {
            panic!("{next:?}");
        };
        assert_eq!(text, "It is done");
        assert!(block_on(pool.claim_part(&operation)).unwrap());
        let most = Most {
            minutes: 1000,
            per_bot: 10,
        };
        assert_eq!(block_on(pool.due_schedules(most)).unwrap().len(), 1);

        // The other machine is the one it was, with its Session and what that needs.
        let hosts = || block_on(pool.hosts()).unwrap();
        let was = hosts().into_iter().find(|h| !h.here).unwrap();
        let facts = was.facts.unwrap();
        let host = block_on(pool.host_up(build.id, &facts)).unwrap();
        assert_eq!((Some(host), hosts().len()), (was.host_id, 2));
        assert_eq!(keys()[1].2.as_deref(), Some(BUILD));
        let copies = block_on(pool.copies(host, Vec::new())).unwrap();
        assert!(copies.len() == 1 && copies[0].needed && copies[0].sessions.len() == 1);
    }

    #[cfg_attr(windows, ignore = "an older Space is nobody's there")]
    #[test]
    fn a_device_that_was_revoked_does_not_come_back_by_replacing_it() {
        use futures_lite::future::block_on;
        use sei_types::{error::ErrorCode, schema::RevocationReason, store::DeviceStore};
        let (_dir, home) = made_by_the_first_release();
        let pool = super::super::StorePool::open(&home).unwrap();
        let lost = block_on(pool.devices()).unwrap().remove(0);
        block_on(pool.revoke_device(lost.id, RevocationReason::LostDevice)).unwrap();
        let back = block_on(pool.replace_device(lost.id, lost.device_kind, "new"));
        assert_eq!(back.unwrap_err().code, ErrorCode::Conflict);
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
