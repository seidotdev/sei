use rusqlite::Connection;
use sei_store::{
    BlobStore, FeedStore, ProjectStore,
    sqlite::{DATABASE_VERSION, StorePool},
};
use std::fs;

#[test]
fn future_schema_stays_byte_identical() {
    let home = tempfile::tempdir().unwrap();
    let space = home.path().join("space");
    {
        let _pool = StorePool::open(&space).unwrap();
    }
    let path = space.join("sei.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("PRAGMA application_id = 0x53454931; PRAGMA user_version = 99;")
        .unwrap();
    drop(connection);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    }
    let before = fs::read(&path).unwrap();
    let err = StorePool::open(&space).err().unwrap();
    assert_eq!(err.code(), sei_types::error::ErrorCode::SchemaReadOnly);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
    }
    assert_eq!(fs::read(path).unwrap(), before);
}

const ROOT: &str = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const GOAL: &str = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAW";
const CHILD: &str = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAX";

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, StorePool, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("space");
    let pool = StorePool::open(&path).unwrap();
    let db = Connection::open(path.join("sei.db")).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA recursive_triggers=ON")
        .unwrap();
    for (id, kind, parent) in [
        (ROOT, "task", None),
        (GOAL, "goal", None),
        (CHILD, "task", Some(ROOT)),
    ] {
        db.execute(
            "INSERT INTO work_items(id,kind,origin_role,parent_id,title,created_at,updated_at)
                VALUES(?,?,'member',?,'task','2026-12-21','2026-12-21')",
            (id, kind, parent),
        )
        .unwrap();
    }
    (dir, path, pool, db)
}

