//! A delegated Session's stream: Worker batches commit behind the vendor session's fence.
use futures_lite::future::block_on;
use rusqlite::Connection;
use sei_store::{ProjectStore, SessionStore, WorkspaceStore, sqlite::StorePool};
use sei_types::{
    error::ErrorCode,
    event::{EventContent, Outcome},
    id::EventId,
    schema::{ActorKind, CheckoutKind, DiaryChannel, ProjectKind, TrustRole},
    store::{
        DelegatedSession, NewEvent, ProjectRegistration, SessionDelegation, StoreCaller,
        TurnSettlement, WorkspaceCreate,
    },
};
use serde_json::json;
use std::path::Path;

fn open(space: &Path) -> (StorePool, DelegatedSession) {
    let pool = StorePool::open(space).unwrap();
    block_on(pool.init_space()).unwrap();
    let project = block_on(pool.register_project(
        &StoreCaller::Host,
        &ProjectRegistration {
            idempotency_key: "p".into(),
            canonical_key: "git:h/a/demo".into(),
            kind: ProjectKind::Git,
            title: "Demo".into(),
            root_path: "/work/demo".into(),
        },
    ))
    .unwrap();
    let workspace = block_on(pool.create_workspace(
        &StoreCaller::Host,
        &WorkspaceCreate {
            idempotency_key: "w".into(),
            project_id: project.project_id,
            title: "w".into(),
            kind: CheckoutKind::LocalCheckout,
            root_path: "/work/demo".into(),
            branch: None,
            base_ref: None,
            managed: false,
            repos: None,
        },
    ))
    .unwrap();
    let session = block_on(pool.delegate_session(
        &StoreCaller::Host,
        &SessionDelegation {
            idempotency_key: "s".into(),
            workspace_id: workspace.workspace_id,
            title: "t".into(),
            provider: "codex".into(),
            prompt: "fix the build".into(),
            verify: None,
        },
    ))
    .unwrap();
    (pool, session)
}

fn message(session: &DelegatedSession, id: &str, text: &str) -> NewEvent {
    NewEvent {
        id: id.parse().unwrap(),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: Some("u1".into()),
        causation_event_id: None,
        trace_id: None,
        physical_session_id: Some(session.physical_session_id),
        raw_event_id: Some(format!("{id}#message")),
        actor_kind: ActorKind::Agent,
        is_state_block: false,
        content: serde_json::from_value::<EventContent>(json!({
            "kind": "message.assistant",
            "payload_json": { "text": text, "content_blocks": [{ "type": "text", "text": text }],
                              "producer": { "provider": null, "api": null, "model": null } },
        }))
        .unwrap(),
        occurred_at: "2026-12-21T20:00:00Z".into(),
    }
}

const E1: &str = "evt_01KD0000000000000000000001";
const E2: &str = "evt_01KD0000000000000000000002";
const E3: &str = "evt_01KD0000000000000000000003";

