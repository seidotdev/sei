use futures_lite::future::block_on;
use rusqlite::Connection;
use sei_store::{ControlStore, sqlite::StorePool};
use sei_types::{
    event::{EventContent, Message},
    id::{AgentId, EventId},
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{ExpectedHead, NewEvent, StorageWrite},
    transcript::Sourced,
};

const A: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const B: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAW";

fn setup() -> (tempfile::TempDir, StorePool, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    let pool = StorePool::open(&home).unwrap();
    let db = Connection::open(home.join("sei.db")).unwrap();
    db.execute_batch(
        include_str!("fixtures/session_history.sql")
            .split("INSERT INTO physical_sessions")
            .next()
            .unwrap(),
    )
    .unwrap();
    (dir, pool, db)
}
fn head(agent: &str, segment: i64, seq: i64) -> ExpectedHead {
    ExpectedHead {
        agent_id: agent.parse::<AgentId>().unwrap(),
        head_segment_id: segment,
        path_version: 0,
        stream_seq: seq,
    }
}
fn event(n: usize) -> NewEvent {
    NewEvent {
        id: format!("evt_{n:026}").parse::<EventId>().unwrap(),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: None,
        causation_event_id: None,
        trace_id: None,
        physical_session_id: None,
        raw_event_id: None,
        actor_kind: ActorKind::User,
        is_state_block: false,
        content: EventContent::User(Sourced {
            provenance: None,
            content: Message {
                text: "hello".into(),
                content_blocks: vec![],
            },
        }),
        occurred_at: "2026-12-21T00:00:00Z".into(),
    }
}
fn append(expected: ExpectedHead, ids: &[usize]) -> StorageWrite {
    StorageWrite::Append {
        expected,
        events: ids.iter().copied().map(event).collect(),
    }
}