#[test]
fn attaching_a_tree_restores_edges_and_rolls_back_on_invalid_goal() {
    let (_dir, _path, pool, db) = fixture();
    assert!(
        pool.attach_task_tree(ROOT.parse().unwrap(), CHILD.parse().unwrap())
            .is_err()
    );
    let parent = || {
        db.query_row(
            "SELECT parent_id FROM work_items WHERE id=?",
            [CHILD],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(parent(), ROOT);
    pool.attach_task_tree(ROOT.parse().unwrap(), GOAL.parse().unwrap())
        .unwrap();
    assert_eq!(parent(), ROOT);
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM work_items WHERE goal_id=?",
            [GOAL],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
}

#[test]
fn online_backup_preserves_a_consistent_private_snapshot() {
    let (dir, path, pool, db) = fixture();
    let target = dir.path().join("snapshot.db");
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let writer = Connection::open(path.join("sei.db")).unwrap();
            barrier.wait();
            for n in 1..30 {
                writer
                    .execute("UPDATE work_items SET revision=?", [n])
                    .unwrap();
            }
        });
        barrier.wait();
        pool.backup(&target).unwrap();
    });
    assert!(pool.backup(&target).is_err());
    let snapshot = Connection::open(&target).unwrap();
    assert_eq!(
        snapshot
            .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(
        snapshot
            .query_row(
                "SELECT count(distinct revision),count(*) FROM work_items",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            )
            .unwrap(),
        (1, 3)
    );
    assert_eq!(
        db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    assert!(matches!(
        StorePool::open(&path),
        Err(sei_store::sqlite::StoreError::WriterActive)
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [
            &target,
            &path.join("sei.db"),
            &path.join("sei.db-wal"),
            &path.join("sei.db-shm"),
        ] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn uncertain_commit_closes_the_pool_to_reads_and_writes() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    // Only the child process constrains its SQLite VFS. Ignore SIGXFSZ so write returns EFBIG.
    if std::env::var_os("SEI_TEST_WAL_LIMIT").is_none() {
        let result = std::process::Command::new("sh")
            .args(["-c", "trap '' XFSZ; exec \"$@\"", "sh"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "uncertain_commit_closes_the_pool_to_reads_and_writes",
            ])
            .env("SEI_TEST_WAL_LIMIT", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let (dir, _, pool, db) = fixture();
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    let (soft, hard) = getrlimit(Resource::RLIMIT_FSIZE).unwrap();
    setrlimit(Resource::RLIMIT_FSIZE, 512, hard).unwrap();
    let result = pool.attach_task_tree(ROOT.parse().unwrap(), GOAL.parse().unwrap());
    setrlimit(Resource::RLIMIT_FSIZE, soft, hard).unwrap();
    assert!(
        matches!(result, Err(sei_store::sqlite::StoreError::Unknown)),
        "{result:?}"
    );
    assert!(matches!(
        pool.backup(&dir.path().join("backup.db")),
        Err(sei_store::sqlite::StoreError::Unknown)
    ));
    assert!(matches!(
        pool.attach_task_tree(ROOT.parse().unwrap(), GOAL.parse().unwrap()),
        Err(sei_store::sqlite::StoreError::Unknown)
    ));
}

#[test]
fn initial_schema_guards_history_and_preserves_the_reset_boundary() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!(concat!(env!("OUT_DIR"), "/0001_initial.sql")))
        .unwrap();
    db.execute("INSERT INTO work_items(id,kind,origin_role,title,created_at,updated_at) VALUES(?,'task','member','test','now','now')", [ROOT]).unwrap();
    let count = |kind: &str| {
        db.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type=? AND name NOT LIKE 'sqlite_%'",
            [kind],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(
        (
            count("table"),
            count("view"),
            count("trigger"),
            count("index")
        ),
        (20, 1, 20, 25)
    );
    db.execute_batch("
        INSERT INTO segments(segment_uuid,created_at) VALUES('first','now'),('second','now');
        INSERT INTO segment_paths VALUES(1,1,NULL),(2,2,NULL);
        INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
        VALUES('agt_one','bot',1,'one','{}','now','now'),('agt_two','bot',2,'two','{}','now','now');
        INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
        VALUES('evt_reset',1,1,1,'agt_one','cli','owner','system','context.reset','{\"reason\":\"requested\"}','digest','now');
        UPDATE agents SET context_reset_seq=1 WHERE id='agt_one';
        UPDATE timeline_events SET codec=254,payload_json='{}' WHERE id='evt_reset';
    ").unwrap();
    assert_eq!(
        db.query_row(
            "SELECT context_reset_seq FROM agents WHERE id='agt_one'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    for sql in [
        "DELETE FROM timeline_events",
        "UPDATE timeline_events SET channel='email'",
        "UPDATE timeline_events SET codec=0",
        "UPDATE segments SET base_seq=1",
        "DELETE FROM segment_paths",
        "UPDATE segment_paths SET end_seq=10",
        "DELETE FROM segments",
        "UPDATE work_items SET kind='goal' WHERE kind='task'",
    ] {
        let e = db.execute(sql, []).unwrap_err();
        assert_eq!(
            e.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation),
            "{sql}"
        );
    }
    db.execute(
        "INSERT INTO segments(segment_id,segment_uuid,created_at) VALUES(3,'third','now')",
        [],
    )
    .unwrap();
    let invalid=db.execute("INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at) VALUES('agt_session','session',3,'s','{}','now','now')",[]).unwrap_err();
    assert_eq!(
        invalid.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
}

#[test]
fn migration_matches_its_published_digest() {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(include_bytes!(concat!(
        env!("OUT_DIR"),
        "/0001_initial.sql"
    )));
    assert_eq!(
        format!("{digest:x}"),
        include_str!("../migrations/0001_initial.sha256").trim()
    );
}

#[test]
fn receipts_and_source_keys_stay_with_their_native_binding() {
    let (_dir, _path, _pool, db) = fixture();
    db.execute_batch(include_str!("fixtures/session_history.sql"))
        .unwrap();
    let latest:String=db.query_row("SELECT status FROM physical_sessions WHERE agent_id=? AND provider='a' ORDER BY ordinal DESC LIMIT 1",["agt_01ARZ3NDEKTSV4RRFFQ69G5FAV"],|r|r.get(0)).unwrap();
    assert_eq!(latest, "failed");
    // The fixture supplies the generation- and path-compatible bindings for each input.
    // Run the lookup and conditional append under the same writer transaction.
    let tx = db.unchecked_transaction().unwrap();
    for (binding, previous, seq, expected) in [
        ("psn_1", "psn_1", 4, 1),
        ("psn_2", "psn_1", 5, 0),
        ("psn_3", "psn_3", 6, 1),
    ] {
        let inserted=tx.execute("INSERT INTO timeline_events(id,agent_id,segment_id,stream_seq,batch_end_stream_seq,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at,raw_event_id,physical_session_id)
            SELECT 'evt_' || ?1,agent_id,1,?1,?1,'cli','member','user','message.user','{}','example','now','frame_1',id
            FROM physical_sessions WHERE id=?2 AND NOT EXISTS (
                SELECT 1 FROM timeline_events WHERE physical_session_id IN (?2,?3)
                    AND raw_event_id='frame_1' AND content_sha256='example')", (seq,binding,previous)).unwrap();
        assert_eq!(inserted, expected);
    }
    tx.commit().unwrap();
    for (kind, binding, index, expected) in [
        ("native.confirmed", "psn_1", "idx_timeline_confirmed", 1),
        ("handoff", "psn_2", "idx_timeline_handoffs", 2),
    ] {
        let query = format!(
            "SELECT stream_seq FROM timeline_events WHERE physical_session_id=?1 AND segment_id=?2 AND subagent_key IS NULL AND kind='{kind}' AND seq>?3 AND stream_seq<=?4 ORDER BY stream_seq DESC LIMIT 1"
        );
        let args = (binding, 1, 0, 9);
        assert_eq!(
            db.query_row(&query, args, |r| r.get::<_, i64>(0)).unwrap(),
            expected
        );
        assert!(
            db.query_row(&query, (binding, 2, 0, 9), |r| r.get::<_, i64>(0))
                .is_err()
        );
        let plan: String = db
            .query_row(&format!("EXPLAIN QUERY PLAN {query}"), args, |r| r.get(3))
            .unwrap();
        assert!(plan.contains(index), "{plan}");
    }
}

#[test]
fn a_pinned_reader_releases_checkpoint_debt_and_low_space_stops_writes() {
    let (_dir, path, pool, db) = fixture();
    pool.checkpoint().unwrap();
    db.execute_batch("BEGIN; SELECT title FROM work_items")
        .unwrap();
    pool.attach_task_tree(ROOT.parse().unwrap(), GOAL.parse().unwrap())
        .unwrap();
    let pending = pool.checkpoint().unwrap();
    assert!(pending.pending_pages > 0);
    assert!(pending.wal_bytes > 0);
    db.execute_batch("COMMIT").unwrap();
    assert_eq!(pool.checkpoint().unwrap().pending_pages, 0);
    drop(pool);
    let limited =
        StorePool::open_with_limits(&path, u64::MAX, std::time::Duration::from_secs(60)).unwrap();
    assert!(matches!(
        limited.attach_task_tree(ROOT.parse().unwrap(), GOAL.parse().unwrap()),
        Err(sei_store::sqlite::StoreError::DiskPressure)
    ));
    assert!(limited.wal_status().is_ok());
}

#[test]
fn cancelled_snapshot_leaves_no_destination() {
    let (dir, _, pool, _db) = fixture();
    let path = dir.path().join("cancelled.db");
    let checks = std::cell::Cell::new(0);
    let result = pool.backup_until(
        &path,
        std::time::Instant::now() + std::time::Duration::from_secs(10),
        || {
            checks.set(checks.get() + 1);
            checks.get() > 1
        },
    );
    assert!(matches!(
        result,
        Err(sei_store::sqlite::StoreError::BackupCancelled)
    ));
    assert!(!path.exists());
}

#[test]
fn a_backup_comes_to_its_end_while_somebody_writes_all_the_time() {
    let (dir, _, pool, db) = fixture();
    db.execute_batch(
        "CREATE TABLE filler(b); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000)
         INSERT INTO filler SELECT randomblob(3000) FROM n",
    )
    .unwrap();
    let path = dir.path().join("busy.db");
    let steps = std::cell::Cell::new(0);
    pool.backup_until(
        &path,
        std::time::Instant::now() + std::time::Duration::from_secs(60),
        || {
            // Between any two steps, something else is stored.
            db.execute("UPDATE work_items SET title=title||'x' WHERE id=?", [ROOT])
                .unwrap();
            steps.set(steps.get() + 1);
            steps.get() > 100
        },
    )
    .unwrap();
    assert!(steps.get() > 10);
    let copy = Connection::open(&path).unwrap();
    let title: String = copy
        .query_row("SELECT title FROM work_items WHERE id=?", [ROOT], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(title.len() < 8, "one state, from when it began: {title}");
}

fn kinds(pool: &StorePool) -> Vec<&'static str> {
    pool.problems().iter().map(|p| p.kind).collect()
}

#[test]
fn what_is_wrong_with_the_storage_is_said_and_nothing_unsafe_is_written() {
    let cards = |pool: &StorePool| -> Vec<(String, bool)> {
        let cards = futures_lite::future::block_on(pool.cards(None)).unwrap();
        let of_storage = cards.into_iter().filter(|c| c.kind == "storage");
        of_storage.map(|c| (c.card_id, c.needs_you)).collect()
    };
    let write = |pool: &StorePool| futures_lite::future::block_on(pool.init_space());
    let (_dir, path, pool, db) = fixture();
    assert_eq!((kinds(&pool), cards(&pool)), (vec![], vec![]));
    // SQLite reads only what is valid of it.
    let log = path.join("sei.db-wal");
    let log = fs::OpenOptions::new().write(true).open(log).unwrap();
    let was = log.metadata().unwrap().len();
    log.set_len(513 << 20).unwrap();
    assert_eq!(kinds(&pool), ["log"]);
    log.set_len(was).unwrap();

    // A write that takes long is said, and it still counts.
    let holds = |millis| {
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(millis));
        db.execute_batch("COMMIT").unwrap();
    };
    std::thread::scope(|scope| {
        let one = scope.spawn(|| write(&pool));
        holds(2300);
        one.join().unwrap().unwrap();
    });
    assert_eq!(kinds(&pool), ["slow"]);
    drop(pool);

    // No room: what is there can be read, nothing new is stored, and no backup is made.
    let limits = std::time::Duration::from_secs(60);
    let full = StorePool::open_with_limits(&path, u64::MAX / 2, limits).unwrap();
    assert!(write(&full).is_err());
    assert_eq!(kinds(&full), ["space"]);
    assert_eq!(cards(&full), [("storage:space".into(), true)]);
    assert!(full.back_up_if_due(std::time::Duration::ZERO).is_err());
    assert_eq!(kinds(&full), ["space", "backup"]);
    drop(full);

    // A write that does not end: nobody can say what became of it, so nothing goes on.
    let short = std::time::Duration::from_millis(200);
    let stuck = StorePool::open_with_limits(&path, 0, short).unwrap();
    std::thread::scope(|scope| {
        let one = scope.spawn(|| write(&stuck));
        holds(700);
        one.join().unwrap().unwrap_err();
    });
    assert!(write(&stuck).is_err());
    assert_eq!(kinds(&stuck), ["stopped"]);
    assert_eq!(cards(&stuck), [("storage:stopped".into(), true)]);
    drop(stuck);
    // The write that did not end may take a moment to let go.
    let after = (0..100).find_map(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        StorePool::open(&path).ok()
    });
    let after = after.unwrap();
    write(&after).unwrap();
    assert_eq!(kinds(&after), [] as [&str; 0]);
}

#[test]
fn a_check_finds_a_damaged_file_and_a_damaged_backup() {
    let (_dir, path, pool, db) = fixture();
    let put = |bytes: &[u8]| futures_lite::future::block_on(pool.put(bytes)).unwrap();
    let digest = put(b"an attachment");
    let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    db.execute(
        "INSERT INTO effect_receipts(id,operation_id,action,destination,request_sha256,payload_json,grant_ref,created_at,updated_at)
         VALUES('eff_x','o','post','here',?1,json_object('file',?1),'user','n','n')",
        [&name],
    )
    .unwrap();
    let look = || pool.examine(10).unwrap();
    let seen = look();
    assert_eq!((seen.sound, seen.files, seen.looked_at), (true, 1, 1));
    assert!(seen.damaged.is_empty() && seen.backup.is_none());

    assert!(pool.back_up_if_due(std::time::Duration::ZERO).unwrap());
    assert!(look().backup.unwrap().1);
    let file = path
        .join("blobs")
        .join(&name[..2])
        .join(&name[2..4])
        .join(&name);
    fs::write(&file, "another attachment").unwrap();
    let auto = fs::read_dir(path.join("backups/auto")).unwrap();
    let auto = auto.last().unwrap().unwrap().path();
    fs::OpenOptions::new()
        .write(true)
        .open(auto)
        .unwrap()
        .set_len(8192)
        .unwrap();
    let seen = look();
    assert!(seen.sound && !seen.backup.unwrap().1);
    assert!(seen.damaged[0].ends_with(&name), "{:?}", seen.damaged);
    fs::write(&file, "an attachment").unwrap();
    assert!(look().damaged.is_empty());

    // A file that history names and that is gone. Only some files are read, but all are missed.
    let gone = "0".repeat(64);
    db.execute_batch(
        "INSERT INTO segments(segment_uuid,created_at) VALUES ('root','now');
        INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
        VALUES ('agt_fixture','bot',1,'test','{}','now','now');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO timeline_events(id,agent_id,segment_id,stream_seq,batch_end_stream_seq,channel,
           acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
         VALUES('evt_1','agt_fixture',1,1,1,'cli','owner','user','message.user',
           json_object('output',json_object('blob_sha256',?1)),'fixture','now')",
        [&gone],
    )
    .unwrap();
    let seen = look();
    assert!(seen.damaged[0].ends_with(&gone) && seen.damaged.len() == 1);
    for n in 0..4 {
        let digest = put(&[n]);
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        db.execute(
            "INSERT INTO agent_queue_items(id,agent_id,position,content,created_at,updated_at)
             VALUES(?1,'agt_fixture',1,?2,'now','now')",
            (format!("que_{n}"), &name),
        )
        .unwrap();
    }
    let some = pool.examine(2).unwrap();
    assert!(some.files == 5 && some.looked_at < 3, "{}", some.looked_at);

    // A row that refers to nothing.
    db.execute_batch("UPDATE agent_queue_items SET agent_id='agt_none'")
        .unwrap();
    assert!(!look().sound);
}

#[test]
fn root_and_subagent_inserts_agree_with_the_root_cursor() {
    let (_dir, _path, _pool, db) = fixture();
    db.execute_batch(
        "INSERT INTO segments(segment_uuid,created_at) VALUES ('root','now');
        INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
        VALUES ('agt_fixture','bot',1,'test','{}','now','now');",
    )
    .unwrap();
    let mut accepted_roots = Vec::new();
    let mut seq = 0;
    for channel in ["cli", "email", "subagent"] {
        for key in [None, Some(""), Some("call_a"), Some("call_a/call_b")] {
            seq += 1;
            let id = format!("evt_{seq}");
            let result = db.execute("INSERT INTO timeline_events(id,agent_id,segment_id,stream_seq,batch_end_stream_seq,
                channel,subagent_key,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
                VALUES (?1,'agt_fixture',1,?2,?2,?3,?4,'member','user','message.user','{}','fixture','now')",
                (&id,seq,channel,key));
            match (channel, key) {
                ("subagent", None | Some("")) => assert_check_rejected(result),
                ("subagent", Some(_)) => assert_eq!(result.unwrap(), 1),
                (_, None) => {
                    assert_eq!(result.unwrap(), 1);
                    accepted_roots.push(id);
                }
                (_, Some(_)) => assert_check_rejected(result),
            }
        }
    }
    let mut roots = db.prepare("SELECT id FROM timeline_events WHERE segment_id=1 AND subagent_key IS NULL ORDER BY stream_seq").unwrap();
    let found = roots
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(found, accepted_roots);
}

fn assert_check_rejected(result: rusqlite::Result<usize>) {
    match result.unwrap_err() {
        rusqlite::Error::SqliteFailure(code, Some(message)) => {
            assert_eq!(code.extended_code, rusqlite::ffi::SQLITE_CONSTRAINT_CHECK);
            assert!(message.contains("ck_timeline_subagent_key"), "{message}");
        }
        other => panic!("expected the subagent key constraint, got {other}"),
    }
}

fn populated_run_database() -> (tempfile::TempDir, std::path::PathBuf, Connection) {
    let root = tempfile::tempdir().unwrap();
    let space = root.path().join("space");
    sei_os::fs::home(&space).unwrap();
    let path = space.join("sei.db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!(concat!(env!("OUT_DIR"), "/0001_initial.sql")))
        .unwrap();
    db.execute_batch(include_str!(concat!(
        env!("OUT_DIR"),
        "/0002_run_engine.sql"
    )))
    .unwrap();
    db.execute_batch(include_str!("fixtures/legacy_append.sql"))
        .unwrap();
    db.execute_batch("PRAGMA application_id=0x53454931; PRAGMA user_version=3;")
        .unwrap();
    (root, space, db)
}

#[cfg_attr(windows, ignore = "an older Space is nobody's there")]
#[test]
fn upgrading_a_populated_run_database_installs_seals_and_effect_constraints() {
    let (_root, space, db) = populated_run_database();
    let path = space.join("sei.db");
    drop(db);
    for _ in 0..2 {
        let _store = StorePool::open(&space).unwrap();
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            DATABASE_VERSION
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM session_seals", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM effect_receipts", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
        assert!(db.execute("DELETE FROM timeline_events", []).is_err());
        assert_eq!(
            db.query_row("SELECT payload_json FROM timeline_events", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            r#"{"content_blocks":[],"text":"hello"}"#
        );
    }
}

#[test]
fn a_space_in_recovery_cannot_open_for_service() {
    let (_dir, path, db) = populated_run_database();
    db.execute(
        "INSERT INTO space_state(singleton,space_id,transfer_state,updated_at)
         VALUES(1,'spc_01ARZ3NDEKTSV4RRFFQ69G5FAV','recovering','now')",
        [],
    )
    .unwrap();
    drop(db);
    let before = fs::read(path.join("sei.db")).unwrap();
    assert!(matches!(
        StorePool::open(&path),
        Err(sei_store::sqlite::StoreError::Reconcile)
    ));
    assert_eq!(fs::read(path.join("sei.db")).unwrap(), before);
    let db = Connection::open(path.join("sei.db")).unwrap();
    db.execute_batch("DROP TABLE agent_queue_items").unwrap();
    drop(db);
    assert!(matches!(
        StorePool::open(&path),
        Err(sei_store::sqlite::StoreError::ForeignDatabase)
    ));
}

/// What must survive a change of version: history, queued inputs and answers already given.
fn carried(db: &Connection) -> Vec<String> {
    [
        "SELECT json_array(seq,id,stream_seq,kind,payload_json,content_sha256) FROM timeline_events ORDER BY seq",
        "SELECT json_array(id,agent_id,position,content,created_at) FROM agent_queue_items ORDER BY position",
        "SELECT json_array(kind,caller_key,idempotency_key,payload_sha256,state,response_json) FROM rpc_idempotency_receipts ORDER BY seq",
        "SELECT json_array(id,slug,title,path_version,head_segment_id) FROM agents ORDER BY id",
    ]
    .iter()
    .flat_map(|sql| {
        let mut query = db.prepare(sql).unwrap();
        let rows = query.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<rusqlite::Result<Vec<String>>>().unwrap()
    })
    .collect()
}

#[cfg_attr(windows, ignore = "an older Space is nobody's there")]
#[test]
fn an_upgrade_that_fails_leaves_the_space_and_a_copy_as_they_were() {
    let (root, space, db) = populated_run_database();
    let path = space.join("sei.db");
    let copy = space.join("sei.db.before-upgrade");
    let scratch = root.path().join("scratch");
    fs::create_dir(&scratch).unwrap();
    let version = |path: &std::path::Path| -> i64 {
        let db = Connection::open(path).unwrap();
        db.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };
    // The last row belongs to no agent, which only the end of the upgrade notices.
    db.execute_batch(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO agent_queue_items(id,agent_id,position,content,created_at,updated_at)
           SELECT 'que_kept',id,1,'waits','now','now' FROM agents;
         INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json)
           VALUES('task_submit','owner','k','task.submit','digest','completed','{\"task\":1}');
         INSERT INTO agent_queue_items(id,agent_id,position,content,created_at,updated_at)
           VALUES('que_stray','agt_gone',2,'stray','now','now');",
    )
    .unwrap();
    let rows = carried(&db);
    drop(db);
    let bytes = fs::read(&path).unwrap();

    // The rehearsal finds it without touching the database.
    let foreign = |result| matches!(result, Err(sei_store::sqlite::StoreError::ForeignDatabase));
    assert!(foreign(StorePool::rehearse_upgrade(&space, &scratch)));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
    for _ in 0..2 {
        assert!(foreign(StorePool::open(&space).map(drop)));
        for file in [&path, &copy] {
            assert_eq!(version(file), 3);
            assert_eq!(carried(&Connection::open(file).unwrap()), rows);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    // Whoever gives that upgrade up has them gone, but not as long as they could be all that is left.
    let new = space.join("sei.db.before-upgrade.new");
    fs::write(&new, "cut short").unwrap();
    let whole = fs::read(&path).unwrap();
    fs::write(&path, "no database").unwrap();
    assert!(StorePool::drop_copies(&space).is_err());
    fs::write(&path, "").unwrap();
    let aside = scratch.join("aside");
    for gone in [false, true] {
        if gone {
            fs::rename(&path, &aside).unwrap();
        }
        assert!(StorePool::drop_copies(&space).is_err());
        // Nor does an empty one begin in its place.
        let why = StorePool::open(&space).map(drop).unwrap_err().to_string();
        assert!(why.contains("before-upgrade"), "{why}");
        assert_eq!(path.exists(), !gone);
    }
    fs::rename(&aside, &path).unwrap();
    assert!(copy.exists() && new.exists());
    fs::write(&path, whole).unwrap();
    StorePool::drop_copies(&space).unwrap();
    assert!(!copy.exists() && !new.exists());
    assert_eq!(carried(&Connection::open(&path).unwrap()), rows);

    let db = Connection::open(&path).unwrap();
    db.execute("DELETE FROM agent_queue_items WHERE id='que_stray'", [])
        .unwrap();
    let rows = carried(&db);
    drop(db);
    // Once it works the copy goes, so that nothing erased later lives on in it.
    fs::write(space.join("sei.db.before-upgrade.new"), "cut short").unwrap();
    StorePool::rehearse_upgrade(&space, &scratch).unwrap();
    assert_eq!(version(&path), 3);
    drop(StorePool::open(&space).unwrap());
    assert_eq!(version(&path), DATABASE_VERSION);
    assert_eq!(carried(&Connection::open(&path).unwrap()), rows);
    let left = fs::read_dir(&space).unwrap();
    assert!(
        !left
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .any(|f| f.contains("before-upgrade"))
    );
}

/// What the database itself refuses about Tasks and their runs, whatever code writes to it.
#[test]
fn migration_0002_adds_run_engine_tables_and_work_item_columns_without_touching_0001() {
    let db = Connection::open_in_memory().unwrap();
    let names = |kind: &str| -> Vec<String> {
        db.prepare("SELECT name FROM sqlite_master WHERE type=? AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([kind], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    db.execute_batch(include_str!(concat!(env!("OUT_DIR"), "/0001_initial.sql")))
        .unwrap();
    // A Bot, a Session of it under one Goal, and a Task written before the upgrade.
    db.execute_batch(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO segments(segment_id,segment_uuid,base_seq,created_at) VALUES(1,'a',0,'now'),(2,'b',0,'now');
         INSERT INTO work_items(id,kind,origin_role,title,created_at,updated_at)
           VALUES('wrk_a','goal','owner','A','now','now'),('wrk_old','task','owner','old','now','now');
         INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at) VALUES('agt_b','bot',1,'b','{}','now','now');
         INSERT INTO agents(id,kind,workspace_id,parent_agent_id,goal_id,head_segment_id,title,model_config_json,created_at,updated_at)
           VALUES('agt_s','session','wsp_1','agt_b','wrk_a',2,'s','{}','now','now');
         PRAGMA foreign_keys=ON;",
    )
    .unwrap();
    let (tables, triggers) = (names("table"), names("trigger"));
    db.execute_batch(include_str!(concat!(
        env!("OUT_DIR"),
        "/0002_run_engine.sql"
    )))
    .unwrap();
    let added: Vec<_> = (names("table").into_iter())
        .filter(|name| !tables.contains(name))
        .collect();
    assert_eq!(
        added,
        [
            "coordination_duties",
            "run_attempts",
            "run_pool_places",
            "run_signals",
            "run_steps",
            "runs",
            "work_item_edges"
        ]
    );
    assert_eq!((tables.len(), names("table").len()), (20, 27));
    assert!(triggers.iter().all(|t| names("trigger").contains(t)));
    let old: (String, String, Option<String>, Option<String>, i64) = db
        .query_row(
            "SELECT title,execution_mode,held_by_member_id,estop_at,context_reset_seq FROM work_items WHERE id='wrk_old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(old, ("old".into(), "deliver".into(), None, None, 0));

    let allows = |sql: &str| {
        db.execute_batch(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    };
    let refuses = |sql: &str, says: &str| {
        let e = db.execute_batch(sql).expect_err(sql).to_string();
        assert!(e.contains(says), "{sql}: {e}");
    };
    let task = |id: &str, more: &str, values: &str| {
        format!(
            "INSERT INTO work_items(id,kind,origin_role,title,created_at,updated_at{more}) VALUES('wrk_{id}','task','owner','t','now','now'{values});"
        )
    };
    let run = |id: &str, task: &str, trigger: &str| {
        format!("INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,initiator_member_id,input_sha256,admitted_at)
            VALUES('run_{id}','wrk_{task}',1,'{{}}','{trigger}','m','h','now');")
    };

    // Only a Task that nobody holds and that has no parts gets a run, one at a time.
    let no = "eligible leaf";
    allows(&task(
        "patrol",
        ",goal_id,execution_mode",
        ",'wrk_a','wake_bot'",
    ));
    refuses(&run("1", "a", "k"), no);
    refuses(&run("1", "patrol", "k"), no);
    allows("UPDATE work_items SET held_by_member_id='m' WHERE id='wrk_old'");
    refuses(&run("1", "old", "k"), no);
    allows("UPDATE work_items SET held_by_member_id=NULL WHERE id='wrk_old'");
    allows(&run("1", "old", "k"));
    refuses(&run("2", "old", "other"), "UNIQUE");
    refuses(&task("part", ",parent_id", ",'wrk_old'"), "open run");
    allows("UPDATE runs SET outcome='failed',dispatch_batch_id='d'");
    refuses(&run("2", "old", "k"), "UNIQUE");
    // A failed run may be tried again, but not once its Task was split up.
    allows("UPDATE runs SET outcome=NULL; UPDATE runs SET outcome='failed';");
    allows(&task("part", ",parent_id", ",'wrk_old'"));
    refuses("UPDATE runs SET outcome=NULL", "retry requires");
    refuses(&run("2", "old", "other"), no);
    refuses("UPDATE runs SET task_id='wrk_part'", "immutable");
    refuses("UPDATE runs SET definition_snapshot_json=NULL", "NOT NULL");
    allows(
        "INSERT INTO run_attempts(run_id,attempt_no,generation,reason,started_at) VALUES('run_1',1,1,'first','now')",
    );
    refuses("DELETE FROM run_attempts", "never physically deleted");
    refuses("DELETE FROM runs", "never physically deleted");
    refuses(
        "INSERT INTO run_steps(run_id,step_name,kind,phase) VALUES('run_1','s','merge_train','pending')",
        "CHECK",
    );

    // A patrol stays one, alone under its Goal. The other two modes may change.
    refuses(
        "UPDATE work_items SET execution_mode='deliver' WHERE id='wrk_patrol'",
        "patrol",
    );
    refuses(
        "UPDATE work_items SET execution_mode='wake_bot' WHERE id='wrk_part'",
        "patrol",
    );
    refuses(
        "UPDATE work_items SET bound_agent_id='agt_s' WHERE id='wrk_patrol'",
        "patrol",
    );
    let same = "Session of the same Goal";
    refuses(
        "UPDATE work_items SET bound_agent_id='agt_b' WHERE id='wrk_part'",
        same,
    );
    refuses(
        "UPDATE work_items SET bound_agent_id='agt_s' WHERE id='wrk_part'",
        same,
    );
    allows("UPDATE work_items SET execution_mode='ephemeral_session' WHERE id='wrk_part'");
    allows("UPDATE work_items SET execution_mode='deliver' WHERE id='wrk_part'");

    // Dependencies go in no circle.
    let edge = |a: &str, b: &str| {
        format!(
            "INSERT INTO work_item_edges(task_id,depends_on_id,created_at) VALUES('wrk_{a}','wrk_{b}','now')"
        )
    };
    for id in ["x", "y", "w"] {
        allows(&task(id, "", ""));
    }
    allows(&edge("x", "y"));
    allows(&edge("y", "w"));
    refuses(&edge("w", "x"), "cycle");
    refuses(&edge("x", "patrol"), "wake_bot");
    refuses(
        "DELETE FROM work_items WHERE id='wrk_w'",
        "never physically deleted",
    );

    // A patrol that was escalated still takes the only place.
    let duty = |id: &str, status: &str| {
        format!("INSERT INTO coordination_duties(id,work_item_id,batch_id,duty_kind,lead_agent_id,status,created_at,updated_at)
            VALUES('dty_{id}','wrk_patrol','{id}','patrol','agt_b','{status}','now','now')")
    };
    allows(&duty("1", "escalated"));
    refuses(&duty("2", "watching_batch"), "UNIQUE");
    allows("UPDATE coordination_duties SET status='fulfilled'");
    allows(&duty("2", "watching_batch"));
}

#[test]
fn the_governance_migration_ends_with_34_tables() {
    let db = Connection::open_in_memory().unwrap();
    for sql in [
        include_str!(concat!(env!("OUT_DIR"), "/0001_initial.sql")),
        include_str!(concat!(env!("OUT_DIR"), "/0002_run_engine.sql")),
        include_str!(concat!(env!("OUT_DIR"), "/0003_session_seals.sql")),
        include_str!(concat!(env!("OUT_DIR"), "/0004_governance_ledgers.sql")),
    ] {
        db.execute_batch(sql).unwrap();
    }
    let count =
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'";
    let count: i64 = db.query_row(count, [], |r| r.get(0)).unwrap();
    assert_eq!(count, 34);
}