#[test]
fn event_batch_commit_rejects_stale_expected_end_seq_and_old_fencing_token() {
    let dir = tempfile::tempdir().unwrap();
    let space = dir.path().join("space");
    let (pool, session) = open(&space);
    let fence = session.physical_session_id;
    let head = block_on(pool.stream_head(session.session_id)).unwrap();
    // The turn's prompt was committed when it was accepted.
    assert_eq!(head.stream_seq, 1);
    let batch = || vec![message(&session, E1, "one"), message(&session, E2, "two")];

    let first = block_on(pool.append_turn(fence, head, batch())).unwrap();
    // The acknowledgement was lost; the Worker sends the same batch again and gets the same
    // receipt, with nothing appended twice.
    let again = block_on(pool.append_turn(fence, head, batch())).unwrap();
    assert_eq!(first.appended, again.appended);
    let mut moved = head;
    moved.stream_seq = 3;
    assert_eq!(
        block_on(pool.stream_head(session.session_id))
            .unwrap()
            .stream_seq,
        3
    );
    // The same IDs with other content are a different batch.
    let forged = vec![
        message(&session, E1, "one"),
        message(&session, E2, "changed"),
    ];
    let err = block_on(pool.append_turn(fence, head, forged)).unwrap_err();
    assert_eq!(err.code, ErrorCode::ConflictIdempotency);
    // A new batch at an old end is refused whole.
    let err =
        block_on(pool.append_turn(fence, head, vec![message(&session, E3, "late")])).unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);

    // The head goes A -> B -> A: same segment and end, a newer path version.
    drop(pool);
    {
        let db = Connection::open(space.join("sei.db")).unwrap();
        let other: i64 = db
            .query_row(
                "INSERT INTO segments(segment_uuid,created_at) VALUES('b',strftime('%Y-%m-%dT%H:%M:%fZ','now')) RETURNING segment_id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.execute("INSERT INTO segment_paths VALUES(?1,?1,NULL)", [other])
            .unwrap();
        let switch = "UPDATE agents SET head_segment_id=?, path_version=path_version+1 WHERE id=?";
        db.execute(switch, (other, session.session_id.to_string()))
            .unwrap();
        db.execute(
            switch,
            (head.head_segment_id, session.session_id.to_string()),
        )
        .unwrap();
    }
    let pool = StorePool::open(&space).unwrap();
    let err =
        block_on(pool.append_turn(fence, moved, vec![message(&session, E3, "late")])).unwrap_err();
    assert_eq!(
        err.code,
        ErrorCode::Conflict,
        "the old path version is stale"
    );
    let current = block_on(pool.stream_head(session.session_id)).unwrap();
    assert_eq!(
        (current.path_version, current.stream_seq),
        (moved.path_version + 2, 3)
    );

    // Settling the turn closes the fence: the old Worker's next batch is refused and it stops.
    let settled = TurnSettlement {
        outcome: Outcome::Cancelled,
        reason: "test".into(),
        native_thread_id: Some("t1".into()),
        turn_id: Some("u1".into()),
        verification: None,
    };
    block_on(pool.finish_session(&session, settled.clone())).unwrap();
    let after = block_on(pool.stream_head(session.session_id)).unwrap();
    assert_eq!(after.stream_seq, 4, "the settlement is one host fact");
    let err =
        block_on(pool.append_turn(fence, after, vec![message(&session, E3, "late")])).unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(
        err.message.contains("no longer holds the write"),
        "{}",
        err.message
    );
    // A turn settles once.
    assert!(block_on(pool.finish_session(&session, settled)).is_err());
    // A retransmit of a committed batch after the fence closed is refused too: the old
    // Worker must stop, not be told it may continue.
    assert!(block_on(pool.append_turn(fence, head, batch())).is_err());
    let _: EventId = E1.parse().unwrap();
}

#[test]
fn a_turn_left_running_by_a_stopped_daemon_is_settled_as_lost_once() {
    let dir = tempfile::tempdir().unwrap();
    let space = dir.path().join("space");
    let (pool, session) = open(&space);
    let head = block_on(pool.stream_head(session.session_id)).unwrap();
    block_on(pool.append_turn(
        session.physical_session_id,
        head,
        vec![message(&session, E1, "partial")],
    ))
    .unwrap();
    drop(pool);
    let pool = StorePool::open(&space).unwrap();
    assert_eq!(
        block_on(pool.reconcile_sessions()).unwrap(),
        vec![session.session_id]
    );
    assert!(
        block_on(pool.reconcile_sessions()).unwrap().is_empty(),
        "settled once"
    );
    drop(pool);
    let db = Connection::open(space.join("sei.db")).unwrap();
    let (status, physical): (String, String) = db
        .query_row(
            "SELECT a.status,p.status FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id WHERE a.id=?",
            [session.session_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((status.as_str(), physical.as_str()), ("error", "failed"));
    let (kind, payload): (String, String) = db
        .query_row(
            "SELECT kind,payload_json FROM timeline_events WHERE agent_id=? ORDER BY stream_seq DESC LIMIT 1",
            [session.session_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(kind, "execution.observed");
    assert_eq!(
        (payload["phase"].as_str(), payload["outcome"].as_str()),
        (Some("observation_lost"), Some("unknown"))
    );
    // The committed partial output stays.
    let kept: i64 = db
        .query_row(
            "SELECT count(*) FROM timeline_events WHERE id=?",
            [E1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
}
