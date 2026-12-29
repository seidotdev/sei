//! A Space is served only to who it belongs to.
use futures_lite::future::block_on;
use rusqlite::Connection;
use sei_store::sqlite::{DATABASE_VERSION, StoreError, StorePool};
use sei_types::store::ProjectStore;
use std::path::Path;

const SOMEBODY: &str = "S-1-5-21-1-2-3-1001";

fn made(home: &Path) {
    let pool = StorePool::open(home).unwrap();
    block_on(pool.init_space()).unwrap();
}

fn database(home: &Path) -> Connection {
    Connection::open(home.join("sei.db")).unwrap()
}

fn kept(home: &Path) -> Option<String> {
    let sql = "SELECT local_owner FROM space_state";
    database(home).query_row(sql, [], |r| r.get(0)).unwrap()
}

fn is_refused(home: &Path) {
    assert!(matches!(
        StorePool::inspect(home),
        Err(StoreError::NotYours)
    ));
    assert!(matches!(StorePool::open(home), Err(StoreError::NotYours)));
}

#[test]
fn a_space_of_somebody_else_is_refused_and_stays_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    made(&home);
    let ours = kept(&home);
    #[cfg(unix)]
    assert_eq!(ours, None);
    #[cfg(windows)]
    assert_eq!(ours, Some(sei_os::user().unwrap()));
    made(&home);
    assert_eq!(kept(&home), ours);

    let change = "UPDATE space_state SET local_owner=?";
    database(&home).execute(change, [SOMEBODY]).unwrap();
    is_refused(&home);
    assert_eq!(kept(&home).as_deref(), Some(SOMEBODY));

    let nobody = None::<String>;
    database(&home).execute(change, [nobody]).unwrap();
    #[cfg(windows)]
    {
        is_refused(&home);
        assert_eq!(kept(&home), None);
    }
    #[cfg(unix)]
    made(&home);
}

/// One from before Spaces kept it comes from Linux or macOS, so only there it goes on.
#[test]
fn an_older_space_is_nobodys_on_windows_and_is_not_upgraded_there() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    made(&home);
    let db = database(&home);
    db.execute_batch("ALTER TABLE space_state DROP COLUMN local_owner; PRAGMA user_version=36;")
        .unwrap();
    drop(db);
    #[cfg(windows)]
    is_refused(&home);
    #[cfg(unix)]
    {
        made(&home);
        assert_eq!(kept(&home), None);
    }
    let version = database(&home)
        .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
        .unwrap();
    assert_eq!(version, if cfg!(unix) { DATABASE_VERSION } else { 36 });
}
