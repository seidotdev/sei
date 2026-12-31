#[path = "fixtures/seal.rs"]
mod seal;
use futures_lite::future::block_on;
use rusqlite::Connection;
use seal::{create_delegated_session, register_pack};
use sei_store::{
    ControlStore,
    sqlite::{DATABASE_VERSION, StorePool},
};
use sei_types::{
    event::{EventContent, Message},
    id::{AgentId, EventId},
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{ExpectedHead, NewEvent, StorageWrite},
    transcript::Sourced,
};

/// Write a file as Sei does, for this user alone also where the test runs elevated on Windows.
fn put_file(at: &std::path::Path, bytes: impl AsRef<[u8]>) {
    let _ = std::fs::remove_file(at);
    let mut file = sei_os::fs::create(at).unwrap();
    std::io::Write::write_all(&mut file, bytes.as_ref()).unwrap();
}

/// What a Space keeps of who made it.
fn whose() -> Option<String> {
    cfg!(windows).then(|| sei_os::user().unwrap())
}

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

fn fork_batch(write: StorageWrite, op: usize) -> Vec<StorageWrite> {
    let StorageWrite::Fork { expected, .. } = &write else {
        return vec![write];
    };
    vec![
        StorageWrite::Request(sei_types::store::HostOperation {
            id: event(op).id,
            method: "agent.fork".into(),
            expected: *expected,
            kind: sei_types::store::OperationKind::BranchCreated,
            channel: DiaryChannel::Cli,
            occurred_at: "2026-12-21T00:01:00Z".into(),
        }),
        write,
    ]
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
        from_segment_id: None,
        through_stream_seq: cut,
    };
    assert!(submit(&pool, fork_batch(fork(1), 101)).is_err());
    submit(&pool, fork_batch(fork(2), 102)).unwrap();
    let path = block_on(pool.segments(child)).unwrap();
    assert_eq!(path.len(), 2);
    put(append(head(A, 1, 3), &[3])).unwrap();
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
    submit(
        &pool,
        fork_batch(
            StorageWrite::Fork {
                expected: at_child(1),
                child_id: grandchild.parse().unwrap(),
                from_segment_id: None,
                through_stream_seq: 1,
            },
            103,
        ),
    )
    .unwrap();
    put(append(at_child(2), &[5])).unwrap();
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
        7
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

fn submit(
    pool: &StorePool,
    batch: Vec<StorageWrite>,
) -> sei_types::store::StoreResult<sei_types::store::CommitReceipt> {
    let mut outcome = None;
    block_on(pool.commit(vec![batch], |_, r| outcome = Some(r)))?;
    outcome.unwrap()
}

#[test]
fn complete_erased_batch_can_be_proved_after_cache_expiry_and_restart() {
    let (dir, pool, db) = setup();
    let batch = || vec![append(head(A, 1, 0), &[10, 11])];
    let original = submit(&pool, batch()).unwrap();
    db.execute(
        "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE id=?",
        [event(10).id.to_string()],
    )
    .unwrap();
    db.execute(
        "UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01',response_json='{}'",
        [],
    )
    .unwrap();
    drop(pool);
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    for clean in [false, true] {
        if clean {
            db.execute("DELETE FROM rpc_idempotency_receipts", [])
                .unwrap();
        }
        assert_eq!(submit(&pool, batch()).unwrap().appended, original.appended);
        for partial in [append(head(A, 1, 0), &[10]), append(head(A, 1, 1), &[11])] {
            assert!(submit(&pool, vec![partial]).is_err());
        }
        let mut changed = event(10);
        changed.raw_event_id = Some("changed".into());
        assert!(
            submit(
                &pool,
                vec![StorageWrite::Append {
                    expected: head(A, 1, 0),
                    events: vec![changed, event(11)]
                }]
            )
            .is_err()
        );
        let mut changed = event(10);
        changed.content = EventContent::User(Sourced {
            provenance: None,
            content: Message {
                text: "different".into(),
                content_blocks: vec![],
            },
        });
        assert!(
            submit(
                &pool,
                vec![StorageWrite::Append {
                    expected: head(A, 1, 0),
                    events: vec![changed, event(11)]
                }]
            )
            .is_err()
        );
    }
    assert_eq!(
        db.query_row(
            "SELECT payload_json FROM timeline_events WHERE codec=254",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "{}"
    );
    db.execute("UPDATE agents SET deleted_at='now' WHERE id=?", [A])
        .unwrap();
    assert!(submit(&pool, batch()).is_err());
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
        endpoint_id: key.into(),
        signing_public_key: None,
        role: DeviceRole::Owner,
        scopes_json: vec![],
        paired_via: PairingMethod::LocalApproval,
        last_seen_at: None,
        created_at: "2026-12-21T00:00:00Z".into(),
        revoked_at: None,
        revoked_reason: None,
        delegated_by: None,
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
        from_segment_id: None,
        through_stream_seq: 2,
    };
    let mut result = None;
    block_on(pool.commit(vec![fork_batch(fork, 101)], |_, r| result = Some(r))).unwrap();
    assert!(result.unwrap().is_err());
    assert_eq!(
        db.query_row("SELECT head_segment_id FROM agents WHERE id=?", [B], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap(),
        2
    );
}

#[test]
fn mixed_fork_replay_uses_the_original_result_and_current_authority() {
    use sei_types::{
        error::ErrorCode,
        store::{HostOperation, OperationKind, StoreCaller},
    };
    let (dir, pool, db) = setup();
    let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let space = "spc_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let host = "hst_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    db.execute(
        "INSERT INTO hosts(id,name,kind,created_at) VALUES(?,'local','local','now')",
        [host],
    )
    .unwrap();
    db.execute(
        "INSERT INTO space_state(singleton,space_id,updated_at) VALUES(1,?,'now')",
        [space],
    )
    .unwrap();
    db.execute("UPDATE space_state SET local_owner=?", [whose()])
        .unwrap();
    let grants = serde_json::json!([
        {"permission":"workspace.write", "target":{"agent":A}},
        {"permission":"workspace.write", "target":{"agent":B}},
        {"permission":"gate.approve", "target":{"agent":A}}
    ]);
    let paired = serde_json::from_value(serde_json::json!({
        "id":device,"host_id":host,"member_id":"owner","label":"phone","device_kind":"ios",
        "endpoint_id":"key","role":"owner","scopes_json":grants,
        "paired_via":"local_approval","created_at":"now"
    }))
    .unwrap();
    submit(&pool, vec![StorageWrite::PairDevice(paired)]).unwrap();
    let gate = "gat_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    db.execute(
        "INSERT INTO gates(id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
        VALUES(?,?,'question','owner','Question','{}','now')",
        (gate, A),
    )
    .unwrap();
    submit(&pool, vec![append(head(A, 1, 0), &[1])]).unwrap();
    let batch = |answer, cut| {
        vec![
            StorageWrite::Request(HostOperation {
                id: event(100).id,
                method: "agent.fork".into(),
                expected: head(A, 1, 1),
                kind: OperationKind::BranchCreated,
                channel: DiaryChannel::Cli,
                occurred_at: "2026-12-21T00:01:00Z".into(),
            }),
            StorageWrite::ResolveGate {
                gate_id: gate.parse().unwrap(),
                expected: sei_types::schema::GateStatus::Pending,
                status: sei_types::schema::GateStatus::Approved,
                resolution: serde_json::json!({"answer":answer}),
            },
            StorageWrite::Fork {
                expected: head(A, 1, 1),
                child_id: B.parse().unwrap(),
                from_segment_id: None,
                through_stream_seq: cut,
            },
        ]
    };
    let commit = |pool: &StorePool, writes| {
        let mut result = None;
        let caller = StoreCaller::Device {
            id: device.parse().unwrap(),
            member_id: "owner".into(),
        };
        block_on(pool.commit_as(&caller, vec![writes], |_, r| result = Some(r))).unwrap();
        result.unwrap()
    };
    let original = commit(&pool, batch("yes", 1)).unwrap();
    assert_eq!(original.forks.len(), 1);
    drop(pool);
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    for state in ["valid", "expired", "removed"] {
        match state {
            "expired" => {
                db.execute("UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01',response_json='{}'",[]).unwrap();
            }
            "removed" => {
                db.execute("DELETE FROM rpc_idempotency_receipts", [])
                    .unwrap();
            }
            _ => {}
        }
        db.execute(
            "UPDATE paired_devices SET scopes_json='[]' WHERE id=?",
            [device],
        )
        .unwrap();
        assert_eq!(
            commit(&pool, batch("yes", 1)).unwrap_err().code,
            ErrorCode::ScopeForbidden
        );
        db.execute(
            "UPDATE paired_devices SET scopes_json=? WHERE id=?",
            (grants.to_string(), device),
        )
        .unwrap();
        assert_eq!(commit(&pool, batch("yes", 1)).unwrap(), original);
        assert_eq!(
            commit(&pool, batch("no", 1)).unwrap_err().code,
            ErrorCode::ConflictIdempotency
        );
        assert_eq!(
            commit(&pool, batch("yes", 0)).unwrap_err().code,
            ErrorCode::ConflictIdempotency
        );
    }
    assert_eq!(
        db.query_row("SELECT count(*) FROM segments WHERE parent_id=1", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute(
        "UPDATE paired_devices SET scopes_json='[\"workspace.write\"]' WHERE id=?",
        [device],
    )
    .unwrap();
    assert_eq!(
        commit(&pool, batch("yes", 1)).unwrap_err().code,
        ErrorCode::ScopeForbidden
    );
    db.execute(
        "UPDATE paired_devices SET scopes_json=?, revoked_at='now' WHERE id=?",
        (grants.to_string(), device),
    )
    .unwrap();
    assert_eq!(
        commit(&pool, batch("yes", 1)).unwrap_err().code,
        ErrorCode::DeviceRevoked
    );
    db.execute(
        "UPDATE paired_devices SET revoked_at=NULL WHERE id=?",
        [device],
    )
    .unwrap();
    db.execute(
        "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE id=?",
        [event(100).id.to_string()],
    )
    .unwrap();
    assert_eq!(
        commit(&pool, batch("yes", 1)).unwrap_err().code,
        ErrorCode::ResyncRequired
    );
}

#[test]
fn expired_pure_retry_rejects_changed_guards_and_regrouping() {
    let (_dir, pool, db) = setup();
    let orig = || vec![append(head(A, 1, 0), &[1]), append(head(A, 1, 1), &[2])];
    submit(&pool, orig()).unwrap();
    db.execute("DELETE FROM rpc_idempotency_receipts", [])
        .unwrap();
    db.execute_batch(
        "INSERT INTO segments(segment_uuid,created_at) VALUES('new-head','now');
        INSERT INTO segment_paths VALUES(3,3,NULL);",
    )
    .unwrap();
    db.execute(
        "UPDATE agents SET head_segment_id=3,path_version=path_version+1 WHERE id=?",
        [A],
    )
    .unwrap();
    let changed = |seq| ExpectedHead {
        path_version: 99,
        ..head(A, 1, seq)
    };
    for writes in [
        vec![append(changed(0), &[1]), append(changed(1), &[2])],
        vec![append(head(A, 1, 0), &[1, 2])],
    ] {
        assert_eq!(
            submit(&pool, writes).unwrap_err().code,
            sei_types::error::ErrorCode::ConflictIdempotency
        );
    }
    assert_eq!(
        submit(&pool, orig()).unwrap().appended,
        [event(1).id, event(2).id]
    );
}

#[test]
fn unrelated_erased_operation_cannot_invalidate_a_complete_pure_batch() {
    let (_dir, pool, db) = setup();
    let orig = || vec![append(head(A, 1, 0), &[1])];
    let receipt = submit(&pool, orig()).unwrap();
    let mut other = event(9);
    other.actor_kind = ActorKind::System;
    other.content = EventContent::Checkpoint(Default::default());
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(B, 2, 0),
            events: vec![other],
        }],
    )
    .unwrap();
    db.execute(
        "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE id=?",
        [event(9).id.to_string()],
    )
    .unwrap();
    db.execute("DELETE FROM rpc_idempotency_receipts", [])
        .unwrap();
    assert_eq!(submit(&pool, orig()).unwrap(), receipt);
}

