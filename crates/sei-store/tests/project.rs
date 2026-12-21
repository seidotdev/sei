use futures_lite::future::block_on;
use sei_store::{ProjectStore, sqlite::StorePool};
use sei_types::{
    error::ErrorCode,
    schema::ProjectKind,
    store::{ProjectRegistration, StoreCaller},
};

fn request(key: &str, canonical_key: &str, title: &str) -> ProjectRegistration {
    ProjectRegistration {
        idempotency_key: key.into(),
        canonical_key: canonical_key.into(),
        kind: ProjectKind::Git,
        title: title.into(),
        root_path: "/work/demo".into(),
    }
}

#[test]
fn write_rpc_idempotency_survives_daemon_restart_and_rejects_mismatched_params() {
    let dir = tempfile::tempdir().unwrap();
    let space = dir.path().join("space");
    let first = {
        let pool = StorePool::open(&space).unwrap();
        let init = block_on(pool.init_space()).unwrap();
        assert_eq!(
            block_on(pool.init_space()).unwrap(),
            init,
            "@sei is created once"
        );
        block_on(pool.register_project(&StoreCaller::Host, &request("k1", "git:h/a/demo", "Demo")))
            .unwrap()
    };
    // A new writer after a restart replays the receipt instead of registering again.
    let pool = StorePool::open(&space).unwrap();
    let again =
        block_on(pool.register_project(&StoreCaller::Host, &request("k1", "git:h/a/demo", "Demo")))
            .unwrap();
    assert_eq!(again, first);
    let mismatched = block_on(
        pool.register_project(&StoreCaller::Host, &request("k1", "git:h/a/demo", "Other")),
    )
    .unwrap_err();
    assert_eq!(mismatched.code, ErrorCode::ConflictIdempotency);
    let twice =
        block_on(pool.register_project(&StoreCaller::Host, &request("k2", "git:h/a/demo", "Demo")))
            .unwrap_err();
    assert_eq!(twice.code, ErrorCode::Conflict);
    assert!(twice.message.contains(&first.project_id.to_string()));

    // Each project has exactly one idle coordinator. Its handle avoids `@sei` and taken slugs.
    let sei =
        block_on(pool.register_project(&StoreCaller::Host, &request("k3", "git:h/a/sei", "Sei")))
            .unwrap();
    let demo2 =
        block_on(pool.register_project(&StoreCaller::Host, &request("k4", "git:h/b/demo", "demo")))
            .unwrap();
    assert_eq!(
        (
            first.coordinator_slug.as_str(),
            sei.coordinator_slug.as_str(),
            demo2.coordinator_slug.as_str()
        ),
        ("demo", "sei-coord", "demo-coord")
    );
    drop(pool);
    let db = rusqlite::Connection::open(space.join("sei.db")).unwrap();
    let rows: Vec<(String, String, Option<String>, String)> = db
        .prepare("SELECT coalesce(project_id,''),bot_role,active_physical_session_id,status FROM agents ORDER BY rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter().filter(|r| r.1 == "space_coordinator").count(),
        1
    );
    assert!(rows.iter().all(|r| r.2.is_none() && r.3 == "idle"));
}