#[test]
fn ordered_receipts_observe_committed_rows_and_isolate_failed_batches() {
    let (_dir, pool, mut db) = setup();
    let mut results = Vec::new();
    block_on(pool.commit(
        vec![
            vec![append(head(A, 1, 0), &[1, 2])],
            vec![append(head(A, 1, 2), &[3, 3])],
            vec![append(head(B, 2, 0), &[4])],
        ],
        |index, result| {
            // BEGIN IMMEDIATE also checks that the writer has released its lock.
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let rows: i64 = tx
                .query_row("SELECT COUNT(*) FROM timeline_events", [], |r| r.get(0))
                .unwrap();
            tx.rollback().unwrap();
            results.push((index, result.err().map(|e| e.code), rows));
        },
    ))
    .unwrap();
    assert_eq!(
        results,
        [
            (0, None, 2),
            (1, Some(sei_types::error::ErrorCode::Conflict), 2),
            (2, None, 3)
        ]
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM timeline_events WHERE segment_id=1 AND batch_end_stream_seq=2",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
}

#[test]
fn fork_and_paging_freeze_whole_batches_without_copying_events() {
    use sei_store::TimelineStore;
    use sei_types::schema::ReadEvent;
    use std::num::NonZeroU32;
    let (_dir, pool, db) = setup();
    let put = |write| {
        let mut outcome = None;
        block_on(pool.commit(vec![vec![write]], |_, result| outcome = Some(result))).unwrap();
        outcome.unwrap()
    };
    put(append(head(A, 1, 0), &[1, 2])).unwrap();
    let child = B.parse().unwrap();
    let fork = |cut| StorageWrite::Fork {
        expected: head(A, 1, 2),
        child_id: child,
        through_stream_seq: cut,
    };
    assert!(put(fork(1)).is_err());
    put(fork(2)).unwrap();
    let path = block_on(pool.segments(child)).unwrap();
    assert_eq!(path.len(), 2);
    put(append(head(A, 1, 2), &[3])).unwrap();
    let n = NonZeroU32::MIN;
    let page = block_on(pool.read_page(child, &path[0], 0, n)).unwrap();
    assert_eq!(page.len(), 2);
    assert!(
        matches!(&page[1],ReadEvent::Current(e) if e.agent_id.to_string()==A && e.stream_seq==2)
    );
    assert!(block_on(pool.read_page(child, &path[0], 1, n)).is_err());
    assert!(
        block_on(pool.read_page(child, &path[0], 2, n))
            .unwrap()
            .is_empty()
    );
    // A second fork inherits B's fixed prefix of A and one event from B.
    let grandchild = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    db.execute_batch(
        "INSERT INTO segments(segment_uuid,created_at) VALUES('grandchild','now');
        INSERT INTO segment_paths VALUES(last_insert_rowid(),last_insert_rowid(),NULL);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
        VALUES(?,'bot',last_insert_rowid(),'grandchild','{}','now','now')",
        [grandchild],
    )
    .unwrap();
    let child_segment = path[1].bounds.segment_id as i64;
    let at_child = |seq| ExpectedHead {
        path_version: 1,
        ..head(B, child_segment, seq)
    };
    put(append(at_child(0), &[4])).unwrap();
    put(StorageWrite::Fork {
        expected: at_child(1),
        child_id: grandchild.parse().unwrap(),
        through_stream_seq: 1,
    })
    .unwrap();
    put(append(at_child(1), &[5])).unwrap();
    let grandchild = grandchild.parse().unwrap();
    let fixed = block_on(pool.segments(grandchild)).unwrap();
    assert_eq!(fixed.len(), 3);
    let mut inherited = Vec::new();
    for segment in &fixed {
        let page = block_on(pool.read_page(grandchild, segment, 0, n)).unwrap();
        for row in page {
            let ReadEvent::Current(e) = row else {
                panic!("expected a current envelope")
            };
            inherited.push(e.id);
        }
    }
    assert_eq!(inherited, [event(1).id, event(2).id, event(4).id]);
    assert_eq!(
        db.query_row("SELECT count(*) FROM timeline_events", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        5
    );
    // Even a switch back to the same head invalidates the old read point.
    for next in [2, fixed[2].bounds.segment_id as i64] {
        db.execute(
            "UPDATE agents SET head_segment_id=?,path_version=path_version+1 WHERE id=?",
            (next, grandchild.to_string()),
        )
        .unwrap();
    }
    assert!(block_on(pool.read_page(grandchild, &fixed[0], 0, n)).is_err());
}

#[test]
fn replay_after_erasure_returns_original_receipt_and_rejects_changed_content() {
    let (_dir, pool, db) = setup();
    let submit = |op| {
        let mut result = None;
        block_on(pool.commit(vec![vec![op]], |_, r| result = Some(r))).unwrap();
        result.unwrap()
    };
    let receipt = submit(append(head(A, 1, 0), &[1])).unwrap();
    db.execute("UPDATE timeline_events SET codec=254,payload_json='{}'", [])
        .unwrap();
    assert_eq!(
        submit(append(head(A, 1, 0), &[1])).unwrap().appended,
        receipt.appended
    );
    let mut changed = event(1);
    changed.trace_id = Some("different".into());
    let error = submit(StorageWrite::Append {
        expected: head(A, 1, 0),
        events: vec![changed],
    })
    .unwrap_err();
    assert_eq!(error.code, sei_types::error::ErrorCode::ConflictIdempotency);
    assert_eq!(
        db.query_row("SELECT payload_json FROM timeline_events", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "{}"
    );
}

#[test]
fn concurrent_agents_commit_without_busy_errors_or_sequence_gaps() {
    use sei_store::TimelineStore;
    use std::num::NonZeroU32;
    let (_dir, pool, db) = setup();
    let agents: Vec<_> = (0..8).map(|i| format!("agt_{i:026}")).collect();
    for (i, agent) in agents.iter().enumerate() {
        let segment = i as i64 + 3;
        db.execute(
            "INSERT INTO segments(segment_uuid,created_at) VALUES(?,'now')",
            [agent],
        )
        .unwrap();
        db.execute(
            "INSERT INTO segment_paths VALUES(?,?,NULL)",
            (segment, segment),
        )
        .unwrap();
        db.execute("INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at) VALUES(?,'bot',?,'test','{}','now','now')",(agent,segment)).unwrap();
    }
    let gate = std::sync::Barrier::new(12);
    std::thread::scope(|scope| {
        for (i, agent) in agents.iter().enumerate() {
            let (pool, gate) = (&pool, &gate);
            scope.spawn(move || {
                gate.wait();
                for n in 0..50 {
                    let op = append(head(agent, i as i64 + 3, n), &[i * 50 + n as usize]);
                    block_on(pool.commit(vec![vec![op]], |_, result| {
                        result.unwrap();
                    }))
                    .unwrap();
                }
            });
        }
        for name in &agents[..4] {
            let (pool, gate) = (&pool, &gate);
            scope.spawn(move || {
                gate.wait();
                let agent = name.parse().unwrap();
                for _ in 0..30 {
                    let path = block_on(pool.segments(agent)).unwrap();
                    block_on(pool.read_page(agent, &path[0], 0, NonZeroU32::MIN)).unwrap();
                }
            });
        }
    });
    assert_eq!(
        db.query_row(
            "SELECT count(*),min(seq),max(seq) FROM timeline_events",
            [],
            |r| Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?
            ))
        )
        .unwrap(),
        (400, 1, 400)
    );
}

#[test]
fn device_pairing_conflicts_and_revocation_isolates_the_lost_device() {
    use sei_types::error::ErrorCode;
    use sei_types::schema::{
        DeviceKind, DeviceRole, PairedDevice, PairingMethod, RevocationReason,
    };
    let (_dir, pool, db) = setup();
    let host = "hst_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    db.execute(
        "INSERT INTO hosts(id,name,kind,created_at) VALUES(?,'local','local','now')",
        [host],
    )
    .unwrap();
    let device = |id: &str, key: &str| PairedDevice {
        id: id.parse().unwrap(),
        host_id: host.parse().unwrap(),
        member_id: "owner".into(),
        label: "laptop".into(),
        device_kind: DeviceKind::Desktop,
        noise_public_key: key.into(),
        signing_public_key: None,
        role: DeviceRole::Owner,
        scopes_json: None,
        paired_via: PairingMethod::LocalApproval,
        last_transport: None,
        last_seen_at: None,
        created_at: "2026-12-21T00:00:00Z".into(),
        revoked_at: None,
        revoked_reason: None,
    };
    let submit = |op| {
        let mut outcome = None;
        block_on(pool.commit(vec![vec![op]], |_, r| outcome = Some(r))).unwrap();
        outcome.unwrap()
    };
    let a = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let b = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    submit(StorageWrite::PairDevice(device(a, "key-a"))).unwrap();
    assert_eq!(
        submit(StorageWrite::PairDevice(device(b, "key-a")))
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    submit(StorageWrite::PairDevice(device(b, "key-b"))).unwrap();
    for (i, device) in [(1, a), (2, b)] {
        db.execute("INSERT INTO agent_queue_items(id,agent_id,position,origin_device_id,content,created_at,updated_at)
            VALUES(?,?,?,?,'pending input','now','now')", (format!("que_{i}"), A, i, device)).unwrap();
    }
    submit(StorageWrite::RevokeDevice {
        device_id: a.parse().unwrap(),
        reason: RevocationReason::LostDevice,
    })
    .unwrap();
    let mut q = db
        .prepare(
            "SELECT d.revoked_at IS NOT NULL,q.status FROM paired_devices d
        JOIN agent_queue_items q ON q.origin_device_id=d.id ORDER BY q.position",
        )
        .unwrap();
    let rows = q
        .query_map([], |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        [(true, "paused".to_string()), (false, "pending".to_string())]
    );
}

#[test]
fn stalled_writer_reports_the_first_uncertain_batch_without_issuing_receipts() {
    use sei_types::error::ErrorCode;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let pool = StorePool::open_with_limits(&dir.path().join("space"), 0, Duration::from_millis(25))
        .unwrap();
    let db = Connection::open(dir.path().join("space/sei.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut receipts = Vec::new();
    let err = block_on(pool.commit(
        vec![
            vec![append(head(A, 1, 0), &[1])],
            vec![append(head(B, 2, 0), &[2])],
        ],
        |index, _| receipts.push(index),
    ))
    .unwrap_err();
    db.execute_batch("ROLLBACK").unwrap();
    assert_eq!(err.code, ErrorCode::StorageOutcomeUnknown);
    assert!(receipts.is_empty());
    assert_eq!(err.details.unwrap()["uncertain_batch"], 0);
}

#[test]
fn checkout_reference_count_excludes_archived_workspaces_and_keeps_history() {
    let (_dir, pool, db) = setup();
    let checkout = "chk_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let w1 = "wks_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let w2 = "wks_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    db.execute_batch(
        "INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_local','local','local','now');
        INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at)
        VALUES('prj_one','one','git','project','now','now');
        INSERT INTO project_hosts(id,project_id,host_id,root_path,updated_at)
        VALUES('phs_one','prj_one','hst_local','/repo','now');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO checkouts(id,project_host_id,kind,root_path,created_at)
        VALUES(?,'phs_one','local_checkout','/repo','now')",
        [checkout],
    )
    .unwrap();
    for w in [w1, w2] {
        db.execute(
            "INSERT INTO workspaces(id,project_id,host_id,checkout_id,title,created_at,updated_at)
            VALUES(?,'prj_one','hst_local',?,'workspace','now','now')",
            (w, checkout),
        )
        .unwrap();
    }
    db.execute("UPDATE agents SET workspace_id=? WHERE id=?", (w1, A))
        .unwrap();
    let submit = |op| {
        block_on(pool.commit(vec![vec![op]], |_, r| {
            r.unwrap();
        }))
        .unwrap()
    };
    submit(append(head(A, 1, 0), &[1]));
    let count = || block_on(pool.checkout_active_refs(checkout.parse().unwrap())).unwrap();
    assert_eq!(count(), 2);
    for (w, expected) in [(w1, 1), (w2, 0)] {
        submit(StorageWrite::ArchiveWorkspace {
            workspace_id: w.parse().unwrap(),
        });
        assert_eq!(count(), expected);
    }
    assert!(
        pool.read_event(A.parse().unwrap(), event(1).id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn fork_rejects_a_gap_even_when_the_cut_is_a_complete_batch() {
    let (_dir, pool, db) = setup();
    // Simulate a hot history that lost its first event before there is a registered seal.
    db.execute(
        "INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,
        channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
        VALUES(?,1,2,2,?,'cli','owner','user','message.user','{}','missing-prefix','now')",
        (event(2).id.to_string(), A),
    )
    .unwrap();
    let fork = StorageWrite::Fork {
        expected: head(A, 1, 2),
        child_id: B.parse().unwrap(),
        through_stream_seq: 2,
    };
    let mut result = None;
    block_on(pool.commit(vec![vec![fork]], |_, r| result = Some(r))).unwrap();
    assert!(result.unwrap().is_err());
    assert_eq!(
        db.query_row("SELECT head_segment_id FROM agents WHERE id=?", [B], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap(),
        2
    );
}