#[test]
fn grants_bind_each_permission_to_one_current_resource_and_limit_pairing() {
    use sei_types::{error::ErrorCode, schema::PairedDevice, store::StoreCaller};
    let (_dir, pool, db) = setup_with_projects();
    let host = "hst_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let space = "spc_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let first = "prj_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let second = "prj_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    let parent = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let child = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    let pair = |id, grants, by: Option<&str>| {
        let device: PairedDevice = serde_json::from_value(serde_json::json!({
            "id":id,"host_id":host,"member_id":"owner","label":"test","device_kind":"cli",
            "endpoint_id":id,"role":"owner","scopes_json":grants,
            "paired_via":"local_approval","created_at":"now","delegated_by":by
        }))
        .unwrap();
        StorageWrite::PairDevice(device)
    };
    let grants = serde_json::json!([
        {"permission":"workspace.write","target":{"project":first}},
        {"permission":"gate.approve","target":{"project":second}},
        {"permission":"access.manage","target":{"space":space}},
        {"permission":"access.delegate","target":{"space":space}}
    ]);
    submit(&pool, vec![pair(parent, grants.clone(), None)]).unwrap();
    let commit = |id: &str, writes| {
        let caller = StoreCaller::Device {
            id: id.parse().unwrap(),
            member_id: "owner".into(),
        };
        let mut result = None;
        block_on(pool.commit_as(&caller, vec![writes], |_, r| result = Some(r))).unwrap();
        result.unwrap()
    };
    let mut forged = event(99);
    forged.actor_kind = ActorKind::System;
    forged.content = EventContent::GateResolved(Default::default());
    assert_eq!(
        commit(
            parent,
            vec![StorageWrite::Append {
                expected: head(A, 1, 0),
                events: vec![forged]
            }]
        )
        .unwrap_err()
        .code,
        ErrorCode::ScopeForbidden
    );
    let retry = || vec![append(head(A, 1, 0), &[1])];
    let original = commit(parent, retry()).unwrap();
    assert_eq!(
        commit(parent, vec![append(head(B, 2, 0), &[2])])
            .unwrap_err()
            .code,
        ErrorCode::ScopeForbidden
    );
    assert_eq!(
        commit(
            parent,
            vec![pair(
                child,
                serde_json::json!([
                    {"permission":"workspace.write","target":{"agent":B}}
                ]),
                Some(parent)
            )]
        )
        .unwrap_err()
        .code,
        ErrorCode::ScopeForbidden
    );
    // It cannot hide that the access comes from it.
    let own = serde_json::json!([{"permission":"workspace.write","target":{"agent":A}}]);
    let hidden = commit(parent, vec![pair(child, own, None)]);
    assert_eq!(hidden.unwrap_err().code, ErrorCode::ScopeForbidden);
    commit(
        parent,
        vec![pair(
            child,
            serde_json::json!([
                {"permission":"workspace.write","target":{"agent":A}}
            ]),
            Some(parent),
        )],
    )
    .unwrap();
    for clean in [false, true] {
        if clean {
            db.execute("DELETE FROM rpc_idempotency_receipts", [])
                .unwrap();
        }
        assert_eq!(commit(parent, retry()).unwrap(), original);
        assert_eq!(
            commit(child, retry()).unwrap_err().code,
            ErrorCode::ConflictIdempotency
        );
        db.execute("UPDATE agents SET project_id=? WHERE id=?", (second, A))
            .unwrap();
        assert_eq!(
            commit(parent, retry()).unwrap_err().code,
            ErrorCode::ScopeForbidden
        );
        db.execute("UPDATE agents SET project_id=? WHERE id=?", (first, A))
            .unwrap();
    }
    for denied in [
        None,
        Some("[]"),
        Some("not-json"),
        Some(r#"["workspace.write"]"#),
        Some(r#"[{"permission":"workspace.write","target":{}}]"#),
        Some(
            r#"[{"permission":"workspace.write","target":{"agent":"agt_01ARZ3NDEKTSV4RRFFQ69G5FAV","space":"spc_01ARZ3NDEKTSV4RRFFQ69G5FAV"}}]"#,
        ),
        Some(r#"[{"permission":"*","target":{"agent":"agt_01ARZ3NDEKTSV4RRFFQ69G5FAV"}}]"#),
    ] {
        db.execute(
            "UPDATE paired_devices SET scopes_json=? WHERE id=?",
            (denied, parent),
        )
        .unwrap();
        assert_eq!(
            commit(parent, retry()).unwrap_err().code,
            ErrorCode::ScopeForbidden
        );
    }
}

/// A device lets another one in, which lets a third one in.
#[test]
fn a_device_gives_on_what_it_has_and_takes_it_along_when_it_goes() {
    use sei_types::{
        error::ErrorCode::ScopeForbidden,
        id::DeviceId,
        schema::{DeviceGrant, GrantTarget, RevocationReason},
        store::DeviceStore,
    };
    let (_dir, pool, db) = setup_with_projects();
    let space = GrantTarget::Space("spc_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap());
    let first = GrantTarget::Project("prj_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap());
    let second = GrantTarget::Project("prj_01ARZ3NDEKTSV4RRFFQ69G5FAW".parse().unwrap());
    let id = |n: u8| -> DeviceId { format!("dev_01ARZ3NDEKTSV4RRFFQ69G5FA{n}").parse().unwrap() };
    let give = |all: &[(&str, GrantTarget)]| -> Vec<DeviceGrant> {
        (all.iter())
            .map(|(name, target)| DeviceGrant {
                permission: serde_json::from_value(serde_json::json!(name)).unwrap(),
                target: *target,
            })
            .collect()
    };
    let pair = |n: u8, grants: Vec<DeviceGrant>, by: Option<u8>| {
        let device = serde_json::from_value(serde_json::json!({
            "id":id(n),"host_id":"hst_01ARZ3NDEKTSV4RRFFQ69G5FAV","member_id":"owner",
            "label":"test","device_kind":"cli","endpoint_id":format!("key {n}"),
            "role":"owner","scopes_json":grants,"paired_via":"cli_token","created_at":"now",
            "delegated_by":by.map(id)
        }));
        block_on(pool.pair_device(device.unwrap())).map_err(|e| e.code)
    };
    let (read, write, delegate) = ("workspace.read", "workspace.write", "access.delegate");
    // It has all of the first project, and may give on only what is there.
    let own = give(&[(read, space), (write, first), (delegate, first)]);
    pair(1, own, None).unwrap();
    for (more, by) in [
        (give(&[("gate.approve", first)]), 1),
        (give(&[(read, second)]), 1),
        (give(&[(read, space)]), 1),
        (give(&[]), 1),
    ] {
        assert_eq!(pair(2, more, Some(by)), Err(ScopeForbidden));
    }
    pair(2, give(&[(read, first), (delegate, first)]), Some(1)).unwrap();
    assert_eq!(
        pair(3, give(&[(write, first)]), Some(2)),
        Err(ScopeForbidden)
    );
    pair(3, give(&[(read, first)]), Some(2)).unwrap();
    pair(4, give(&[(read, space)]), None).unwrap();
    let agent: AgentId = A.parse().unwrap();
    let sees = |n| {
        let seen = block_on(pool.readable(id(n), vec![agent]));
        seen.map(|seen| seen.len()).map_err(|e| e.code)
    };
    assert_eq!((sees(3), sees(4)), (Ok(1), Ok(1)));
    assert_eq!(block_on(pool.access(id(3))).unwrap().unwrap().len(), 3);

    let set = |n, grants, by: Option<u8>| {
        let set = block_on(pool.set_access(id(n), grants, by.map(id)));
        set.map_err(|e| e.code)
    };
    // To add takes having it, and having let that device in.
    let more = || give(&[(read, first), (write, first)]);
    assert_eq!(
        set(4, give(&[(write, first)]), Some(1)),
        Err(ScopeForbidden)
    );
    assert_eq!(set(3, more(), Some(2)), Err(ScopeForbidden));
    set(3, more(), Some(1)).unwrap();
    // To take away does not.
    set(4, give(&[(read, second)]), Some(1)).unwrap();
    assert_eq!(sees(4), Ok(0));
    assert!(set(4, give(&[]), None).is_err(), "nothing is not an access");
    // What the first one loses, all that came from it have lost, whatever they were given.
    set(1, give(&[(read, second), (delegate, first)]), None).unwrap();
    assert_eq!((sees(1), sees(2), sees(3)), (Ok(0), Ok(0), Ok(0)));
    set(1, give(&[(read, first), (write, first)]), None).unwrap();
    assert_eq!((sees(1), sees(2), sees(3)), (Ok(1), Ok(1), Ok(1)));

    db.execute("INSERT INTO agent_queue_items(id,agent_id,position,content,status,origin_device_id,created_at,updated_at)
        VALUES('que_01ARZ3NDEKTSV4RRFFQ69G5FAV',?,1,'{}','pending',?,'now','now')", (A, id(3).to_string())).unwrap();
    block_on(pool.revoke_device(id(1), RevocationReason::LostDevice)).unwrap();
    for n in 1..=3 {
        assert_eq!(block_on(pool.access(id(n))).unwrap(), None, "device {n}");
    }
    let waits: String = db
        .query_row("SELECT status FROM agent_queue_items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(waits, "paused");
    assert!(set(3, more(), None).is_err(), "it cannot come back");
    assert_eq!(sees(4), Ok(0));
}

fn setup_with_projects() -> (tempfile::TempDir, StorePool, Connection) {
    let (dir, pool, db) = setup();
    db.execute_batch("INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','local','local','now');
        INSERT INTO space_state(singleton,space_id,updated_at) VALUES(1,'spc_01ARZ3NDEKTSV4RRFFQ69G5FAV','now');").unwrap();
    db.execute("UPDATE space_state SET local_owner=?", [whose()])
        .unwrap();
    for (agent, id) in [
        (A, "prj_01ARZ3NDEKTSV4RRFFQ69G5FAV"),
        (B, "prj_01ARZ3NDEKTSV4RRFFQ69G5FAW"),
    ] {
        db.execute("INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at) VALUES(?1,?1,'folder',?1,'now','now')", [id]).unwrap();
        db.execute("UPDATE agents SET project_id=? WHERE id=?", (id, agent))
            .unwrap();
    }
    (dir, pool, db)
}

#[cfg_attr(windows, ignore = "an older Space is nobody's there")]
#[test]
fn upgrading_the_previous_layout_preserves_history_and_rolls_back_failed_ddl() {
    use sei_types::error::ErrorCode;
    use sha2::{Digest, Sha256};
    // Reconstruct the exact pre-proof SQL. The pinned digest guards against fixture drift.
    let previous: String = include_str!(concat!(env!("OUT_DIR"), "/0001_initial.sql"))
        .split_inclusive('\n')
        .filter(|line| !line.contains("batch_request_sha256"))
        .collect();
    assert_eq!(
        format!("{:x}", Sha256::digest(&previous)),
        "23dc8e0c661341b3717da050c3ab31fc9846eb6181c67d6c85ab8efb6e1886d3"
    );
    let home = tempfile::tempdir().unwrap();
    let space = home.path().join("space");
    drop(StorePool::open(&space).unwrap());
    let path = space.join("sei.db");
    std::fs::remove_file(&path).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute_batch(&previous).unwrap();
    db.execute_batch("PRAGMA application_id=0x53454931; PRAGMA user_version=1;")
        .unwrap();
    db.execute_batch(include_str!("fixtures/legacy_append.sql"))
        .unwrap();
    db.execute(
        "UPDATE rpc_idempotency_receipts SET expires_at='9999-01-01'",
        [],
    )
    .unwrap();
    // A missing guard makes this an unrecognized layout.
    let guard: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='trg_timeline_events_no_update'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db.execute_batch("DROP TRIGGER trg_timeline_events_no_update")
        .unwrap();
    assert!(StorePool::open(&space).is_err());
    assert!(
        db.prepare("SELECT batch_request_sha256 FROM timeline_events")
            .is_err()
    );
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        1
    );
    db.execute_batch(&guard).unwrap();
    for _ in 0..2 {
        let pool = StorePool::open(&space).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            DATABASE_VERSION
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM timeline_events WHERE batch_request_sha256 IS NULL",
                [],
                |r| r.get::<_, u32>(0)
            )
            .unwrap(),
            1
        );
        assert!(db.execute("UPDATE timeline_events SET batch_request_sha256=zeroblob(32),codec=254,payload_json='{}' ", []).is_err());
        assert_eq!(
            submit(&pool, vec![append(head(A, 1, 0), &[1])])
                .unwrap()
                .appended,
            [event(1).id]
        );
        assert_eq!(
            submit(&pool, vec![append(head(A, 1, 1), &[1])])
                .unwrap_err()
                .code,
            ErrorCode::ConflictIdempotency
        );
    }
    let pool = StorePool::open(&space).unwrap();
    for sql in [
        "UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01'",
        "DELETE FROM rpc_idempotency_receipts",
    ] {
        db.execute(sql, []).unwrap();
        assert_eq!(
            submit(&pool, vec![append(head(A, 1, 0), &[1])])
                .unwrap_err()
                .code,
            ErrorCode::ResyncRequired
        );
    }
}

#[test]
fn task_gate_records_and_replays_the_decision_on_its_owners_stream() {
    use sei_types::{
        schema::GateStatus,
        store::{HostOperation, OperationKind},
    };
    let (_dir, pool, db) = setup();
    let gate = "gat_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    db.execute(
        "INSERT INTO work_items(id,kind,origin_role,owner_agent_id,title,created_at,updated_at)
        VALUES('wrk_task','task','owner',?,'task','now','now')",
        [A],
    )
    .unwrap();
    db.execute(
        "INSERT INTO gates(id,work_item_id,kind,triggered_by_role,title,payload_json,created_at)
        VALUES(?,'wrk_task','question','owner','decision','{}','now')",
        [gate],
    )
    .unwrap();
    let resolve = |agent, segment| {
        vec![
            StorageWrite::Request(HostOperation {
                id: event(90).id,
                method: "gate.resolve".into(),
                expected: head(agent, segment, 0),
                kind: OperationKind::GateResolved,
                channel: DiaryChannel::Cli,
                occurred_at: "now".into(),
            }),
            StorageWrite::ResolveGate {
                gate_id: gate.parse().unwrap(),
                expected: GateStatus::Pending,
                status: GateStatus::Approved,
                resolution: serde_json::json!({"answer":"yes"}),
            },
        ]
    };
    assert!(submit(&pool, resolve(B, 2)).is_err());
    let receipt = submit(&pool, resolve(A, 1)).unwrap();
    db.execute("DELETE FROM rpc_idempotency_receipts", [])
        .unwrap();
    assert_eq!(submit(&pool, resolve(A, 1)).unwrap(), receipt);
}

#[cfg_attr(windows, ignore = "an older Space is nobody's there")]
#[test]
fn interim_inline_layout_keeps_the_original_proof_and_requires_its_guard() {
    let (dir, pool, db) = setup();

    let batch = || vec![append(head(A, 1, 0), &[1])];
    let receipt = submit(&pool, batch()).unwrap();

    // Keep the real writer's immutable envelope, but install it in the historical inline layout.
    drop(pool);
    let old = dir.path().join("inline");
    sei_os::fs::home(&old).unwrap();
    drop(db);
    let db = Connection::open(old.join("sei.db")).unwrap();
    db.execute_batch(include_str!(concat!(env!("OUT_DIR"), "/0001_initial.sql")))
        .unwrap();
    db.execute(
        "ATTACH ? AS populated",
        [dir.path().join("space/sei.db").to_str().unwrap()],
    )
    .unwrap();
    db.execute_batch("PRAGMA application_id=0x53454931; PRAGMA user_version=1;
      INSERT INTO segments SELECT * FROM populated.segments;
      INSERT INTO segment_paths SELECT * FROM populated.segment_paths;
      INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
        SELECT id,kind,head_segment_id,title,model_config_json,created_at,updated_at FROM populated.agents;
      INSERT INTO timeline_events SELECT * FROM populated.timeline_events;
      DETACH populated;").unwrap();
    let space = old;
    let version = || {
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(version(), 1);
    let proof = || {
        db.query_row(
            "SELECT batch_request_sha256 FROM timeline_events",
            [],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .unwrap()
    };
    let original = proof();
    assert_eq!(original.len(), 32);
    let guard: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='trg_timeline_events_no_update'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db.execute_batch("DROP TRIGGER trg_timeline_events_no_update")
        .unwrap();
    assert!(StorePool::open(&space).is_err());
    assert_eq!(version(), 1);
    assert_eq!(proof(), original);
    db.execute_batch(&guard).unwrap();
    let pool = StorePool::open(&space).unwrap();
    assert_eq!(version(), DATABASE_VERSION);
    assert_eq!(submit(&pool, batch()).unwrap(), receipt);
    assert_eq!(proof(), original);
}

#[test]
fn restarting_prunes_only_completed_short_lived_receipts() {
    let (dir, pool, db) = setup();
    submit(&pool, vec![append(head(A, 1, 0), &[1])]).unwrap();
    db.execute(
        "UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01'",
        [],
    )
    .unwrap();
    db.execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<520)
        INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,expires_at)
        SELECT 'rpc','pending-backlog',cast(i AS TEXT),'fixture','digest','pending','1999-01-01' FROM n").unwrap();
    for (kind, key, state, expires) in [
        ("webhook_replay", "old", "completed", Some("2000-01-01")),
        ("webhook_replay", "current", "completed", Some("9999-01-01")),
        ("rpc", "unresolved", "pending", Some("2000-01-01")),
        ("webhook_replay", "unknown", "pending", Some("2000-01-01")),
        ("run_lifetime", "paid", "completed", None),
        ("task_submit", "task", "completed", None),
        ("purge_outbox", "purge", "pending", None),
    ] {
        db.execute("INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,expires_at)
            VALUES(?,'fixture',?,'fixture','digest',?,?)", (kind,key,state,expires)).unwrap();
    }
    drop(pool);
    let space = dir.path().join("space");
    let limited =
        StorePool::open_with_limits(&space, u64::MAX, std::time::Duration::from_secs(60)).unwrap();
    assert!(submit(&limited, vec![append(head(A, 1, 0), &[1])]).is_err());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM rpc_idempotency_receipts WHERE idempotency_key='old'",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        1
    );
    drop(limited);
    let pool = StorePool::open(&space).unwrap();
    // The backlog spans three sweeps. A user request may run between any two pages.
    for _ in 0..3 {
        assert_eq!(
            submit(&pool, vec![append(head(A, 1, 0), &[1])])
                .unwrap()
                .appended,
            [event(1).id]
        );
    }
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM rpc_idempotency_receipts WHERE caller_key='pending-backlog'",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        520
    );
    let keys = db
        .prepare("SELECT idempotency_key FROM rpc_idempotency_receipts WHERE caller_key<>'pending-backlog' ORDER BY idempotency_key")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        keys,
        ["current", "paid", "purge", "task", "unknown", "unresolved"]
    );
}

#[test]
fn handoff_version_is_specific_to_its_kind_and_stream() {
    use sei_types::schema::ReadEvent;
    let (_dir, pool, db) = setup();
    let agent = A.parse().unwrap();
    let mut seq = 0_i64;
    for (n, version, kind) in [
        (1, 1, "handoff"),
        (2, 2, "handoff"),
        (3, 2, "message.user"),
        (4, 3, "handoff"),
    ] {
        seq += 1;
        let id = event(n).id;
        let handoff =
            serde_json::json!({"phase":"unknown","target_native_id":null,"handoff_id":"switch"});
        let payload = if n == 2 {
            serde_json::json!({"handoff":handoff, "store_operation":{"caller":"host","operation_id":id,"request_sha256":"a".repeat(64),
                "method":"session.switch","result":{"appended":[id]}}})
        } else {
            handoff.clone()
        };
        db.execute("INSERT INTO timeline_events (id,schema_version,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
            VALUES(?,?,1,?,?,?,'cli','owner','system',?,?,?,'now')", (id.to_string(),version,seq,seq,A,kind,payload.to_string(),sei_types::sanitize::canonical_content_sha256(&payload).unwrap())).unwrap();
        let record = pool.read_event(agent, id).unwrap().unwrap();
        if n <= 2 {
            let ReadEvent::Current(row) = record else {
                panic!("expected supported handoff")
            };
            assert_eq!(row.payload_json, handoff);
        } else {
            assert!(matches!(record, ReadEvent::Newer(_)));
        }
        assert_eq!(pool.require_writable_stream(agent).is_ok(), n <= 2);
        let result = submit(&pool, vec![append(head(A, 1, seq), &[100 + n])]);
        if n <= 2 {
            result.unwrap();
            seq += 1;
        } else {
            assert_eq!(
                result.unwrap_err().code,
                sei_types::error::ErrorCode::SchemaReadOnly
            );
        }
    }
    pool.require_writable_stream(B.parse().unwrap()).unwrap();
}

fn switch_batch(finish: bool) -> Vec<StorageWrite> {
    use sei_types::{
        event::Handoff,
        store::{BindingAction, HostOperation, NativeHandleKind, OperationKind, SessionSwitch},
    };
    let target = "psn_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let old = "psn_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    let n = if finish { 2 } else { 1 };
    let handoff: Handoff = serde_json::from_value(if finish {
            serde_json::json!({"phase":"delivered","handoff_id":"h","target_native_id":"native"})
        } else {
            serde_json::json!({"phase":"intent","handoff_id":"h","target_physical_session_id":target,"delivery_mode":"injected",
                "ranges":[],"projection_version":1,"projection_digest":"b".repeat(64)})
        }).unwrap();
    vec![
        StorageWrite::Request(HostOperation {
            kind: OperationKind::Handoff,
            id: event(n).id,
            method: "session.switch".into(),
            expected: head(A, 1, (n - 1) as i64),
            channel: DiaryChannel::Cli,
            occurred_at: "now".into(),
        }),
        StorageWrite::SwitchSession(Box::new(SessionSwitch {
            previous: Some(old.parse().unwrap()),
            handoff,
            handle_kind: NativeHandleKind::Thread,
            action: if finish {
                BindingAction::Finish {
                    intent: event(1).id,
                }
            } else {
                BindingAction::Begin {
                    provider: "two".into(),
                    model: None,
                    account_ref: None,
                    host_id: None,
                    strategy: None,
                }
            },
        })),
    ]
}

#[test]
fn handoff_switch_replays_without_leaking_proof_or_switching_twice() {
    use sei_types::schema::ReadEvent;
    let (dir, pool, db) = setup();
    let target: sei_types::id::PhysicalSessionId =
        "psn_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let old = "psn_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    db.execute("INSERT INTO physical_sessions(id,agent_id,ordinal,provider,status,created_at,updated_at) VALUES(?,?,1,'one','active','now','now')",(old,A)).unwrap();
    db.execute(
        "UPDATE agents SET active_physical_session_id=? WHERE id=?",
        (old, A),
    )
    .unwrap();
    let active = || {
        db.query_row(
            "SELECT active_physical_session_id FROM agents WHERE id=?",
            [A],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let intent = submit(&pool, switch_batch(false)).unwrap();
    assert_eq!(active(), old);
    db.execute_batch("CREATE TRIGGER reject_terminal BEFORE INSERT ON timeline_events WHEN NEW.stream_seq=2 BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
    assert!(submit(&pool, switch_batch(true)).is_err());
    assert_eq!(active(), old);
    db.execute_batch("DROP TRIGGER reject_terminal").unwrap();
    let delivered = submit(&pool, switch_batch(true)).unwrap();
    assert_eq!(active(), target.to_string());
    assert_eq!(
        db.query_row(
            "SELECT status FROM physical_sessions WHERE id=?",
            [old],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "closed"
    );
    assert_eq!(
        db.query_row(
            "SELECT native_thread_id FROM physical_sessions WHERE id=?",
            [target.to_string()],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "native"
    );
    let Some(ReadEvent::Current(row)) = pool.read_event(A.parse().unwrap(), event(1).id).unwrap()
    else {
        panic!("missing intent")
    };
    assert_eq!(row.schema_version, 2);
    assert_eq!(row.payload_json["projection_digest"], "b".repeat(64));
    assert!(row.payload_json.get("store_operation").is_none());
    drop(pool);
    db.execute_batch("UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01'")
        .unwrap();
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    assert_eq!(submit(&pool, switch_batch(false)).unwrap(), intent);
    assert_eq!(submit(&pool, switch_batch(true)).unwrap(), delivered);
    db.execute_batch("DELETE FROM rpc_idempotency_receipts; UPDATE timeline_events SET codec=254,payload_json='{}' WHERE stream_seq=2").unwrap();
    assert_eq!(
        submit(&pool, switch_batch(true)).unwrap_err().code,
        sei_types::error::ErrorCode::ResyncRequired
    );
    assert_eq!(active(), target.to_string());
}

#[test]
fn malformed_handoff_proof_cannot_project_or_authorize_a_retry() {
    use sei_types::store::{
        BindingAction, HostOperation, NativeHandleKind, OperationKind, SessionSwitch,
    };
    let (_dir, pool, db) = setup();
    let id = event(1).id;
    let handoff = serde_json::json!({"phase":"unknown","handoff_id":"h","target_native_id":null});
    let proof = serde_json::json!({"caller":"host","method":"switch","operation_id":id,"request_sha256":"0".repeat(64),
        "result":{"appended":[id],"transcript":"extra data"}});
    let payload = serde_json::json!({"handoff":handoff,"store_operation":proof});
    db.execute("INSERT INTO timeline_events(id,schema_version,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
        VALUES(?,2,1,1,1,?,'cli','owner','system','handoff',?,?,'now')", (id.to_string(),A,payload.to_string(),sei_types::sanitize::canonical_content_sha256(&payload).unwrap())).unwrap();
    assert!(pool.read_event(A.parse().unwrap(), id).is_err());
    let batch = vec![
        StorageWrite::Request(HostOperation {
            id,
            kind: OperationKind::Handoff,
            method: "switch".into(),
            expected: head(A, 1, 0),
            channel: DiaryChannel::Cli,
            occurred_at: "now".into(),
        }),
        StorageWrite::SwitchSession(Box::new(SessionSwitch {
            previous: None,
            action: BindingAction::Finish {
                intent: event(2).id,
            },
            handle_kind: NativeHandleKind::Session,
            handoff: serde_json::from_value(handoff).unwrap(),
        })),
    ];
    assert_eq!(
        submit(&pool, batch).unwrap_err().code,
        sei_types::error::ErrorCode::ResyncRequired
    );
}

#[test]
fn restart_quarantines_an_unfinished_handoff_once() {
    let (dir, pool, db) = setup();
    let mut begin = switch_batch(false);
    let StorageWrite::SwitchSession(change) = &mut begin[1] else {
        unreachable!()
    };
    change.previous = None;
    submit(&pool, begin).unwrap();
    drop(pool);
    for _ in 0..2 {
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        let facts: (String,i64,Option<String>)=db.query_row("SELECT p.status, (SELECT count(*) FROM timeline_events
            WHERE kind='handoff' AND causation_event_id=? AND json_extract(payload_json,'$.handoff.phase')='unknown'),
            a.active_physical_session_id FROM physical_sessions p JOIN agents a ON a.id=p.agent_id", [event(1).id.to_string()],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(facts, ("failed".into(), 1, None));
        drop(pool);
    }
}

#[test]
fn only_a_live_proven_intent_can_activate_a_compatible_handle() {
    use sei_types::store::BindingAction;
    let (_dir, pool, db) = setup();
    let mut begin = switch_batch(false);
    let StorageWrite::SwitchSession(change) = &mut begin[1] else {
        unreachable!()
    };
    change.previous = None;
    let mut fake = event(90);
    fake.content = EventContent::Handoff(change.handoff.clone());
    if let sei_types::event::Handoff::Intent {
        target_physical_session_id,
        ..
    } = &change.handoff
    {
        fake.physical_session_id = Some(*target_physical_session_id);
    }
    fake.actor_kind = ActorKind::System;
    submit(&pool, begin).unwrap();
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(A, 1, 1),
            events: vec![fake],
        }],
    )
    .unwrap();
    let finish = |cause| {
        let mut batch = switch_batch(true);
        let StorageWrite::Request(op) = &mut batch[0] else {
            unreachable!()
        };
        op.expected = head(A, 1, 2);
        let StorageWrite::SwitchSession(change) = &mut batch[1] else {
            unreachable!()
        };
        change.previous = None;
        change.action = BindingAction::Finish {
            intent: event(cause).id,
        };
        batch
    };
    assert!(submit(&pool, finish(90)).is_err());
    db.execute("INSERT INTO physical_sessions(id,agent_id,ordinal,provider,status,native_thread_id,created_at,updated_at)
        VALUES('psn_expired',?,1,'two','expired','native','now','now')",[B]).unwrap();
    assert!(submit(&pool, finish(1)).is_err());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM physical_sessions WHERE status='delivering'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn a_failed_delivery_only_expires_prior_handles_when_consumption_is_unknown() {
    use sei_types::{event::Handoff, schema::PhysicalSessionHandoffStrategy};
    for phase in ["unknown", "unsent", "unidentified"] {
        let (_dir, pool, db) = setup();
        let host = "hst_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        db.execute(
            "INSERT INTO hosts(id,name,kind,created_at) VALUES(?,'local','local','now')",
            [host],
        )
        .unwrap();
        db.execute("INSERT INTO physical_sessions(id,agent_id,ordinal,provider,status,native_thread_id,model,account_ref,host_id,created_at,updated_at)
            VALUES('psn_prior',?,1,'two','closed','native','m','account',?,'now','now')",(A,host)).unwrap();
        let mut begin = switch_batch(false);
        let StorageWrite::SwitchSession(change) = &mut begin[1] else {
            unreachable!()
        };
        change.previous = None;
        let sei_types::store::BindingAction::Begin {
            strategy,
            host_id,
            model,
            account_ref,
            ..
        } = &mut change.action
        else {
            unreachable!()
        };
        *strategy = Some(PhysicalSessionHandoffStrategy::DeltaSinceLastSeen);
        *host_id = Some(host.parse().unwrap());
        *model = Some("m".into());
        *account_ref = Some("account".into());
        let Handoff::Intent {
            target_native_id, ..
        } = &mut change.handoff
        else {
            unreachable!()
        };
        *target_native_id = Some("native".to_owned().try_into().unwrap());
        if phase == "unidentified" {
            let blank = "\t\n\u{a0}";
            db.execute("UPDATE physical_sessions SET account_ref=?", [blank])
                .unwrap();
            *account_ref = Some(blank.into());
            assert!(submit(&pool, begin).is_err());
            continue;
        }
        submit(&pool, begin).unwrap();
        let mut finish = switch_batch(true);
        let StorageWrite::SwitchSession(change) = &mut finish[1] else {
            unreachable!()
        };
        change.previous = None;
        change.handoff = serde_json::from_value(
            serde_json::json!({"phase":phase,"handoff_id":"h","target_native_id":null}),
        )
        .unwrap();
        submit(&pool, finish).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT status FROM physical_sessions WHERE id='psn_prior'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            if phase == "unknown" {
                "expired"
            } else {
                "closed"
            }
        );
    }
}

#[test]
fn recovery_retires_a_reset_binding_and_leaves_unrelated_agents_available() {
    for deleted in [false, true] {
        let (dir, pool, db) = setup();
        let mut begin = switch_batch(false);
        let StorageWrite::SwitchSession(change) = &mut begin[1] else {
            unreachable!()
        };
        change.previous = None;
        submit(&pool, begin).unwrap();
        drop(pool);
        if deleted {
            db.execute("UPDATE agents SET deleted_at='now' WHERE id=?", [A])
                .unwrap();
        } else {
            db.execute("UPDATE agents SET context_reset_seq=1 WHERE id=?", [A])
                .unwrap();
        }
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        submit(&pool, vec![append(head(B, 2, 0), &[42])]).unwrap();
        if !deleted {
            let status: String = db
                .query_row(
                    "SELECT status FROM physical_sessions WHERE agent_id=?",
                    [A],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(status, "expired");
        }
    }
}

#[test]
fn handoff_rechecks_the_retained_batch_before_activation() {
    use sei_types::event::Handoff;
    let (_dir, pool, db) = setup();
    submit(&pool, vec![append(head(A, 1, 0), &[71, 72])]).unwrap();
    let mut begin = switch_batch(false);
    let StorageWrite::Request(op) = &mut begin[0] else {
        unreachable!()
    };
    op.expected = head(A, 1, 2);
    let StorageWrite::SwitchSession(change) = &mut begin[1] else {
        unreachable!()
    };
    change.previous = None;
    let Handoff::Intent { ranges, .. } = &mut change.handoff else {
        unreachable!()
    };
    *ranges = serde_json::from_value(
        serde_json::json!([{"segment_id":1,"from_stream_seq":1,"to_stream_seq":2,"mode":"direct"}]),
    )
    .unwrap();
    submit(&pool, begin).unwrap();
    db.execute(
        "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE id=?",
        [event(71).id.to_string()],
    )
    .unwrap();
    let mut finish = switch_batch(true);
    let StorageWrite::Request(op) = &mut finish[0] else {
        unreachable!()
    };
    op.expected = head(A, 1, 3);
    let StorageWrite::SwitchSession(change) = &mut finish[1] else {
        unreachable!()
    };
    change.previous = None;
    assert_eq!(
        submit(&pool, finish).unwrap_err().code,
        sei_types::error::ErrorCode::Conflict
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM timeline_events WHERE kind='handoff'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn model_diary_rechecks_reader_reset_and_current_project_on_every_page() {
    use sei_store::TimelineStore;
    use sei_types::store::{DiaryQuery, ModelDiaryReader};
    let (_dir, pool, db) = setup();
    db.execute_batch(
        "INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at)
        VALUES('prj_01ARZ3NDEKTSV4RRFFQ69G5FAV','p','folder','p','now','now');
        UPDATE agents SET bot_role='specialist';
        UPDATE agents SET bot_role='project_coordinator',project_id='prj_01ARZ3NDEKTSV4RRFFQ69G5FAV' WHERE head_segment_id=1;
        INSERT INTO bot_projects SELECT id,'prj_01ARZ3NDEKTSV4RRFFQ69G5FAV','now' FROM agents WHERE bot_role='specialist';",
    )
    .unwrap();
    let reader = ModelDiaryReader {
        bot: A.parse().unwrap(),
        project: Some("prj_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()),
        channel: DiaryChannel::Cli,
        role: TrustRole::Owner,
        patrol: false,
    };
    let query = DiaryQuery {
        source: reader.bot,
        task: None,
        subagent_key: None,
        after_seq: None,
        before_seq: None,
        from_unix_seconds: None,
        until_unix_seconds: None,
        words: Vec::new(),
    };
    submit(&pool, vec![append(head(A, 1, 0), &[31, 32, 33, 34])]).unwrap();
    let read = |reader, query, cursor| {
        block_on(pool.diary_page(reader, query, cursor, std::num::NonZeroU32::MIN))
    };
    let first = read(&reader, &query, None).unwrap();
    assert_eq!(first.entries[0].id, event(34).id);
    assert_eq!(first.entries[0].text, "hello");
    let cursor = first.earlier.as_ref().unwrap();
    let other = ModelDiaryReader {
        bot: B.parse().unwrap(),
        ..reader
    };
    assert!(read(&other, &query, Some(cursor)).is_err());
    let private = DiaryQuery {
        source: other.bot,
        ..query.clone()
    };
    assert!(read(&reader, &private, None).is_err());
    assert!(read(&other, &private, Some(cursor)).is_err());
    let external = ModelDiaryReader {
        channel: DiaryChannel::Slack,
        ..reader
    };
    assert!(read(&external, &query, None).is_err());
    submit(&pool, vec![append(head(A, 1, 4), &[35])]).unwrap();
    db.execute("UPDATE agents SET context_reset_seq=2 WHERE id=?", [A])
        .unwrap();
    let next = read(&reader, &query, Some(cursor)).unwrap();
    assert_eq!(next.entries[0].id, event(33).id);
    assert!(next.earlier.is_none());
    db.execute(
        "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE id=?",
        [event(33).id.to_string()],
    )
    .unwrap();
    assert!(
        read(&reader, &query, Some(cursor))
            .unwrap()
            .entries
            .is_empty()
    );
    let other_view = DiaryQuery {
        before_seq: Some(3),
        ..query.clone()
    };
    assert!(read(&reader, &other_view, Some(cursor)).is_err());
    let later_dates = DiaryQuery {
        from_unix_seconds: Some(1_798_156_800),
        ..query.clone()
    };
    assert!(
        read(&reader, &later_dates, None)
            .unwrap()
            .entries
            .is_empty()
    );
    // A project invocation cannot read a specialist's Space-wide private conversation.
    assert!(read(&other, &private, None).is_err());
    let own_conversation = ModelDiaryReader {
        project: None,
        ..other
    };
    assert!(read(&own_conversation, &private, None).is_ok());
    db.execute("INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
        VALUES('purge_outbox','host','pending-purge','purge','hash','pending')", []).unwrap();
    assert!(read(&reader, &query, Some(cursor)).is_err());
    db.execute(
        "UPDATE rpc_idempotency_receipts SET state='completed' WHERE kind='purge_outbox'",
        [],
    )
    .unwrap();
    let mut large: Vec<_> = (100..108).map(event).collect();
    for item in &mut large {
        let EventContent::User(message) = &mut item.content else {
            unreachable!()
        };
        message.content.text = "\t".repeat(1100);
    }
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(A, 1, 5),
            events: large,
        }],
    )
    .unwrap();
    let recent = DiaryQuery {
        after_seq: Some(5),
        ..query.clone()
    };
    let mut earlier = None;
    let mut seen = Vec::new();
    loop {
        let page =
            block_on(pool.diary_page(&reader, &recent, earlier.as_ref(), 32.try_into().unwrap()))
                .unwrap();
        assert!(serde_json::to_vec(&page.entries).unwrap().len() <= 16 * 1024);
        assert!(page.entries.iter().all(|e| e.truncated
            && e.acts_for_role == TrustRole::Owner
            && e.channel == DiaryChannel::Cli));
        seen.extend(page.entries.iter().map(|e| e.id));
        earlier = page.earlier;
        if earlier.is_none() {
            break;
        }
    }
    assert_eq!(
        seen,
        (100..108).rev().map(|n| event(n).id).collect::<Vec<_>>()
    );
    db.execute("UPDATE projects SET archived_at='now'", [])
        .unwrap();
    assert!(read(&reader, &query, Some(cursor)).is_err());
}

#[test]
fn diary_grants_isolate_tasks_sharing_a_session_and_turn() {
    use sei_store::TimelineStore;
    use sei_types::{
        policy::DiaryReadGrant,
        store::{DiaryQuery, ModelDiaryReader, StoreCaller},
    };
    use std::num::NonZeroU32;
    let (dir, pool, db) = setup_with_projects();
    let project = "prj_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    let first = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let other = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    let device = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    db.execute_batch("UPDATE agents SET project_id=NULL,bot_role='specialist' WHERE head_segment_id=1;
        INSERT INTO bot_projects SELECT id,'prj_01ARZ3NDEKTSV4RRFFQ69G5FAV','now' FROM agents WHERE bot_role='specialist';").unwrap();
    create_delegated_session(&db, source);
    for task in [first, other] {
        db.execute("INSERT INTO work_items(id,kind,origin_role,owner_agent_id,project_id,bound_agent_id,title,created_at,updated_at)
          VALUES(?,'task','owner',?,?,?,'task','now','now')",(task,A,project,source)).unwrap();
    }
    db.execute(
        "INSERT INTO physical_sessions(id,agent_id,ordinal,provider,status,created_at,updated_at)
        VALUES('psn_01ARZ3NDEKTSV4RRFFQ69G5FAV',?,1,'fixture','active','now','now')",
        [source],
    )
    .unwrap();
    for (run, task) in [("run_one", first), ("run_two", other)] {
        db.execute("INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,agent_id,initiator_member_id,input_sha256,admitted_at)
          VALUES(?,?,1,'{}','start',?,'owner','fixture','now')",(run,task,source)).unwrap();
        db.execute("INSERT INTO run_attempts(run_id,attempt_no,physical_session_id,generation,reason,started_at)
          VALUES(?,1,'psn_01ARZ3NDEKTSV4RRFFQ69G5FAV',1,'first','now')",[run]).unwrap();
        db.execute(
            "INSERT INTO run_steps(run_id,step_name,kind,phase,agent_id,turn_id)
          VALUES(?,'turn','agent_turn','completed',?,'shared-turn')",
            (run, source),
        )
        .unwrap();
    }
    let grants = serde_json::json!([{"permission":"access.manage","target":{"space":"spc_01ARZ3NDEKTSV4RRFFQ69G5FAV"}},
                                    {"permission":"workspace.read","target":{"space":"spc_01ARZ3NDEKTSV4RRFFQ69G5FAV"}}]);
    db.execute("INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
        SELECT ?,id,'owner','device','cli','key','owner',?,'local_approval','now' FROM hosts",(device,grants.to_string())).unwrap();
    let grant = DiaryReadGrant {
        source_session_id: source.parse().unwrap(),
        task_id: first.parse().unwrap(),
    };
    let legacy =
        serde_json::json!({"diaryReadGrants":[grant],"sharedResultReadProjects":[project]})
            .to_string();
    db.execute(
        "UPDATE agents SET policy_json=?,linked_agent_ids_json=json_array(?) WHERE id=?",
        (&legacy, source, A),
    )
    .unwrap();
    let caller = StoreCaller::Device {
        id: device.parse().unwrap(),
        member_id: "owner".into(),
    };
    let do_set = |pool: &StorePool, grants, expected| {
        let write = StorageWrite::SetDiaryReadGrants {
            reader: A.parse().unwrap(),
            expected_revision: expected,
            diary_read_grants: grants,
        };
        let mut r = None;
        block_on(pool.commit_as(&caller, vec![vec![write]], |_, v| r = Some(v))).unwrap();
        r.unwrap()
    };
    let reader = ModelDiaryReader {
        bot: A.parse().unwrap(),
        channel: DiaryChannel::Cli,
        role: TrustRole::Owner,
        patrol: false,
        project: Some(project.parse().unwrap()),
    };
    let query = DiaryQuery {
        source: source.parse().unwrap(),
        task: Some(grant.task_id),
        subagent_key: None,
        after_seq: None,
        before_seq: None,
        from_unix_seconds: None,
        until_unix_seconds: None,
        words: Vec::new(),
    };
    for (i, task) in [
        (1, first),
        (2, other),
        (3, first),
        (4, first),
        (5, other),
        (6, first),
    ] {
        let mut e = event(i);
        e.turn_id = Some("shared-turn".into());
        e.physical_session_id = Some("psn_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap());
        submit(
            &pool,
            vec![StorageWrite::Append {
                expected: head(source, 3, i as i64 - 1),
                events: vec![e],
            }],
        )
        .unwrap();
        db.execute("INSERT INTO agent_queue_items(id,agent_id,position,input_event_id,target_task_id,status,created_at,updated_at)
            VALUES(?,?,?,?,?,'dispatched','now','now')",(format!("que_{i}"),source,i as i64,event(i).id.to_string(),task)).unwrap();
    }
    // Matching a known turn and physical binding is insufficient for an output event.
    let mut unassigned = event(7);
    unassigned.actor_kind = ActorKind::Agent;
    unassigned.turn_id = Some("shared-turn".into());
    unassigned.physical_session_id = Some("psn_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap());
    unassigned.content = serde_json::from_value(serde_json::json!({
        "kind":"message.assistant","payload_json":{"text":"unattributed","content_blocks":[],
        "producer":{"provider":null,"api":null,"model":null}}}))
    .unwrap();
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(source, 3, 6),
            events: vec![unassigned],
        }],
    )
    .unwrap();
    // Two dispatch records claim the same event for different Tasks.
    db.execute("INSERT INTO agent_queue_items(id,agent_id,position,input_event_id,target_task_id,status,created_at,updated_at)
        VALUES('que_ambiguous',?,8,?,?,'dispatched','now','now')",(source,event(4).id.to_string(),other)).unwrap();
    assert!(block_on(pool.diary_page(&reader, &query, None, NonZeroU32::MIN)).is_err());
    let host_write = StorageWrite::SetDiaryReadGrants {
        reader: reader.bot,
        expected_revision: 0,
        diary_read_grants: vec![grant],
    };
    assert_eq!(
        submit(&pool, vec![host_write]).unwrap_err().code,
        sei_types::error::ErrorCode::ScopeForbidden
    );
    let limited =
        serde_json::json!([{"permission":"access.manage","target":{"agent":A}}]).to_string();
    db.execute(
        "UPDATE paired_devices SET scopes_json=? WHERE id=?",
        (&limited, device),
    )
    .unwrap();
    assert!(do_set(&pool, vec![grant], 0).is_err());
    let manage_only = serde_json::json!([{"permission":"access.manage","target":{"space":"spc_01ARZ3NDEKTSV4RRFFQ69G5FAV"}}]);
    db.execute(
        "UPDATE paired_devices SET scopes_json=? WHERE id=?",
        (manage_only.to_string(), device),
    )
    .unwrap();
    assert_eq!(
        do_set(&pool, vec![grant], 0).unwrap_err().code,
        sei_types::error::ErrorCode::ScopeForbidden
    );
    db.execute(
        "UPDATE paired_devices SET scopes_json=? WHERE id=?",
        (grants.to_string(), device),
    )
    .unwrap();
    do_set(&pool, vec![grant], 0).unwrap();
    drop(pool);
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    let read = |cursor| block_on(pool.diary_page(&reader, &query, cursor, NonZeroU32::MIN));
    let page = read(None).unwrap();
    assert_eq!(page.entries[0].id, event(6).id);
    // While others still race for the same, whoever leads them all could pass it on.
    let race = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    for (id, parent, plan) in [
        (race, None, Some(r#"{"race":{}}"#)),
        ("wrk_01ARZ3NDEKTSV4RRFFQ69G5FAY", Some(race), None),
    ] {
        db.execute("INSERT INTO work_items(id,kind,origin_role,owner_agent_id,project_id,parent_id,plan_artifact_json,title,created_at,updated_at)
          VALUES(?,'task','owner',?,?,?,?,'race','now','now')", (id, A, project, parent, plan)).unwrap();
    }
    let belongs = |to: Option<&str>| {
        let sql = "UPDATE work_items SET parent_id=? WHERE id=?";
        db.execute(sql, (to, first)).unwrap();
    };
    belongs(Some(race));
    assert!(read(None).is_err());
    belongs(None);
    assert!(read(None).is_ok());
    let cursor = page.earlier.as_ref().unwrap();
    let wrong = DiaryQuery {
        task: Some(other.parse().unwrap()),
        ..query.clone()
    };
    assert!(block_on(pool.diary_page(&reader, &wrong, Some(cursor), NonZeroU32::MIN)).is_err());
    // A fork keeps the boundary its source had, also towards the Bot that asks.
    let inherited = |seq: i64| {
        let sql = "UPDATE agents SET fork_reset_seq=? WHERE id=?";
        assert_eq!(db.execute(sql, (seq, source)).unwrap(), 1);
    };
    inherited(3);
    let hidden = read(Some(cursor)).unwrap();
    assert!(hidden.entries.is_empty());
    inherited(0);
    db.execute(
        "UPDATE work_items SET context_reset_seq=2 WHERE id=?",
        [first],
    )
    .unwrap();
    let next = read(Some(cursor)).unwrap();
    assert_eq!(next.entries[0].id, event(3).id);
    assert!(next.earlier.is_none());
    let object = register_pack(&db, &dir.path().join("space"), "", true);
    let cold = read(Some(cursor)).unwrap();
    assert_eq!(
        cold.entries.iter().map(|row| row.id).collect::<Vec<_>>(),
        [event(3).id]
    );
    assert!(cold.earlier.is_none());
    let hidden = object.with_extension("offline");
    std::fs::rename(&object, &hidden).unwrap();
    for bounds in [
        DiaryQuery {
            after_seq: Some(7),
            ..query.clone()
        },
        DiaryQuery {
            before_seq: Some(1),
            ..query.clone()
        },
    ] {
        assert!(
            block_on(pool.diary_page(&reader, &bounds, None, NonZeroU32::MIN))
                .unwrap()
                .entries
                .is_empty()
        );
    }
    std::fs::rename(hidden, object).unwrap();
    db.execute("DELETE FROM bot_projects WHERE bot_id=?", [A])
        .unwrap();
    assert!(read(Some(cursor)).is_err());
    db.execute("INSERT INTO bot_projects VALUES(?,?,'now')", (A, project))
        .unwrap();
    let policy = block_on(pool.diary_read_policy(&caller, reader.bot)).unwrap();
    assert_eq!(policy.diary_read_grants, [grant]);
    db.execute(
        "UPDATE paired_devices SET scopes_json=? WHERE id=?",
        (&limited, device),
    )
    .unwrap();
    assert!(do_set(&pool, vec![], policy.revision).is_err());
    assert!(block_on(pool.diary_read_policy(&caller, reader.bot)).is_err());
    assert!(read(Some(cursor)).is_ok());
    db.execute(
        "UPDATE paired_devices SET scopes_json=? WHERE id=?",
        (grants.to_string(), device),
    )
    .unwrap();
    do_set(&pool, vec![], policy.revision).unwrap();
    assert!(do_set(&pool, vec![grant], 0).is_err());
    assert!(read(Some(cursor)).is_err());
    do_set(&pool, vec![grant], 2).unwrap();
    db.execute("UPDATE agents SET deleted_at='now' WHERE id=?", [source])
        .unwrap();
    let manage_deleted = serde_json::json!([
        {"permission":"access.manage","target":{"agent":A}},
        {"permission":"access.manage","target":{"agent":source}}
    ]);
    db.execute(
        "UPDATE paired_devices SET scopes_json=? WHERE id=?",
        (manage_deleted.to_string(), device),
    )
    .unwrap();
    do_set(&pool, vec![], 3).unwrap();
    assert_eq!(
        db.query_row("SELECT policy_json FROM agents WHERE id=?", [A], |r| r
            .get::<_, String>(
            0
        ))
        .unwrap(),
        legacy
    );
}

#[test]
fn renewal_requires_the_current_space_run_attempt_and_step_lease() {
    use sei_types::store::LeaseFence;
    let (_dir, pool, db) = setup_with_projects();
    db.execute_batch("INSERT INTO work_items(id,kind,origin_role,title,created_at,updated_at)
        VALUES('wrk_lease','task','owner','lease','now','now');
        INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,initiator_member_id,input_sha256,admitted_at)
        VALUES('run_lease','wrk_lease',1,'{}','trigger','owner','digest','now');
        INSERT INTO run_steps(run_id,step_name,kind,phase,lease_owner,lease_expires_at,fencing_token)
        VALUES('run_lease','verify','verify','running','worker','2099-01-01',3);").unwrap();
    let renew = |fence, at: &str| {
        submit(
            &pool,
            vec![StorageWrite::RenewLease {
                run_id: "run_lease".into(),
                step_name: "verify".into(),
                fence,
                lease_owner: "worker".into(),
                expires_at: at.into(),
            }],
        )
    };
    let one = std::num::NonZeroU64::MIN;
    let two = 2.try_into().unwrap();
    let original = LeaseFence {
        space_generation: one,
        run_generation: one,
        attempt_no: one,
        step_token: 3.try_into().unwrap(),
    };
    assert!(renew(original, "2099-02-01").is_err());
    db.execute(
        "INSERT INTO run_attempts(run_id,attempt_no,generation,reason,started_at)
            VALUES('run_lease',1,1,'first','now')",
        [],
    )
    .unwrap();
    for invalid in ["2099-02-30T12:00:00Z", "2500000", "2099-01-01"] {
        assert!(renew(original, invalid).is_err());
    }
    renew(original, "2099-02-01").unwrap();
    db.execute("UPDATE space_state SET space_generation=2", [])
        .unwrap();
    assert!(renew(original, "2099-03-01").is_err());
    let recovered = LeaseFence {
        space_generation: two,
        ..original
    };
    db.execute("UPDATE runs SET generation=2,attempt_no=2", [])
        .unwrap();
    assert!(renew(recovered, "2099-03-01").is_err());
    assert!(
        renew(
            LeaseFence {
                run_generation: two,
                ..recovered
            },
            "2099-03-01"
        )
        .is_err()
    );
    let current = LeaseFence {
        run_generation: two,
        attempt_no: two,
        ..recovered
    };
    db.execute(
        "UPDATE run_attempts SET ended_at='now' WHERE attempt_no=1",
        [],
    )
    .unwrap();
    assert!(renew(current, "2099-03-01").is_err());
    db.execute(
        "INSERT INTO run_attempts(run_id,attempt_no,generation,reason,started_at)
        VALUES('run_lease',2,2,'retry','now')",
        [],
    )
    .unwrap();
    assert!(
        renew(
            LeaseFence {
                run_generation: one,
                ..current
            },
            "2099-03-01"
        )
        .is_err()
    );
    assert!(
        renew(
            LeaseFence {
                step_token: two,
                ..current
            },
            "2099-03-01"
        )
        .is_err()
    );
    db.execute("UPDATE run_steps SET ended_at='now'", [])
        .unwrap();
    assert!(renew(current, "2099-03-01").is_err());
    db.execute("UPDATE run_steps SET ended_at=NULL,lease_owner='other'", [])
        .unwrap();
    assert!(renew(current, "2099-03-01").is_err());
    db.execute(
        "UPDATE run_steps SET lease_owner='worker',lease_expires_at='2000-01-01'",
        [],
    )
    .unwrap();
    assert!(renew(current, "2099-03-01").is_err());
    db.execute("UPDATE run_steps SET lease_expires_at='2099-02-01'", [])
        .unwrap();
    renew(current, "2099-03-01t15:00:00+15:00").unwrap();
    assert_eq!(
        db.query_row(
            "SELECT lease_expires_at FROM run_steps WHERE run_id='run_lease'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "2099-03-01T00:00:00.000Z"
    );
    db.execute(
        "UPDATE run_attempts SET ended_at='now' WHERE attempt_no=2",
        [],
    )
    .unwrap();
    assert!(renew(current, "2099-04-01").is_err());
    db.execute(
        "UPDATE run_attempts SET ended_at=NULL WHERE attempt_no=2",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE runs SET outcome='completed',ended_at='now' WHERE id='run_lease'",
        [],
    )
    .unwrap();
    assert!(renew(current, "2099-04-01").is_err());
}

const DISPATCH_DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const DISPATCH_BINDING: &str = "psn_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const DISPATCH_QUEUE: &str = "que_01ARZ3NDEKTSV4RRFFQ69G5FAV";

fn create_dispatch_queue(db: &Connection, agent: &str) {
    let (device, binding, queue) = (DISPATCH_DEVICE, DISPATCH_BINDING, DISPATCH_QUEUE);
    let space: String = db
        .query_row("SELECT space_id FROM space_state", [], |r| r.get(0))
        .unwrap();
    let grants = serde_json::json!([{"permission":"workspace.write","target":{"space":space}}]);
    db.execute("INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
        SELECT ?,id,'owner','device','cli','key','owner',?,'local_approval','now' FROM hosts",(device,grants.to_string())).unwrap();
    db.execute("INSERT INTO physical_sessions(id,agent_id,ordinal,provider,native_session_id,created_at,updated_at)
        VALUES(?,?,1,'fixture','native','now','now')",(binding,agent)).unwrap();
    db.execute(
        "UPDATE agents SET active_physical_session_id=? WHERE id=?",
        (binding, agent),
    )
    .unwrap();
    db.execute("INSERT INTO agent_queue_items(id,agent_id,position,channel,origin_device_id,content,created_at,updated_at)
        VALUES(?,?,1,'cli',?,'from queue','now','now')",(queue,agent,device)).unwrap();
}

fn dispatch_batch(expected: ExpectedHead, generation: std::num::NonZeroU64) -> Vec<StorageWrite> {
    use sei_types::store::{DispatchRequest, DispatchTarget};
    vec![
        StorageWrite::Request(sei_types::store::HostOperation {
            id: event(43).id,
            expected,
            method: "queue.dispatch".into(),
            kind: sei_types::store::OperationKind::Dispatch,
            channel: DiaryChannel::Cli,
            occurred_at: event(43).occurred_at,
        }),
        StorageWrite::Dispatch(Box::new(DispatchRequest {
            input_id: event(42).id,
            origin: sei_types::store::InputOrigin::Device(DISPATCH_DEVICE.parse().unwrap()),
            target: DispatchTarget {
                queue_item_id: DISPATCH_QUEUE.parse().unwrap(),
                physical_session_id: DISPATCH_BINDING.parse().unwrap(),
                turn_id: "turn-42".into(),
                space_generation: generation,
                task: None,
            },
        })),
    ]
}

#[test]
fn lost_dispatch_ack_returns_the_same_input_without_delivery_after_restart() {
    let (dir, pool, db) = setup_with_projects();
    let (device, binding, queue) = (DISPATCH_DEVICE, DISPATCH_BINDING, DISPATCH_QUEUE);
    db.execute(
        "UPDATE agents SET bot_role='project_coordinator' WHERE id=?",
        [A],
    )
    .unwrap();
    create_dispatch_queue(&db, A);
    let dispatch = |generation| dispatch_batch(head(A, 1, 0), generation);
    let one = std::num::NonZeroU64::MIN;
    assert_eq!(
        submit(&pool, dispatch(2.try_into().unwrap()))
            .unwrap_err()
            .code,
        sei_types::error::ErrorCode::Conflict
    );
    db.execute_batch("CREATE TRIGGER fail_intent BEFORE INSERT ON timeline_events WHEN NEW.kind='execution.observed'
        BEGIN SELECT RAISE(ABORT,'intent rejected'); END;").unwrap();
    assert!(submit(&pool, dispatch(one)).is_err());
    assert_eq!(
        db.query_row("SELECT count(*) FROM timeline_events", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER fail_intent").unwrap();
    db.execute(
        "UPDATE agent_queue_items SET sender_ref='another member'",
        [],
    )
    .unwrap();
    assert_eq!(
        submit(&pool, dispatch(one)).unwrap_err().code,
        sei_types::error::ErrorCode::ScopeForbidden
    );
    db.execute("UPDATE agent_queue_items SET sender_ref='owner',model_config_json='{}',provider_switch_json='{}'",[]).unwrap();
    assert!(submit(&pool, dispatch(one)).is_err());
    db.execute(
        "UPDATE agent_queue_items SET model_config_json=NULL,provider_switch_json=NULL",
        [],
    )
    .unwrap();
    let first = submit(&pool, dispatch(one)).unwrap();
    assert_eq!(first.delivery.as_deref(), Some("from queue"));
    assert_eq!(first.appended, [event(42).id, event(43).id]);
    let mut generic = event(60);
    generic.actor_kind = ActorKind::System;
    generic.content = serde_json::from_value(serde_json::json!({
        "kind":"execution.observed","payload_json":{"scope":"turn","phase":"dispatch_intent",
        "capture":{"source":"host","completeness":"complete"},"store_operation":{"method":"queue.dispatch"}}})).unwrap();
    assert_eq!(
        submit(
            &pool,
            vec![StorageWrite::Append {
                expected: head(A, 1, 2),
                events: vec![generic]
            }]
        )
        .unwrap_err()
        .code,
        sei_types::error::ErrorCode::InvalidParams
    );
    let stored = pool
        .read_event(A.parse().unwrap(), event(43).id)
        .unwrap()
        .unwrap();
    let sei_types::schema::ReadEvent::Current(intent) = stored else {
        panic!("unknown dispatch")
    };
    let mut projected = serde_json::to_value(&intent).unwrap();
    projected["payload_json"]["store_operation"] = serde_json::json!({"caller":"host"});
    assert!(serde_json::from_value::<sei_types::schema::ReadEvent>(projected).is_err());
    assert_eq!(intent.schema_version, 3);
    assert_eq!(intent.causation_event_id, Some(event(42).id));
    assert_eq!(intent.payload_json["queue_item_id"], queue);
    assert!(intent.payload_json.get("store_operation").is_none());
    assert!(db.query_row("SELECT status='dispatched' AND content IS NULL AND input_event_id=? FROM agent_queue_items",
        [event(42).id.to_string()],|r|r.get::<_,bool>(0)).unwrap());
    assert!(submit(&pool, dispatch(one)).unwrap().delivery.is_none());
    let second_queue = "que_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    db.execute("INSERT INTO agent_queue_items(id,agent_id,position,channel,origin_device_id,content,created_at,updated_at)
        VALUES(?,?,2,'cli',?,'next input','now','now')",(second_queue,A,device)).unwrap();
    let second = |seq| {
        let mut batch = dispatch(one);
        if let StorageWrite::Request(op) = &mut batch[0] {
            op.expected.stream_seq = seq;
            op.id = event(45).id;
        }
        if let StorageWrite::Dispatch(r) = &mut batch[1] {
            r.input_id = event(44).id;
            r.target.queue_item_id = second_queue.parse().unwrap();
            r.target.turn_id = "turn-next".into();
        }
        batch
    };
    assert_eq!(
        submit(&pool, second(2)).unwrap_err().code,
        sei_types::error::ErrorCode::ResyncRequired
    );
    drop(pool);
    db.execute("DELETE FROM rpc_idempotency_receipts", [])
        .unwrap();
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT status FROM agent_queue_items WHERE id=?",
            [second_queue],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "paused"
    );
    use sei_types::store::{DiaryQuery, ModelDiaryReader, TimelineStore};
    let agent = A.parse().unwrap();
    let diary = || {
        block_on(pool.diary_page(
            &ModelDiaryReader {
                bot: agent,
                project: None,
                role: TrustRole::Owner,
                channel: DiaryChannel::Cli,
                patrol: false,
            },
            &DiaryQuery {
                source: agent,
                task: None,
                subagent_key: None,
                after_seq: None,
                before_seq: None,
                from_unix_seconds: None,
                until_unix_seconds: None,
                words: Vec::new(),
            },
            None,
            1.try_into().unwrap(),
        ))
        .unwrap()
        .entries
    };
    assert!(diary().is_empty());
    let confirm = |number, seq, turn: &str| {
        let mut e = event(number);
        e.actor_kind = ActorKind::System;
        e.physical_session_id = Some(binding.parse().unwrap());
        e.turn_id = Some(turn.into());
        e.causation_event_id = Some(event(43).id);
        e.content=serde_json::from_value(serde_json::json!({"kind":"native.confirmed","payload_json":{"evidence":"turn_ack","ranges":[{"segment_id":1,"from_stream_seq":1,"to_stream_seq":2,"mode":"native"}]}})).unwrap();
        StorageWrite::Append {
            expected: head(A, 1, seq),
            events: vec![e],
        }
    };
    submit(&pool, vec![confirm(50, 2, "other-turn")]).unwrap();
    assert!(diary().is_empty());
    submit(&pool, vec![confirm(51, 3, "turn-42")]).unwrap();
    assert_eq!(diary()[0].id, event(42).id);
    db.execute(
        "UPDATE agent_queue_items SET status='pending' WHERE id=?",
        [second_queue],
    )
    .unwrap();
    assert_eq!(
        submit(&pool, second(4)).unwrap_err().code,
        sei_types::error::ErrorCode::Conflict
    );
    let mut settled = event(52);
    settled.actor_kind = ActorKind::System;
    settled.turn_id = Some("turn-42".into());
    settled.physical_session_id = Some(binding.parse().unwrap());
    settled.causation_event_id = Some(event(43).id);
    settled.content=serde_json::from_value(serde_json::json!({"kind":"execution.observed","payload_json":{
        "scope":"turn","phase":"settled","outcome":"succeeded","reason":"terminal response","capture":{"source":"host","completeness":"complete"}}})).unwrap();
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(A, 1, 4),
            events: vec![settled],
        }],
    )
    .unwrap();
    assert_eq!(
        submit(&pool, second(5)).unwrap().delivery.as_deref(),
        Some("next input")
    );
    let retry = submit(&pool, dispatch(one)).unwrap();
    assert_eq!(retry.appended, first.appended);
    assert!(retry.delivery.is_none());
    db.execute("UPDATE paired_devices SET revoked_at='now'", [])
        .unwrap();
    assert_eq!(
        submit(&pool, dispatch(one)).unwrap_err().code,
        sei_types::error::ErrorCode::DeviceRevoked
    );
}

#[test]
fn dispatch_rechecks_the_active_task_binding_and_attempt() {
    use sei_types::{error::ErrorCode, store::DispatchTask};
    let (_dir, pool, db) = setup_with_projects();
    let session = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    let task = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let one = std::num::NonZeroU64::MIN;
    create_delegated_session(&db, session);
    create_dispatch_queue(&db, session);
    let goal = "wrk_01ARZ3NDEKTSV4RRFFQ69G5FAY";
    db.execute("INSERT INTO work_items(id,kind,origin_role,title,created_at,updated_at) VALUES(?,'goal','owner','stop control','now','now')",[goal]).unwrap();
    db.execute("UPDATE agents SET goal_id=? WHERE id=?", (goal, session))
        .unwrap();
    db.execute("INSERT INTO work_items(id,kind,origin_role,owner_agent_id,project_id,bound_agent_id,active_agent_id,goal_id,title,created_at,updated_at)
        VALUES(?,'task','owner',?,'prj_01ARZ3NDEKTSV4RRFFQ69G5FAV',?,?,?,'task','now','now')",(task,A,session,session,goal)).unwrap();
    db.execute("INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,agent_id,initiator_member_id,input_sha256,admitted_at)
        VALUES('run_current',?,1,'{}','go',?,'owner','digest','now')",(task,session)).unwrap();
    db.execute("INSERT INTO run_attempts(run_id,attempt_no,physical_session_id,generation,reason,started_at)
        VALUES('run_current',1,?,1,'first','now')",[DISPATCH_BINDING]).unwrap();
    db.execute(
        "UPDATE agent_queue_items SET target_task_id=? WHERE id=?",
        (task, DISPATCH_QUEUE),
    )
    .unwrap();
    let dispatch = |generation| {
        let mut batch = dispatch_batch(head(session, 3, 0), one);
        let StorageWrite::Dispatch(req) = &mut batch[1] else {
            unreachable!()
        };
        req.target.task = Some(DispatchTask {
            task_id: task.parse().unwrap(),
            run_id: "run_current".into(),
            attempt_no: one,
            generation,
        });
        submit(&pool, batch)
    };
    assert_eq!(
        dispatch(2.try_into().unwrap()).unwrap_err().code,
        ErrorCode::Conflict
    );
    db.execute(
        "UPDATE work_items SET active_agent_id=NULL WHERE id=?",
        [task],
    )
    .unwrap();
    assert_eq!(dispatch(one).unwrap_err().code, ErrorCode::Conflict);
    db.execute(
        "UPDATE work_items SET active_agent_id=? WHERE id=?",
        (session, task),
    )
    .unwrap();
    db.execute("UPDATE physical_sessions SET status='expired'", [])
        .unwrap();
    assert_eq!(dispatch(one).unwrap_err().code, ErrorCode::Conflict);
    db.execute("UPDATE physical_sessions SET status='active'", [])
        .unwrap();
    db.execute("UPDATE work_items SET estop_at='now' WHERE id=?", [goal])
        .unwrap();
    assert_eq!(dispatch(one).unwrap_err().code, ErrorCode::Conflict);
    db.execute("UPDATE work_items SET estop_at=NULL WHERE id=?", [goal])
        .unwrap();
    db.execute(
        "UPDATE work_items SET revision=revision+1 WHERE id=?",
        [task],
    )
    .unwrap();
    assert_eq!(
        dispatch(one).unwrap().delivery.as_deref(),
        Some("from queue")
    );
}

#[test]
fn a_failed_dispatched_turn_pauses_the_queue_once_and_allows_explicit_resume() {
    let (dir, pool, db) = setup_with_projects();
    create_dispatch_queue(&db, A);
    let one = std::num::NonZeroU64::MIN;
    let first = dispatch_batch(head(A, 1, 0), one);
    submit(&pool, first).unwrap();
    let next = "que_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    db.execute("INSERT INTO agent_queue_items(id,agent_id,position,channel,origin_device_id,content,created_at,updated_at)
        VALUES(?,?,2,'cli',?,'next input','now','now')",(next,A,DISPATCH_DEVICE)).unwrap();
    let observation = |id, kind, payload| {
        let mut e = event(id);
        e.actor_kind = ActorKind::System;
        e.physical_session_id = Some(DISPATCH_BINDING.parse().unwrap());
        e.turn_id = Some("turn-42".into());
        e.causation_event_id = Some(event(43).id);
        e.content = serde_json::from_value(serde_json::json!({"kind":kind,"payload_json":payload}))
            .unwrap();
        e
    };
    let evidence = vec![
        observation(
            50,
            "native.confirmed",
            serde_json::json!({"evidence":"turn_ack","ranges":[{"segment_id":1,"from_stream_seq":1,"to_stream_seq":2,"mode":"native"}]}),
        ),
        observation(
            51,
            "execution.observed",
            serde_json::json!({"scope":"turn","phase":"settled","outcome":"failed","reason":"worker reported terminal failure","capture":{"source":"host","completeness":"complete"}}),
        ),
    ];
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(A, 1, 2),
            events: evidence,
        }],
    )
    .unwrap();
    let status = || {
        db.query_row(
            "SELECT status FROM agent_queue_items WHERE id=?",
            [next],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(status(), "paused");
    drop(pool);
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    assert_eq!(status(), "paused");
    db.execute(
        "UPDATE agent_queue_items SET status='pending' WHERE id=? AND status='paused'",
        [next],
    )
    .unwrap();
    let mut second = dispatch_batch(head(A, 1, 4), one);
    let StorageWrite::Request(op) = &mut second[0] else {
        unreachable!()
    };
    op.id = event(60).id;
    let StorageWrite::Dispatch(req) = &mut second[1] else {
        unreachable!()
    };
    req.target.queue_item_id = next.parse().unwrap();
    req.target.turn_id = "next".into();
    req.input_id = event(61).id;
    assert_eq!(
        submit(&pool, second).unwrap().delivery.as_deref(),
        Some("next input")
    );
}

#[test]
fn settled_retry_cannot_pause_a_resumed_item_or_a_different_task() {
    use sei_types::{
        error::ErrorCode,
        schema::ReadEvent,
        store::{PausedQueueAction, StoreCaller},
    };
    let (dir, pool, db) = setup_with_projects();
    create_dispatch_queue(&db, A);
    let next = "que_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    let sibling = "que_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    let one = std::num::NonZeroU64::MIN;
    submit(&pool, dispatch_batch(head(A, 1, 0), one)).unwrap();
    for (id, task) in [(next, None), (sibling, Some("wrk_other"))] {
        db.execute("INSERT INTO agent_queue_items(id,agent_id,position,origin_device_id,target_task_id,content,created_at,updated_at)
            VALUES(?,?,2,?,?,'later','now','now')",(id,A,DISPATCH_DEVICE,task)).unwrap();
    }
    let terminal = |id| {
        let mut e = event(id);
        e.actor_kind = ActorKind::System;
        e.turn_id = Some("turn-42".into());
        e.physical_session_id = Some(DISPATCH_BINDING.parse().unwrap());
        e.causation_event_id = Some(event(43).id);
        e.content=serde_json::from_value(serde_json::json!({"kind":"execution.observed","payload_json":{"scope":"turn","phase":"settled","outcome":"cancelled","reason":"terminal cancellation","capture":{"source":"verifier","completeness":"complete"}}})).unwrap();
        e
    };
    let settlement = |id, seq| {
        vec![StorageWrite::Append {
            expected: head(A, 1, seq),
            events: vec![terminal(id)],
        }]
    };
    let status = |id| {
        db.query_row(
            "SELECT status FROM agent_queue_items WHERE id=?",
            [id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    db.execute("UPDATE space_state SET space_generation=2", [])
        .unwrap();
    assert_eq!(
        submit(&pool, settlement(70, 2)).unwrap_err().code,
        ErrorCode::Conflict
    );
    db.execute("UPDATE space_state SET space_generation=1", [])
        .unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_pause BEFORE INSERT ON timeline_events WHEN NEW.schema_version=4
        BEGIN SELECT RAISE(ABORT,'failed terminal insert'); END;",
    )
    .unwrap();
    assert!(submit(&pool, settlement(70, 2)).is_err());
    assert_eq!(status(next), "pending");
    assert!(
        pool.read_event(A.parse().unwrap(), event(70).id)
            .unwrap()
            .is_none()
    );
    db.execute_batch("DROP TRIGGER fail_pause").unwrap();
    let mut success = terminal(68);
    success.content=serde_json::from_value(serde_json::json!({"kind":"execution.observed","payload_json":{"scope":"turn","phase":"settled","outcome":"succeeded","reason":"terminal success","capture":{"source":"host","completeness":"complete"}}})).unwrap();
    let contradiction = StorageWrite::Append {
        expected: head(A, 1, 2),
        events: vec![success, terminal(69)],
    };
    assert_eq!(
        submit(&pool, vec![contradiction]).unwrap_err().code,
        ErrorCode::Conflict
    );
    assert!(
        pool.read_event(A.parse().unwrap(), event(68).id)
            .unwrap()
            .is_none()
    );
    let original = submit(&pool, settlement(70, 2)).unwrap();
    assert_eq!(status(next), "paused");
    assert_eq!(status(sibling), "pending");
    let Some(ReadEvent::Current(row)) = pool.read_event(A.parse().unwrap(), event(70).id).unwrap()
    else {
        panic!("missing terminal observation")
    };
    assert_eq!(row.schema_version, 4);
    assert_eq!(row.payload_json["outcome"], "cancelled");
    assert!(row.payload_json.get("store_operation").is_none());
    let review = |pool: &StorePool, caller: &StoreCaller, action, seq| {
        let mut result = None;
        block_on(pool.commit_as(
            caller,
            vec![vec![StorageWrite::ReviewPaused {
                expected: head(A, 1, seq),
                item: next.parse().unwrap(),
                task: None,
                action,
            }]],
            |_, r| result = Some(r),
        ))
        .unwrap();
        result.unwrap()
    };
    let owner = StoreCaller::Device {
        id: DISPATCH_DEVICE.parse().unwrap(),
        member_id: "owner".into(),
    };
    assert_eq!(
        review(&pool, &owner, PausedQueueAction::Resume, 3)
            .unwrap_err()
            .code,
        ErrorCode::ResyncRequired
    );
    let mut confirm = terminal(71);
    confirm.content=serde_json::from_value(serde_json::json!({"kind":"native.confirmed","payload_json":{"evidence":"history_readback","ranges":[{"segment_id":1,"from_stream_seq":1,"to_stream_seq":2,"mode":"native"}]}})).unwrap();
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(A, 1, 3),
            events: vec![confirm],
        }],
    )
    .unwrap();
    db.execute(
        "UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01' WHERE idempotency_key=?",
        [event(70).id.to_string()],
    )
    .unwrap();
    assert_eq!(submit(&pool, settlement(70, 2)).unwrap(), original);
    drop(pool);
    db.execute(
        "UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01'",
        [],
    )
    .unwrap();
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    assert_eq!(
        review(&pool, &StoreCaller::Host, PausedQueueAction::Resume, 4)
            .unwrap_err()
            .code,
        ErrorCode::ScopeForbidden
    );
    review(&pool, &owner, PausedQueueAction::Resume, 4).unwrap();
    assert_eq!(submit(&pool, settlement(70, 2)).unwrap(), original);
    assert_eq!(
        submit(&pool, settlement(72, 4)).unwrap_err().code,
        ErrorCode::Conflict
    );
    assert_eq!(status(next), "pending");
    assert_eq!(status(sibling), "pending");
}

#[test]
fn a_pruned_session_root_cannot_be_read_as_empty_or_reused() {
    use sei_store::TimelineStore;
    let (_dir, pool, db) = setup_with_projects();
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    let agent = source.parse().unwrap();
    create_delegated_session(&db, source);
    submit(&pool, vec![append(head(source, 3, 0), &[310])]).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    catalog_first_session_event(&db);
    assert!(
        db.execute("DELETE FROM timeline_events WHERE segment_id=3", [])
            .is_err()
    );
    db.execute("UPDATE agents SET status='archived' WHERE id=?", [source])
        .unwrap();
    assert_eq!(
        db.execute("DELETE FROM timeline_events WHERE segment_id=3", [])
            .unwrap(),
        1
    );
    db.execute_batch("COMMIT").unwrap();
    assert_eq!(
        block_on(pool.segments(agent)).unwrap()[0]
            .bounds
            .through_stream_seq,
        1
    );
    assert!(pool.read_event(agent, event(310).id).is_err());
    assert!(pool.require_writable_stream(agent).is_err());
    assert!(submit(&pool, vec![append(head(source, 3, 0), &[311])]).is_err());
    assert!(
        submit(
            &pool,
            fork_batch(
                StorageWrite::Fork {
                    expected: head(A, 1, 0),
                    child_id: agent,
                    from_segment_id: None,
                    through_stream_seq: 0,
                },
                312
            )
        )
        .is_err()
    );
    submit(&pool, vec![append(head(B, 2, 0), &[313])]).unwrap();
}

fn catalog_first_session_event(db: &Connection) {
    db.execute("INSERT INTO session_seals(seal_id,agent_id,segment_id,first_seq,last_seq,last_stream_seq,
        event_count,step_count,signal_count,blob_key,byte_len,sha256,title,outcome,usage_json,sealed_at)
        SELECT 'sel_session',agent_id,segment_id,seq,seq,stream_seq,1,0,0,'seals/' || substr(content_sha256,1,2) || '/' || substr(content_sha256,3,2) || '/' || content_sha256 || '.zst',1,content_sha256,
               'archived','completed','{}','now' FROM timeline_events WHERE segment_id=3 AND stream_seq=1", []).unwrap();
}

#[test]
fn live_fork_protects_shared_hot_events_and_purge_hides_their_content() {
    let (_dir, pool, db) = setup_with_projects();
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    create_delegated_session(&db, source);
    let agent = source.parse().unwrap();
    let child = B.parse().unwrap();
    submit(&pool, vec![append(head(source, 3, 0), &[314])]).unwrap();
    submit(
        &pool,
        fork_batch(
            StorageWrite::Fork {
                expected: head(source, 3, 1),
                child_id: child,
                from_segment_id: None,
                through_stream_seq: 1,
            },
            315,
        ),
    )
    .unwrap();
    catalog_first_session_event(&db);
    db.execute("UPDATE agents SET status='archived' WHERE id=?", [source])
        .unwrap();
    assert!(
        db.execute(
            "DELETE FROM timeline_events WHERE id=?",
            [event(314).id.to_string()]
        )
        .is_err()
    );
    assert!(matches!(
        pool.read_event(child, event(314).id),
        Err(sei_store::sqlite::StoreError::SealedHistoryUnavailable)
    ));
    db.execute("UPDATE session_seals SET title='',purged_at='now'", [])
        .unwrap();
    for reader in [agent, child] {
        assert!(matches!(
            pool.read_event(reader, event(314).id),
            Err(sei_store::sqlite::StoreError::Purged)
        ));
    }
}

#[test]
fn unsupported_retry_requires_reconciliation_and_preserves_the_original_input() {
    use sei_types::error::ErrorCode;
    let (_dir, pool, db) = setup_with_projects();
    create_dispatch_queue(&db, A);
    let one = std::num::NonZeroU64::MIN;
    submit(&pool, dispatch_batch(head(A, 1, 0), one)).unwrap();
    let mut report = event(300);
    report.actor_kind = ActorKind::System;
    report.physical_session_id = Some(DISPATCH_BINDING.parse().unwrap());
    report.causation_event_id = Some(event(43).id);
    report.turn_id = Some("turn-42".into());
    report.content=serde_json::from_value(serde_json::json!({"kind":"execution.observed","payload_json":{
        "scope":"turn","phase":"reconciled","outcome":"not_run","reason":"driver did not observe execution",
        "capture":{"source":"host","completeness":"complete"}}})).unwrap();
    submit(
        &pool,
        vec![StorageWrite::Append {
            expected: head(A, 1, 2),
            events: vec![report],
        }],
    )
    .unwrap();
    let batch = retry_batch(301, 3);
    assert_eq!(
        submit(&pool, batch).unwrap_err().code,
        ErrorCode::ResyncRequired
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM timeline_events", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
}

fn retry_batch(id: usize, seq: i64) -> Vec<StorageWrite> {
    use sei_types::store::{OperationKind, RetryEvidenceRefs, RetryRequest};
    let mut parts = dispatch_batch(head(A, 1, seq), std::num::NonZeroU64::MIN).into_iter();
    let Some(StorageWrite::Request(mut op)) = parts.next() else {
        unreachable!()
    };
    let Some(StorageWrite::Dispatch(request)) = parts.next() else {
        unreachable!()
    };
    op.id = event(id).id;
    op.kind = OperationKind::RetryDispatch;
    op.method = "queue.retry".into();
    vec![
        StorageWrite::Request(op),
        StorageWrite::RetryDispatch(Box::new(RetryRequest {
            dispatch: *request,
            previous_attempt: event(43).id,
            evidence: RetryEvidenceRefs {
                nonconsumption: [1; 32],
                fence: [2; 32],
                inventory: [3; 32],
            },
        })),
    ]
}

// The provider journal fixture is independent of the submitted evidence references.
struct FixtureJournal;
impl sei_store::sqlite::RetryEvidenceSource for FixtureJournal {
    fn closed_attempt(
        &self,
        space: sei_types::id::SpaceId,
        agent: AgentId,
        attempt: EventId,
    ) -> Option<sei_store::sqlite::ClosedAttempt> {
        use sei_store::sqlite::{ClosedAttempt, JournalRecord};
        let recorded_space = "spc_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        if space != recorded_space
            || agent != A.parse().unwrap()
            || ![event(43).id, event(301).id].contains(&attempt)
        {
            return None;
        }
        Some(ClosedAttempt {
            space: recorded_space,
            agent: A.parse().unwrap(),
            attempt,
            input: event(42).id,
            provider: "fixture".into(),
            billing: sei_store::sqlite::RetryBilling::ApiKey {
                account_ref: "fixture-key".into(),
                fingerprint: "fixture-account".into(),
            },
            target: sei_types::store::DispatchTarget {
                queue_item_id: DISPATCH_QUEUE.parse().unwrap(),
                physical_session_id: DISPATCH_BINDING.parse().unwrap(),
                turn_id: if attempt == event(43).id {
                    "turn-42"
                } else {
                    "new-turn"
                }
                .into(),
                space_generation: std::num::NonZeroU64::MIN,
                task: None,
            },
            fence: JournalRecord {
                position: 1.try_into().unwrap(),
                digest: [if attempt == event(43).id { 2 } else { 5 }; 32],
            },
            nonconsumption: JournalRecord {
                position: 2.try_into().unwrap(),
                digest: [if attempt == event(43).id { 1 } else { 4 }; 32],
            },
            inventory: JournalRecord {
                position: 3.try_into().unwrap(),
                digest: [if attempt == event(43).id { 3 } else { 6 }; 32],
            },
            effects: [("outbox-1".into(), "a".repeat(64))].into(),
        })
    }
}

#[test]
fn verified_retries_have_one_successor_and_never_redeliver_on_replay() {
    use sei_types::error::ErrorCode;
    let (dir, pool, db) = setup_with_projects();
    let pool = pool.with_retry_evidence("fixture".into(), std::sync::Arc::new(FixtureJournal));
    create_dispatch_queue(&db, A);
    db.execute(
        "UPDATE physical_sessions SET account_ref='fixture-key' WHERE id=?",
        [DISPATCH_BINDING],
    )
    .unwrap();
    submit(
        &pool,
        dispatch_batch(head(A, 1, 0), std::num::NonZeroU64::MIN),
    )
    .unwrap();
    let retry = |id| submit(&pool, retry_batch(id, 2));
    assert_eq!(retry(301).unwrap_err().code, ErrorCode::ResyncRequired);
    db.execute("INSERT INTO effect_receipts(id,operation_id,agent_id,action,destination,request_sha256,payload_json,state,created_at,updated_at)
        VALUES('eff_1','outbox-1',?,'publish','channel',?,'{}','unknown','now','now')",(A,"a".repeat(64))).unwrap();
    assert_eq!(retry(301).unwrap_err().code, ErrorCode::ResyncRequired);
    db.execute("UPDATE effect_receipts SET state='withdrawn'", [])
        .unwrap();
    db.execute("UPDATE agents SET context_reset_seq=1 WHERE id=?", [A])
        .unwrap();
    assert_eq!(retry(301).unwrap_err().code, ErrorCode::ResyncRequired);
    db.execute("UPDATE agents SET context_reset_seq=0 WHERE id=?", [A])
        .unwrap();
    db.execute("INSERT INTO effect_receipts(id,operation_id,agent_id,action,destination,request_sha256,payload_json,state,created_at,updated_at)
        VALUES('eff_old','prior-completed',?,'publish','channel',?,'{}','sent','now','now')",(A,"b".repeat(64))).unwrap();
    let mut tampered = retry_batch(301, 2);
    if let StorageWrite::RetryDispatch(r) = &mut tampered[1] {
        r.evidence.inventory = [7; 32];
    }
    assert_eq!(
        submit(&pool, tampered).unwrap_err().code,
        ErrorCode::ResyncRequired
    );
    db.execute(
        "INSERT INTO budget_ledgers VALUES('api_key_daily','fixture-account',date('now'),2,2,0,'now')",
        [],
    )
    .unwrap();
    assert_eq!(retry(301).unwrap_err().code, ErrorCode::BudgetExceeded);
    db.execute("UPDATE budget_ledgers SET limit_microusd=3", [])
        .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let compete = |id| {
        barrier.wait();
        (id, retry(id))
    };
    let contenders = std::thread::scope(|s| {
        let a = s.spawn(|| compete(301));
        let b = compete(302);
        [a.join().unwrap(), b]
    });
    let mut winners = Vec::new();
    for (id, result) in contenders {
        match result {
            Ok(receipt) => {
                assert_eq!(receipt.appended, [event(id).id]);
                assert_eq!(receipt.delivery.as_deref(), Some("from queue"));
                winners.push(id);
            }
            Err(err) => assert_eq!(err.code, ErrorCode::Conflict),
        }
    }
    assert_eq!(winners.len(), 1);
    let id = winners[0];
    let projected = pool
        .read_event(A.parse().unwrap(), event(id).id)
        .unwrap()
        .unwrap();
    let sei_types::schema::ReadEvent::Current(row) = projected else {
        panic!("unknown retry")
    };
    assert_eq!(row.schema_version, 5);
    assert_eq!(
        row.payload_json["previous_attempt"],
        event(43).id.to_string()
    );
    assert!(row.payload_json.get("store_operation").is_none());
    assert!(retry(id).unwrap().delivery.is_none());
    db.execute(
        "UPDATE rpc_idempotency_receipts SET expires_at='2000-01-01'",
        [],
    )
    .unwrap();
    assert!(retry(id).unwrap().delivery.is_none());
    let next = "que_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    db.execute("INSERT INTO agent_queue_items(id,agent_id,position,channel,origin_device_id,content,created_at,updated_at)
        VALUES(?,?,2,'cli',?,'next','now','now')",(next,A,DISPATCH_DEVICE)).unwrap();
    let observation = |number, cause, terminal| {
        let mut e = event(number);
        e.actor_kind = ActorKind::System;
        e.turn_id = Some("turn-42".into());
        e.physical_session_id = Some(DISPATCH_BINDING.parse().unwrap());
        e.causation_event_id = Some(event(cause).id);
        e.content=serde_json::from_value(if terminal {serde_json::json!({"kind":"execution.observed","payload_json":{
            "scope":"turn","phase":"settled","outcome":"failed","reason":"native terminal receipt","capture":{"source":"host","completeness":"complete"}}})}
            else {serde_json::json!({"kind":"native.confirmed","payload_json":{"evidence":"turn_ack","ranges":[
                {"segment_id":1,"from_stream_seq":1,"to_stream_seq":2,"mode":"native"}]}})}).unwrap();
        e
    };
    let observe = |seq, e| {
        vec![StorageWrite::Append {
            expected: head(A, 1, seq),
            events: vec![e],
        }]
    };
    submit(&pool, observe(3, observation(304, 43, false))).unwrap();
    assert_eq!(
        submit(&pool, observe(4, observation(305, 43, true)))
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    drop(pool);
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    let status = || {
        db.query_row(
            "SELECT status FROM agent_queue_items WHERE id=?",
            [next],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(status(), "paused");
    db.execute(
        "UPDATE agent_queue_items SET status='pending' WHERE id=?",
        [next],
    )
    .unwrap();
    submit(&pool, observe(4, observation(306, id, false))).unwrap();
    submit(&pool, observe(5, observation(307, id, true))).unwrap();
    assert_eq!(status(), "paused");
    let replay = submit(&pool, retry_batch(id, 2)).unwrap();
    assert_eq!(replay.appended, [event(id).id]);
    assert!(replay.delivery.is_none());
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM timeline_events WHERE kind='message.user'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    db.execute("UPDATE paired_devices SET revoked_at='now'", [])
        .unwrap();
    assert_eq!(
        submit(&pool, retry_batch(id, 2)).unwrap_err().code,
        ErrorCode::DeviceRevoked
    );
}

#[test]
fn a_late_consumption_receipt_for_an_ancestor_blocks_the_next_retry() {
    for late_receipt in [false, true] {
        let (_dir, pool, db) = setup_with_projects();
        let pool = pool.with_retry_evidence("fixture".into(), std::sync::Arc::new(FixtureJournal));
        create_dispatch_queue(&db, A);
        db.execute(
            "UPDATE physical_sessions SET account_ref='fixture-key' WHERE id=?",
            [DISPATCH_BINDING],
        )
        .unwrap();
        db.execute("INSERT INTO effect_receipts(id,operation_id,agent_id,action,destination,request_sha256,payload_json,state,created_at,updated_at)
            VALUES('eff_1','outbox-1',?,'publish','channel',?,'{}','withdrawn','now','now')",(A,"a".repeat(64))).unwrap();
        submit(
            &pool,
            dispatch_batch(head(A, 1, 0), std::num::NonZeroU64::MIN),
        )
        .unwrap();
        let mut first = retry_batch(301, 2);
        if let StorageWrite::RetryDispatch(req) = &mut first[1] {
            req.dispatch.target.turn_id = "new-turn".into();
        }
        submit(&pool, first).unwrap();
        if late_receipt {
            let mut ack = event(309);
            ack.actor_kind = ActorKind::System;
            ack.physical_session_id = Some(DISPATCH_BINDING.parse().unwrap());
            ack.turn_id = Some("turn-42".into());
            ack.causation_event_id = Some(event(43).id);
            ack.content=serde_json::from_value(serde_json::json!({"kind":"native.confirmed","payload_json":{
                "evidence":"turn_ack","ranges":[{"segment_id":1,"from_stream_seq":1,"to_stream_seq":1,"mode":"native"}]}})).unwrap();
            submit(
                &pool,
                vec![StorageWrite::Append {
                    expected: head(A, 1, 3),
                    events: vec![ack],
                }],
            )
            .unwrap();
        }
        let mut next = retry_batch(303, if late_receipt { 4 } else { 3 });
        if let StorageWrite::RetryDispatch(req) = &mut next[1] {
            req.previous_attempt = event(301).id;
            req.evidence = sei_types::store::RetryEvidenceRefs {
                nonconsumption: [4; 32],
                fence: [5; 32],
                inventory: [6; 32],
            };
            req.dispatch.target.turn_id = "third-turn".into();
        }
        let outcome = submit(&pool, next);
        if late_receipt {
            assert_eq!(
                outcome.unwrap_err().code,
                sei_types::error::ErrorCode::ResyncRequired
            );
        } else {
            assert_eq!(outcome.unwrap().appended, [event(303).id]);
        }
    }
}

#[test]
fn a_hot_suffix_remains_readable_beyond_an_unavailable_seal() {
    use sei_store::TimelineStore;
    use sei_types::error::ErrorCode;
    let (_dir, pool, db) = setup_with_projects();
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    let agent = source.parse().unwrap();
    create_delegated_session(&db, source);
    for (seq, id) in [(0, 401), (1, 402), (2, 403)] {
        submit(&pool, vec![append(head(source, 3, seq), &[id])]).unwrap();
    }
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    catalog_first_session_event(&db);
    db.execute("UPDATE agents SET status='archived' WHERE id=?", [source])
        .unwrap();
    db.execute(
        "DELETE FROM timeline_events WHERE segment_id=3 AND stream_seq=1",
        [],
    )
    .unwrap();
    db.execute_batch("COMMIT").unwrap();
    let path = block_on(pool.segments(agent)).unwrap();
    let read = |after| block_on(pool.read_page(agent, &path[0], after, std::num::NonZeroU32::MIN));
    assert_eq!(read(0).unwrap_err().code, ErrorCode::ResyncRequired);
    assert!(
        matches!(&read(2).unwrap()[..],[sei_types::schema::ReadEvent::Current(e)] if e.id==event(403).id)
    );
    db.execute("UPDATE session_seals SET title='',purged_at='now'", [])
        .unwrap();
    assert_eq!(read(0).unwrap_err().code, ErrorCode::ScopeForbidden);
    assert_eq!(read(2).unwrap().len(), 1);
}

#[test]
fn a_registered_cold_batch_remains_readable_after_pruning() {
    use sei_store::TimelineStore;
    let (dir, pool, db) = setup_with_projects();
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    create_delegated_session(&db, source);
    submit(&pool, vec![append(head(source, 3, 0), &[410, 411])]).unwrap();
    let agent = source.parse().unwrap();
    let path = register_pack(&db, &dir.path().join("space"), "", true);
    let segments = block_on(pool.segments(agent)).unwrap();
    let page = || block_on(pool.read_page(agent, &segments[0], 0, std::num::NonZeroU32::MIN));
    assert_eq!(page().unwrap().len(), 2);
    let whole = block_on(sei_store::NativeStore::conversation(&pool, agent)).unwrap();
    assert_eq!(whole.events.len(), 2, "{:?}", whole.loss);
    assert!(
        matches!(pool.read_event(agent,event(411).id).unwrap(),Some(sei_types::schema::ReadEvent::Current(e)) if e.id==event(411).id)
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM timeline_events WHERE segment_id=3",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        page().unwrap_err().code,
        sei_types::error::ErrorCode::ResyncRequired
    );
}

#[test]
fn cold_reads_validate_the_entire_registered_batch_before_projection() {
    use sei_store::TimelineStore;
    use sei_types::error::ErrorCode;
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    for (change, prune) in [
        ("", false),
        (
            "UPDATE pack.timeline_events SET batch_request_sha256=zeroblob(32) WHERE stream_seq=1",
            false,
        ),
        ("INSERT INTO pack.seal_header VALUES(1)", true),
        ("PRAGMA pack.user_version=2", true),
        ("UPDATE pack.timeline_events SET codec=254", true),
        (
            "UPDATE pack.timeline_events SET id=(SELECT min(id) FROM pack.timeline_events)",
            true,
        ),
        (
            "UPDATE pack.timeline_events SET batch_request_sha256=x'01' WHERE stream_seq=1",
            true,
        ),
        (
            "ALTER TABLE pack.timeline_events ADD COLUMN unexpected TEXT",
            true,
        ),
        (
            "UPDATE pack.timeline_events SET batch_end_stream_seq=3 WHERE stream_seq=1",
            true,
        ),
        (
            "UPDATE pack.timeline_events SET agent_id='other' WHERE stream_seq=2",
            true,
        ),
        (
            "UPDATE pack.timeline_events SET id=(SELECT id FROM main.timeline_events WHERE segment_id=1) WHERE stream_seq=1",
            true,
        ),
    ] {
        let (dir, pool, db) = setup_with_projects();
        create_delegated_session(&db, source);
        submit(&pool, vec![append(head(A, 1, 0), &[412])]).unwrap();
        submit(&pool, vec![append(head(source, 3, 0), &[410, 411])]).unwrap();
        let path = register_pack(&db, &dir.path().join("space"), change, prune);
        let agent = source.parse().unwrap();
        let segments = block_on(pool.segments(agent)).unwrap();
        let read = || block_on(pool.read_page(agent, &segments[0], 0, std::num::NonZeroU32::MIN));
        if !change.is_empty() {
            assert_eq!(read().unwrap_err().code, ErrorCode::Internal, "{change}");
            assert!(pool.read_event(agent, event(411).id).is_err(), "{change}");
            continue;
        }
        let page = read().unwrap();
        assert_eq!(page.len(), 2);
        assert!(
            matches!(&page[0],sei_types::schema::ReadEvent::Current(row) if row.id==event(410).id)
        );
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read().unwrap_err().code, ErrorCode::Internal);
        std::fs::remove_file(path).unwrap();
        assert_eq!(read().unwrap_err().code, ErrorCode::ResyncRequired);
        db.execute("UPDATE session_seals SET title='',purged_at='now'", [])
            .unwrap();
        assert_eq!(read().unwrap_err().code, ErrorCode::ScopeForbidden);
    }
}

#[test]
fn a_newer_sealed_event_is_returned_opaque() {
    let (dir, pool, db) = setup_with_projects();
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    create_delegated_session(&db, source);
    let id = event(413).id;
    db.execute("INSERT INTO timeline_events(id,schema_version,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
        VALUES(?,99,3,1,1,?,'cli','owner','system','future.kind','[1,2]','digest','now')",(id.to_string(),source)).unwrap();
    register_pack(&db, &dir.path().join("space"), "", true);
    let agent = source.parse().unwrap();
    assert!(
        matches!(pool.read_event(agent,id).unwrap(),Some(sei_types::schema::ReadEvent::Newer(json)) if json["payload_json"]==serde_json::json!([1,2]))
    );
    assert!(pool.require_writable_stream(agent).is_err());
}

#[test]
fn a_page_does_not_require_the_next_archive_before_its_cursor_reaches_it() {
    use sei_store::TimelineStore;
    let (_dir, pool, db) = setup_with_projects();
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    create_delegated_session(&db, source);
    for (pos, id) in [(0, 421), (1, 422), (2, 423)] {
        submit(&pool, vec![append(head(source, 3, pos), &[id])]).unwrap();
    }
    db.execute_batch(
        "BEGIN IMMEDIATE; UPDATE agents SET status='archived' WHERE head_segment_id=3",
    )
    .unwrap();
    db.execute("INSERT INTO session_seals(seal_id,agent_id,segment_id,first_seq,last_seq,last_stream_seq,event_count,step_count,signal_count,blob_key,byte_len,sha256,title,outcome,usage_json,sealed_at)
        SELECT 'sel_missing',agent_id,3,seq,seq,2,1,0,0,'seals/' || substr(content_sha256,1,2) || '/' || substr(content_sha256,3,2) || '/' || content_sha256 || '.zst',1,content_sha256,'archive','completed','{}','now'
        FROM timeline_events WHERE segment_id=3 AND stream_seq=2",[]).unwrap();
    db.execute_batch("DELETE FROM timeline_events WHERE segment_id=3 AND stream_seq=2; COMMIT;")
        .unwrap();
    let agent = source.parse().unwrap();
    let path = block_on(pool.segments(agent)).unwrap();
    let page = |after| block_on(pool.read_page(agent, &path[0], after, std::num::NonZeroU32::MIN));
    assert!(
        matches!(&page(0).unwrap()[..],[sei_types::schema::ReadEvent::Current(row)] if row.id==event(421).id)
    );
    assert_eq!(
        page(1).unwrap_err().code,
        sei_types::error::ErrorCode::ResyncRequired
    );
}

#[test]
fn an_inconsistent_purged_catalog_cannot_expose_a_surviving_hot_row() {
    use sei_store::TimelineStore;
    let (_dir, pool, db) = setup_with_projects();
    let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    create_delegated_session(&db, source);
    submit(&pool, vec![append(head(source, 3, 0), &[430])]).unwrap();
    db.execute("INSERT INTO session_seals(seal_id,agent_id,segment_id,first_seq,last_seq,last_stream_seq,event_count,step_count,signal_count,blob_key,byte_len,sha256,title,outcome,usage_json,sealed_at,purged_at)
        SELECT 'sel_old',agent_id,3,seq,seq,1,0,0,0,'missing',1,content_sha256,'','completed','{}','now','now'
        FROM timeline_events WHERE segment_id=3",[]).unwrap();
    let agent = source.parse().unwrap();
    let path = block_on(pool.segments(agent)).unwrap();
    assert_eq!(
        block_on(pool.read_page(agent, &path[0], 0, std::num::NonZeroU32::MIN))
            .unwrap_err()
            .code,
        sei_types::error::ErrorCode::ScopeForbidden
    );
}

mod purge {
    use super::*;
    use sei_store::PurgeStore;
    use sei_types::{
        error::{ErrorCode, SeiError},
        store::{PurgeReceipt, PurgeRequest, PurgeReview, PurgeTarget, StoreCaller},
    };

    fn preview(
        pool: &StorePool,
        caller: &StoreCaller,
        target: &PurgeTarget,
    ) -> Result<PurgeReview, SeiError> {
        block_on(pool.purge_preview(caller, target))
    }

    fn purge(
        pool: &StorePool,
        caller: &StoreCaller,
        request: &PurgeRequest,
    ) -> Result<PurgeReceipt, SeiError> {
        block_on(pool.purge(caller, request))
    }

    fn collect(pool: &StorePool) -> bool {
        block_on(pool.collect_purges()).unwrap()
    }
    use std::fs;

    const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const MARKER: &str = "PURGE-MARKER-6b1e0c4f";

    fn owner() -> StoreCaller {
        StoreCaller::Device {
            id: DEVICE.parse().unwrap(),
            member_id: "owner".into(),
        }
    }

    fn grant(db: &Connection, grants: serde_json::Value) {
        db.execute(
            "UPDATE paired_devices SET scopes_json=? WHERE id=?",
            (grants.to_string(), DEVICE),
        )
        .unwrap();
    }

    fn purge_grants(agents: &[&str]) -> serde_json::Value {
        agents
            .iter()
            .map(|a| serde_json::json!({"permission":"history.purge","target":{"agent":a}}))
            .collect()
    }

    /// A owns a secret at stream position 2. B forks A through it, so both read it.
    fn shared_secret() -> (tempfile::TempDir, StorePool, Connection, EventId) {
        let (dir, pool, db) = setup_with_projects();
        db.execute("INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
            VALUES(?,'hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','owner','phone','ios','key','owner','[]','local_approval','now')", [DEVICE]).unwrap();
        let mut secret = event(2);
        if let EventContent::User(message) = &mut secret.content {
            message.content.text = MARKER.into();
        }
        let id = secret.id;
        submit(
            &pool,
            vec![StorageWrite::Append {
                expected: head(A, 1, 0),
                events: vec![event(1), secret],
            }],
        )
        .unwrap();
        submit(
            &pool,
            fork_batch(
                StorageWrite::Fork {
                    expected: head(A, 1, 2),
                    child_id: B.parse().unwrap(),
                    from_segment_id: None,
                    through_stream_seq: 2,
                },
                90,
            ),
        )
        .unwrap();
        (dir, pool, db, id)
    }

    fn payload(db: &Connection, id: EventId) -> (i64, String) {
        db.query_row(
            "SELECT codec,payload_json FROM timeline_events WHERE id=?",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn code<T: std::fmt::Debug>(r: Result<T, SeiError>) -> ErrorCode {
        r.unwrap_err().code
    }

    fn contains(path: &std::path::Path, marker: &str) -> bool {
        fs::read(path)
            .is_ok_and(|bytes| bytes.windows(marker.len()).any(|w| w == marker.as_bytes()))
    }

    #[test]
    fn purge_needs_an_explicit_grant_for_every_reader_and_the_reviewed_scope() {
        let (dir, pool, db, id) = shared_secret();
        let target = PurgeTarget::Event {
            agent: A.parse().unwrap(),
            event: id,
        };
        // Neither management nor write access implies purge, and the fork B also reads the event.
        grant(
            &db,
            serde_json::json!([{"permission":"workspace.manage","target":{"agent":A}},{"permission":"workspace.write","target":{"agent":A}}]),
        );
        assert_eq!(
            code(preview(&pool, &owner(), &target)),
            ErrorCode::ScopeForbidden
        );
        grant(&db, purge_grants(&[A]));
        assert_eq!(
            code(preview(&pool, &owner(), &target)),
            ErrorCode::ScopeForbidden
        );
        assert_eq!(
            code(preview(&pool, &StoreCaller::Host, &target)),
            ErrorCode::ScopeForbidden
        );
        grant(&db, purge_grants(&[A, B]));
        let review = preview(&pool, &owner(), &target).unwrap();
        let request = |key: &str, digest: &str| PurgeRequest {
            target: target.clone(),
            idempotency_key: key.into(),
            confirmed_scope_sha256: digest.into(),
            grant: None,
            vendor_copies: false,
        };
        assert_eq!(
            code(purge(&pool, &owner(), &request("k1", "stale"))),
            ErrorCode::Conflict
        );
        assert_eq!(payload(&db, id).0, 0);

        let receipt = purge(&pool, &owner(), &request("k1", &review.scope_sha256)).unwrap();
        assert_eq!(receipt.order, 1);
        assert_eq!(payload(&db, id), (254, "{}".into()));
        let manifest = dir.path().join("space/purge/00000000000000000001.json");
        assert!(!contains(&manifest, MARKER));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&manifest).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            purge(&pool, &owner(), &request("k1", &review.scope_sha256)).unwrap(),
            receipt
        );

        // A new reader after the review changes the scope and needs a fresh confirmation.
        db.execute_batch("INSERT INTO segments(segment_id,segment_uuid,parent_id,base_seq,created_at) VALUES(9,'nine',1,2,'now');
            INSERT INTO segment_paths VALUES(9,1,2),(9,9,NULL);
            INSERT INTO agents(id,kind,head_segment_id,path_version,title,model_config_json,created_at,updated_at)
            VALUES('agt_01ARZ3NDEKTSV4RRFFQ69G5FB0','bot',9,1,'c','{}','now','now');").unwrap();
        assert_eq!(
            code(purge(&pool, &owner(), &request("k1", &review.scope_sha256))),
            ErrorCode::ScopeForbidden
        );
        grant(&db, purge_grants(&[A, B, "agt_01ARZ3NDEKTSV4RRFFQ69G5FB0"]));
        assert_eq!(
            code(purge(&pool, &owner(), &request("k1", &review.scope_sha256))),
            ErrorCode::Conflict
        );
        let changed = preview(&pool, &owner(), &target).unwrap();
        assert_ne!(changed.scope_sha256, review.scope_sha256);
        assert_eq!(
            code(purge(
                &pool,
                &owner(),
                &request("k1", &changed.scope_sha256)
            )),
            ErrorCode::ConflictIdempotency
        );
        db.execute("UPDATE paired_devices SET revoked_at='now'", [])
            .unwrap();
        assert_eq!(
            code(purge(&pool, &owner(), &request("k1", &review.scope_sha256))),
            ErrorCode::DeviceRevoked
        );
    }

    #[test]
    fn the_person_at_this_machine_purges_with_a_permission_for_exactly_that_and_once() {
        let (dir, pool, db, id) = shared_secret();
        // Without any device to ask.
        db.execute("DELETE FROM paired_devices", []).unwrap();
        let uid = sei_store::sqlite::local_user();
        let me = StoreCaller::Local { uid };
        let of = |event| PurgeTarget::Event {
            agent: A.parse().unwrap(),
            event,
        };
        let target = of(id);
        let allow = |who: &StoreCaller, digest: &str| {
            block_on(pool.allow_purge(who, &target, digest, false))
        };
        let review = preview(&pool, &me, &target).unwrap();
        let digest = review.scope_sha256.as_str();
        let other = StoreCaller::Local {
            uid: uid.wrapping_add(1),
        };
        assert_eq!(
            code(preview(&pool, &other, &target)),
            ErrorCode::ScopeForbidden
        );
        // Neither the host itself, nor a device, nor another person can permit it.
        for who in [&StoreCaller::Host, &owner(), &other] {
            assert_eq!(code(allow(who, digest)), ErrorCode::ScopeForbidden);
        }
        assert_eq!(code(allow(&me, "stale")), ErrorCode::Conflict);
        let request = |key: &str, grant: Option<&str>| PurgeRequest {
            target: target.clone(),
            idempotency_key: key.into(),
            confirmed_scope_sha256: digest.into(),
            grant: grant.map(str::to_owned),
            vendor_copies: false,
        };
        let refused = |request: &PurgeRequest| {
            let e = purge(&pool, &me, request).unwrap_err();
            assert_eq!(e.code, ErrorCode::ScopeForbidden, "{e:?}");
            assert_eq!(payload(&db, id).0, 0);
        };
        // To look and to confirm is not to permit.
        refused(&request("k", None));
        let first = event(1).id;
        let seen = preview(&pool, &me, &of(first)).unwrap().scope_sha256;
        let elsewhere = block_on(pool.allow_purge(&me, &of(first), &seen, false)).unwrap();
        refused(&request("k", Some(&elsewhere.id)));
        let grant = allow(&me, digest).unwrap();
        for (set, back) in [
            ("expires_at='2026-01-01T00:00:00.000Z'", "expires_at='9'"),
            (
                "space_id='another'",
                "space_id=(SELECT space_id FROM space_state)",
            ),
            (
                "local_uid=(local_uid+1)%4294967296",
                "local_uid=(local_uid+4294967295)%4294967296",
            ),
        ] {
            let change = |what: &str| {
                db.execute(
                    &format!("UPDATE purge_grants SET {what} WHERE id=?"),
                    [&grant.id],
                )
                .unwrap()
            };
            change(set);
            refused(&request("k", Some(&grant.id)));
            change(back);
        }
        // Somebody can read it now who could not when it was permitted.
        db.execute_batch("INSERT INTO segments(segment_id,segment_uuid,parent_id,base_seq,created_at) VALUES(9,'nine',1,2,'now');
            INSERT INTO segment_paths VALUES(9,1,2),(9,9,NULL);
            INSERT INTO agents(id,kind,head_segment_id,path_version,title,model_config_json,created_at,updated_at)
            VALUES('agt_01ARZ3NDEKTSV4RRFFQ69G5FB0','bot',9,1,'c','{}','now','now');").unwrap();
        let asked = request("k", Some(&grant.id));
        assert_eq!(code(purge(&pool, &me, &asked)), ErrorCode::Conflict);
        // It says nothing about the harnesses' own records, so it does not permit to delete them.
        let more = PurgeRequest {
            vendor_copies: true,
            ..asked.clone()
        };
        let gone = |gone: &str| {
            db.execute(
                &format!(
                    "UPDATE agents SET deleted_at={gone} WHERE id='agt_01ARZ3NDEKTSV4RRFFQ69G5FB0'"
                ),
                [],
            )
            .unwrap()
        };
        gone("'now'");
        refused(&more);
        let twin = allow(&me, digest).unwrap();
        // It does not begin what it could not finish: the database is rewritten afterwards.
        // Such a file takes no room on Unix alone.
        #[cfg(unix)]
        {
            let space = dir.path().join("space");
            let file = fs::File::options().write(true).open(space.join("sei.db"));
            let file = file.unwrap();
            let size = file.metadata().unwrap().len();
            file.set_len(size + (1 << 42)).unwrap();
            let full = purge(&pool, &me, &asked);
            file.set_len(size).unwrap();
            assert_eq!(code(full), ErrorCode::Internal);
        }
        // Nor does a request that could not be recorded use up its permission.
        #[cfg(unix)]
        {
            let records = dir.path().join("space/purge");
            use std::os::unix::fs::PermissionsExt;
            let mode = |mode| fs::set_permissions(&records, fs::Permissions::from_mode(mode));
            fs::create_dir(&records).unwrap();
            mode(0o500).unwrap();
            purge(&pool, &me, &asked).unwrap_err();
            mode(0o700).unwrap();
        }
        assert_eq!(payload(&db, id).0, 0);
        let receipt = purge(&pool, &me, &asked).unwrap();
        assert_eq!(payload(&db, id), (254, "{}".into()));
        // The same key and permission, but it names something else.
        let mistaken = PurgeRequest {
            target: of(first),
            ..asked.clone()
        };
        assert_eq!(
            code(purge(&pool, &me, &mistaken)),
            ErrorCode::ConflictIdempotency
        );
        // Another one for the same text does not tell how this went, and this one is used up.
        for again in [request("k", Some(&twin.id)), request("k2", Some(&grant.id))] {
            assert_eq!(code(purge(&pool, &me, &again)), ErrorCode::ScopeForbidden);
        }
        // The answer is found again, also later, but only by this request, and by nobody new.
        db.execute("UPDATE purge_grants SET expires_at='2026'", [])
            .unwrap();
        assert_eq!(purge(&pool, &me, &asked).unwrap(), receipt);
        for again in [
            request("k", None),
            request("k", Some(&elsewhere.id)),
            request("k2", Some(&grant.id)),
        ] {
            assert_eq!(code(purge(&pool, &me, &again)), ErrorCode::ScopeForbidden);
        }
        gone("NULL");
        assert_eq!(code(purge(&pool, &me, &asked)), ErrorCode::Conflict);
        assert_eq!(
            fs::read_dir(dir.path().join("space/purge"))
                .unwrap()
                .count(),
            1
        );
        // The history says that something was there, and not what.
        let (kind, said): (String, String) = db
            .query_row(
                "SELECT kind,payload_json->>'$.text' FROM timeline_events WHERE agent_id=? ORDER BY seq DESC LIMIT 1",
                [A],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (kind.as_str(), said),
            ("message.system", format!("event_erased {id}"))
        );
    }

    #[test]
    fn a_purge_replaces_the_automatic_backups_and_no_older_one_comes_after_it() {
        use std::time::Duration;
        const HOUR: Duration = Duration::from_secs(3600);
        let (dir, pool, db, id) = shared_secret();
        grant(&db, purge_grants(&[A, B]));
        let space = dir.path().join("space");
        let auto = space.join("backups/auto");
        let names = || {
            let mut names: Vec<String> = fs::read_dir(&auto)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let file = |number: u64| format!("{number:020}.db");
        let write = |n: usize| {
            db.execute("UPDATE agents SET title=? WHERE id=?", (n.to_string(), A))
                .unwrap()
        };
        // A new Space has nothing to lose yet. Later it is copied, but only after a change.
        assert!(!pool.back_up_if_due(HOUR).unwrap());
        assert!(pool.back_up_if_due(Duration::ZERO).unwrap());
        assert!(!pool.back_up_if_due(Duration::ZERO).unwrap());
        write(0);
        assert!(!pool.back_up_if_due(HOUR).unwrap());
        for n in 1..=5 {
            write(n);
            assert!(pool.back_up_if_due(Duration::ZERO).unwrap());
        }
        assert_eq!(names(), (2..=6).map(file).collect::<Vec<_>>());
        for name in names() {
            assert!(sei_os::fs::is_private(&auto.join(&name)).unwrap());
            assert!(contains(&auto.join(&name), MARKER));
        }

        // An older state that was put back copies nothing, or it would push out the later ones.
        let old = dir.path().join("old");
        sei_os::fs::home(&old).unwrap();
        super::put_file(&old.join("sei.db"), fs::read(auto.join(file(6))).unwrap());
        {
            let pool = StorePool::open(&old).unwrap();
            assert!(pool.frozen().unwrap());
            let db = Connection::open(old.join("sei.db")).unwrap();
            db.execute("UPDATE agents SET title='x'", []).unwrap();
            assert!(!pool.back_up_if_due(Duration::ZERO).unwrap());
        }

        // Left by a daemon that was killed, damaged, and made by somebody else.
        fs::write(auto.join(".tmpAbC"), MARKER).unwrap();
        fs::write(auto.join(file(4)), MARKER).unwrap();
        let mine = space.join("backups/mine.db");
        fs::copy(auto.join(file(6)), &mine).unwrap();
        let target = PurgeTarget::Event {
            agent: A.parse().unwrap(),
            event: id,
        };
        let request = PurgeRequest {
            confirmed_scope_sha256: preview(&pool, &owner(), &target).unwrap().scope_sha256,
            target,
            idempotency_key: "k".into(),
            grant: None,
            vendor_copies: false,
        };
        purge(&pool, &owner(), &request).unwrap();
        write(6);
        assert!(!pool.back_up_if_due(Duration::ZERO).unwrap());

        // As long as there is no new one, the old ones stay, and it is not finished.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |mode| fs::set_permissions(&auto, fs::Permissions::from_mode(mode));
            mode(0o500).unwrap();
            assert!(block_on(pool.collect_purges()).is_err());
            mode(0o700).unwrap();
        }
        assert_eq!(names().len(), 5);
        fs::write(auto.join(".tmpAbC"), MARKER).unwrap();
        assert!(collect(&pool));
        assert_eq!(names(), [file(7)]);
        assert!(!contains(&auto.join(file(7)), MARKER));
        assert!(contains(&mine, MARKER));
        // It is one, and later ones come after it.
        write(7);
        assert!(pool.back_up_if_due(Duration::ZERO).unwrap());
        assert_eq!(names(), [file(7), file(8)]);
        assert!(collect(&pool));
        assert_eq!(names().len(), 2);
        // Those that are damaged count for nothing.
        for name in names() {
            let path = auto.join(name);
            let copy = Connection::open(&path).unwrap();
            // A page that nothing else here reads, so only a full check can tell.
            let page = "SELECT (rootpage-1)*page_size,page_size FROM sqlite_schema,pragma_page_size
                WHERE name='idx_workspaces_triage'";
            let (at, len): (i64, i64) =
                (copy.query_row(page, [], |r| Ok((r.get(0)?, r.get(1)?)))).unwrap();
            drop(copy);
            use std::io::{Seek, SeekFrom, Write};
            let mut file = fs::File::options().write(true).open(path).unwrap();
            file.seek(SeekFrom::Start(at as u64)).unwrap();
            file.write_all(&vec![0xA5; len as usize]).unwrap();
        }
        let again = "UPDATE rpc_idempotency_receipts SET state='pending' WHERE kind='purge_outbox'";
        assert_eq!(db.execute(again, []).unwrap(), 1);
        assert!(collect(&pool));
        assert_eq!(names(), [file(9)]);
    }

    #[test]
    fn a_restored_snapshot_reapplies_a_durable_purge_after_revocation() {
        let (dir, pool, db, id) = shared_secret();
        grant(&db, purge_grants(&[A, B]));
        let space = dir.path().join("space");
        let before = dir.path().join("before.db");
        pool.backup(&before).unwrap();
        let target = PurgeTarget::Event {
            agent: B.parse().unwrap(),
            event: id,
        };
        let digest = preview(&pool, &owner(), &target).unwrap().scope_sha256;
        purge(
            &pool,
            &owner(),
            &PurgeRequest {
                target,
                idempotency_key: "k".into(),
                confirmed_scope_sha256: digest,
                grant: None,
                vendor_copies: false,
            },
        )
        .unwrap();
        db.execute("UPDATE paired_devices SET revoked_at='now'", [])
            .unwrap();
        drop((pool, db));

        // The old snapshot still holds the text. Its own records cannot prove it is current.
        for ext in ["db-wal", "db-shm"] {
            let _ = fs::remove_file(space.join("sei").with_extension(ext));
        }
        super::put_file(&space.join("sei.db"), fs::read(&before).unwrap());
        assert!(contains(&space.join("sei.db"), MARKER));
        // As if the file had been copied by hand, so that it does not say it is a copy.
        let unmark = "UPDATE space_state SET transfer_state='normal'";
        assert_eq!(
            Connection::open(space.join("sei.db"))
                .unwrap()
                .execute(unmark, [])
                .unwrap(),
            1
        );
        let pool = StorePool::open(&space).unwrap();
        assert!(pool.frozen().unwrap());
        let db = Connection::open(space.join("sei.db")).unwrap();
        assert_eq!(payload(&db, id), (254, "{}".into()));
        assert_eq!(
            db.query_row(
                "SELECT state FROM rpc_idempotency_receipts WHERE kind='purge_outbox'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "pending"
        );

        // A long reader blocks truncation. Collection must not report completion.
        let reader = Connection::open(space.join("sei.db")).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM timeline_events;")
            .unwrap();
        assert!(!collect(&pool));
        reader.execute_batch("COMMIT").unwrap();
        assert!(collect(&pool));
        assert!(!contains(&space.join("sei.db"), MARKER));
        assert!(!contains(&space.join("sei.db-wal"), MARKER));
        assert_eq!(
            db.query_row(
                "SELECT state FROM rpc_idempotency_receipts WHERE kind='purge_outbox'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "completed"
        );
    }

    #[test]
    fn an_untrusted_manifest_set_keeps_the_space_closed() {
        let (dir, pool, db, id) = shared_secret();
        grant(&db, purge_grants(&[A, B]));
        let target = PurgeTarget::Event {
            agent: A.parse().unwrap(),
            event: id,
        };
        let digest = preview(&pool, &owner(), &target).unwrap().scope_sha256;
        purge(
            &pool,
            &owner(),
            &PurgeRequest {
                target,
                idempotency_key: "k".into(),
                confirmed_scope_sha256: digest,
                grant: None,
                vendor_copies: false,
            },
        )
        .unwrap();
        drop((pool, db));
        let space = dir.path().join("space");
        let first = space.join("purge/00000000000000000001.json");
        let original = fs::read(&first).unwrap();
        let write = |at: &std::path::Path, bytes: &[u8]| {
            super::put_file(at, bytes);
        };
        let reject = |name: &str, bytes: &[u8]| {
            fs::remove_file(&first).unwrap();
            write(&space.join("purge").join(name), bytes);
            let db = fs::read(space.join("sei.db")).unwrap();
            assert_eq!(
                StorePool::open(&space).err().unwrap().code(),
                ErrorCode::ResyncRequired,
                "{name}"
            );
            assert_eq!(fs::read(space.join("sei.db")).unwrap(), db);
            fs::remove_file(space.join("purge").join(name)).unwrap();
            write(&first, &original);
        };
        let text = String::from_utf8(original.clone()).unwrap();
        reject(
            "00000000000000000001.json",
            text.replace("\"version\": 1", "\"version\": 2").as_bytes(),
        );
        reject(
            "00000000000000000001.json",
            text.replace("\n}", ",\n  \"extra\": 1\n}").as_bytes(),
        );
        reject(
            "00000000000000000001.json",
            text.replace(
                "spc_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "spc_01ARZ3NDEKTSV4RRFFQ69G5FAW",
            )
            .as_bytes(),
        );
        reject("00000000000000000002.json", &original);

        // A reservation whose record never became durable is dropped on restart.
        let pool = StorePool::open(&space).unwrap();
        drop(pool);
        let db = Connection::open(space.join("sei.db")).unwrap();
        db.execute("INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
            VALUES('purge_outbox','purge/00000000000000000002','lost','history.purge','d','pending')", []).unwrap();
        drop(StorePool::open(&space).unwrap());
        assert!(
            !db.prepare("SELECT 1 FROM rpc_idempotency_receipts WHERE idempotency_key='lost'")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }

    #[test]
    fn a_sealed_event_is_never_erased_alone_but_its_whole_archive_can_be() {
        let (dir, pool, db) = setup_with_projects();
        let source = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
        create_delegated_session(&db, source);
        submit(&pool, vec![append(head(source, 3, 0), &[410, 411])]).unwrap();
        let object = register_pack(&db, &dir.path().join("space"), "", true);
        let packed = fs::read(&object).unwrap();
        db.execute("INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
            VALUES(?,'hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','owner','phone','ios','key','owner',?,'local_approval','now')",
            (DEVICE, purge_grants(&[source]).to_string())).unwrap();
        db.execute("INSERT INTO gates(id,agent_id,kind,triggered_by_role,title,payload_json,status,resolution_json,created_at)
            VALUES('gat_1',?,'permission','owner','t','{\"requests\":[\"PURGE-MARKER\"]}','denied','{\"note\":\"PURGE-MARKER\"}','now')",
            [source]).unwrap();
        let one = PurgeTarget::Event {
            agent: source.parse().unwrap(),
            event: event(410).id,
        };
        assert_eq!(
            preview(&pool, &owner(), &one).unwrap_err().code,
            ErrorCode::InvalidParams
        );
        assert_eq!(fs::read(&object).unwrap(), packed);

        // The index holds the seal's title until the whole archive is purged.
        use sei_store::SearchIndex;
        let index = sei_store::sqlite::SearchDb::open(&pool, "UTC").unwrap();
        let hits = |query: &str| {
            block_on(index.flush()).unwrap();
            block_on(index.search(source.parse().unwrap(), query, std::num::NonZeroU32::MIN))
                .unwrap()
        };
        assert_eq!(
            hits("test"),
            vec![sei_types::store::SearchHit::Seal("sel_test".into())]
        );
        let whole = PurgeTarget::Seal {
            seal_id: "sel_test".into(),
        };
        let digest = preview(&pool, &owner(), &whole).unwrap().scope_sha256;
        purge(
            &pool,
            &owner(),
            &PurgeRequest {
                target: whole,
                idempotency_key: "seal".into(),
                confirmed_scope_sha256: digest,
                grant: None,
                vendor_copies: false,
            },
        )
        .unwrap();
        assert_eq!(
            db.query_row(
                "SELECT title,purged_at IS NOT NULL FROM session_seals",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
            )
            .unwrap(),
            (String::new(), true)
        );
        let asked: String = db
            .query_row("SELECT payload_json||resolution_json FROM gates", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(!asked.contains("PURGE-MARKER"), "{asked}");
        assert!(hits("test").is_empty());
        // The row itself is gone, not only filtered out at read time.
        let rows: i64 = Connection::open(dir.path().join("space/search.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM diary_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
        assert!(object.exists());
        assert!(collect(&pool));
        assert!(!object.exists());
    }

    #[test]
    fn a_purged_attachment_is_released_only_when_no_other_record_holds_it() {
        use sei_store::BlobStore;
        let (dir, pool, db, _) = shared_secret();
        grant(&db, purge_grants(&[A, B]));
        let hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let shared = block_on(pool.put(b"shared attachment")).unwrap();
        let only = block_on(pool.put(b"PURGE-MARKER attachment")).unwrap();
        let (shared_hex, only_hex) = (hex(shared), hex(only));
        // After the fork fact at position 3, event 3 references both objects and event 4 the shared one.
        for (n, payload) in [
            (
                3,
                serde_json::json!({"text":"see files","blob_sha256":shared_hex,"attachments":[{"blob_sha256":only_hex}]}),
            ),
            (
                4,
                serde_json::json!({"text":"again","blob_sha256":shared_hex}),
            ),
        ] {
            db.execute("INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
                VALUES(?,1,?,?,?,'cli','owner','user','message.user',?,'x','now')",
                (event(n).id.to_string(), n as i64 + 1, n as i64 + 1, A, payload.to_string())).unwrap();
        }
        let target = PurgeTarget::Event {
            agent: A.parse().unwrap(),
            event: event(3).id,
        };
        let review = preview(&pool, &owner(), &target).unwrap();
        let mut expected = vec![shared_hex.clone(), only_hex.clone()];
        expected.sort();
        assert_eq!(review.scope.blobs(), expected);
        let request = PurgeRequest {
            target,
            idempotency_key: "files".into(),
            confirmed_scope_sha256: review.scope_sha256,
            grant: None,
            vendor_copies: false,
        };
        let receipt = purge(&pool, &owner(), &request).unwrap();
        // Its text no longer names the files, and yet a lost answer is found again.
        assert_eq!(purge(&pool, &owner(), &request).unwrap(), receipt);

        let object = |h: &str| {
            dir.path()
                .join("space/blobs")
                .join(&h[..2])
                .join(&h[2..4])
                .join(h)
        };
        // A fresh object may be about to gain a reference. Collection waits for the grace period.
        assert!(!collect(&pool));
        assert!(object(&only_hex).exists());
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for h in [&shared_hex, &only_hex] {
            fs::File::options()
                .write(true)
                .open(object(h))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        assert!(collect(&pool));
        assert!(!object(&only_hex).exists());
        assert_eq!(
            block_on(pool.get(&shared)).unwrap().unwrap(),
            b"shared attachment"
        );
        // Storing the same bytes again recreates a released object.
        assert_eq!(
            block_on(pool.put(b"PURGE-MARKER attachment")).unwrap(),
            only
        );
        assert!(object(&only_hex).exists());
    }
}

/// Provision an empty Bot root that a fork can attach.
fn provision(db: &Connection, agent: &str) {
    db.execute(
        "INSERT INTO segments(segment_uuid,created_at) VALUES(?,'now')",
        [agent],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO segment_paths VALUES(last_insert_rowid(),last_insert_rowid(),NULL)",
    )
    .unwrap();
    db.execute(
        "INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
         VALUES(?,'bot',(SELECT max(segment_id) FROM segments),'child','{}','now','now')",
        [agent],
    )
    .unwrap();
}

fn fork_at(
    parent: ExpectedHead,
    child: &str,
    from: Option<i64>,
    cut: i64,
    op: usize,
) -> Vec<StorageWrite> {
    fork_batch(
        StorageWrite::Fork {
            expected: parent,
            child_id: child.parse().unwrap(),
            from_segment_id: from,
            through_stream_seq: cut,
        },
        op,
    )
}

/// Page through a frozen path one minimal page at a time. Each page ends on a batch tail.
fn read_frozen(
    pool: &StorePool,
    agent: &str,
    path: &[sei_types::store::FrozenSegment],
    between_pages: &mut dyn FnMut(),
) -> Vec<EventId> {
    use sei_store::TimelineStore;
    use sei_types::schema::ReadEvent;
    let agent: AgentId = agent.parse().unwrap();
    let mut ids = Vec::new();
    for segment in path {
        let mut after = 0;
        loop {
            let page =
                block_on(pool.read_page(agent, segment, after, std::num::NonZeroU32::MIN)).unwrap();
            let Some(ReadEvent::Current(last)) = page.last() else {
                break;
            };
            assert_eq!(
                last.batch_end_stream_seq, last.stream_seq,
                "a page ends on a batch tail"
            );
            after = u64::try_from(last.stream_seq).unwrap();
            for row in &page {
                let ReadEvent::Current(e) = row else {
                    panic!("expected a current envelope")
                };
                ids.push(e.id);
            }
            between_pages();
        }
    }
    ids
}

fn read_all(pool: &StorePool, agent: &str) -> Vec<EventId> {
    use sei_store::TimelineStore;
    let path = block_on(pool.segments(agent.parse().unwrap())).unwrap();
    read_frozen(pool, agent, &path, &mut || {})
}

fn ids(ns: &[usize]) -> Vec<EventId> {
    ns.iter().map(|n| event(*n).id).collect()
}

#[test]
fn three_forks_at_one_batch_tail_share_one_prefix_and_frozen_pages_skip_new_batches() {
    use sei_store::TimelineStore;
    let (_dir, pool, db) = setup();
    let (c, d) = (
        "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX",
        "agt_01ARZ3NDEKTSV4RRFFQ69G5FAY",
    );
    provision(&db, c);
    provision(&db, d);
    submit(&pool, vec![append(head(A, 1, 0), &[1, 2])]).unwrap();
    submit(&pool, vec![append(head(A, 1, 2), &[3, 4])]).unwrap();
    // A cut inside the second batch is rejected. Each fork records one fact on A's stream.
    assert!(submit(&pool, fork_at(head(A, 1, 4), B, None, 3, 100)).is_err());
    let mut tip = 4;
    for (n, child) in [B, c, d].into_iter().enumerate() {
        submit(&pool, fork_at(head(A, 1, tip), child, None, 4, 101 + n)).unwrap();
        tip += 1;
    }
    // The prefix is stored once: the children own no copied rows.
    let copied: i64 = db
        .query_row(
            "SELECT count(*) FROM timeline_events WHERE segment_id<>1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(copied, 0);
    for (n, child) in [B, c, d].into_iter().enumerate() {
        let segment = block_on(pool.segments(child.parse().unwrap())).unwrap()[1]
            .bounds
            .segment_id as i64;
        let at = ExpectedHead {
            path_version: 1,
            ..head(child, segment, 0)
        };
        submit(&pool, vec![append(at, &[10 + n])]).unwrap();
    }
    for (n, child) in [B, c, d].into_iter().enumerate() {
        assert_eq!(
            read_all(&pool, child),
            ids(&[1, 2, 3, 4, 10 + n]),
            "{child}"
        );
    }

    // A long read of B's frozen path never picks up batches committed between its pages.
    let frozen = block_on(pool.segments(B.parse().unwrap())).unwrap();
    let b_segment = frozen[1].bounds.segment_id as i64;
    let mut next = 20;
    let mut b_tip = 1;
    let paged = read_frozen(&pool, B, &frozen, &mut || {
        submit(&pool, vec![append(head(A, 1, tip), &[next, next + 1])]).unwrap();
        tip += 2;
        let at = ExpectedHead {
            path_version: 1,
            ..head(B, b_segment, b_tip)
        };
        submit(&pool, vec![append(at, &[next + 2])]).unwrap();
        b_tip += 1;
        next += 3;
    });
    assert_eq!(paged, ids(&[1, 2, 3, 4, 10]));
}

#[test]
fn stale_writes_after_a_round_trip_are_rejected_and_reopen_matches_the_reference() {
    let (dir, pool, db) = setup();
    let (c, g) = (
        "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX",
        "agt_01ARZ3NDEKTSV4RRFFQ69G5FAY",
    );
    provision(&db, c);
    provision(&db, g);
    submit(&pool, vec![append(head(A, 1, 0), &[1, 2])]).unwrap();
    submit(&pool, vec![append(head(A, 1, 2), &[3, 4])]).unwrap();
    submit(&pool, fork_at(head(A, 1, 4), B, None, 4, 100)).unwrap();
    let b_segment = block_on(sei_store::TimelineStore::segments(
        &pool,
        B.parse().unwrap(),
    ))
    .unwrap()[1]
        .bounds
        .segment_id as i64;
    let b = |seq| ExpectedHead {
        path_version: 1,
        ..head(B, b_segment, seq)
    };
    submit(&pool, vec![append(b(0), &[5])]).unwrap();
    // A moves on past what B inherited.
    submit(&pool, vec![append(head(A, 1, 5), &[6, 7])]).unwrap();

    // Same event ids with different content are a key conflict, and change nothing.
    let mut changed = event(5);
    changed.trace_id = Some("other".into());
    let conflict = submit(
        &pool,
        vec![StorageWrite::Append {
            expected: b(0),
            events: vec![changed],
        }],
    )
    .unwrap_err();
    assert_eq!(
        conflict.code,
        sei_types::error::ErrorCode::ConflictIdempotency
    );

    // T28: fork C from B's path at a batch tail inside A, B's ancestor.
    assert!(
        submit(&pool, fork_at(b(1), c, Some(1), 3, 101)).is_err(),
        "mid-batch cut"
    );
    assert!(
        submit(&pool, fork_at(b(1), c, Some(1), 7, 102)).is_err(),
        "beyond B's view of A"
    );
    let fork = submit(&pool, fork_at(b(1), c, Some(1), 2, 103)).unwrap();
    assert_eq!(fork.forks[0].source_segment, "one");
    assert_eq!(fork.forks[0].through_stream_seq, 2);
    assert_eq!(read_all(&pool, c), ids(&[1, 2]));

    // T21: a grandchild of B at B's own tip, then appends on every level.
    submit(&pool, fork_at(b(2), g, None, 2, 104)).unwrap();
    submit(&pool, vec![append(head(A, 1, 7), &[8])]).unwrap();
    submit(&pool, vec![append(b(3), &[9])]).unwrap();
    let c_segment = block_on(sei_store::TimelineStore::segments(
        &pool,
        c.parse().unwrap(),
    ))
    .unwrap()[1]
        .bounds
        .segment_id as i64;
    submit(
        &pool,
        vec![append(
            ExpectedHead {
                path_version: 1,
                ..head(c, c_segment, 0)
            },
            &[11],
        )],
    )
    .unwrap();

    // T19: A→other→A returns to the same head, yet a write at the old path version hits nothing.
    db.execute_batch(
        "INSERT INTO segments(segment_uuid,created_at) VALUES('side','now');
         INSERT INTO segment_paths VALUES(last_insert_rowid(),last_insert_rowid(),NULL);",
    )
    .unwrap();
    let side: i64 = db
        .query_row(
            "SELECT segment_id FROM segments WHERE segment_uuid='side'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for next in [side, 1] {
        db.execute(
            "UPDATE agents SET head_segment_id=?,path_version=path_version+1 WHERE id=?",
            (next, A),
        )
        .unwrap();
    }
    assert!(submit(&pool, vec![append(head(A, 1, 8), &[12])]).is_err());
    submit(
        &pool,
        vec![append(
            ExpectedHead {
                path_version: 2,
                ..head(A, 1, 8)
            },
            &[12],
        )],
    )
    .unwrap();

    // Reopen and compare every path with the independently computed reference.
    drop(pool);
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    let fact = |op: usize| event(op);
    let reference = [
        (A, vec![1, 2, 3, 4]),
        (B, vec![1, 2, 3, 4, 5]),
        (c, vec![1, 2, 11]),
        (g, vec![1, 2, 3, 4, 5]),
    ];
    let a_tail = read_all(&pool, A);
    assert_eq!(&a_tail[..4], ids(&reference[0].1).as_slice());
    assert_eq!(
        a_tail[4],
        fact(100).id,
        "fork fact follows the inherited tail"
    );
    assert_eq!(&a_tail[5..], ids(&[6, 7, 8, 12]).as_slice());
    let b_all = read_all(&pool, B);
    assert_eq!(&b_all[..5], ids(&reference[1].1).as_slice());
    assert_eq!(&b_all[5..], [fact(103).id, fact(104).id, event(9).id]);
    assert_eq!(read_all(&pool, c), ids(&reference[2].1));
    // G was cut at B's position 2, which holds the fact of C's fork.
    let mut g_reference = ids(&reference[3].1);
    g_reference.push(fact(103).id);
    assert_eq!(read_all(&pool, g), g_reference);
}
