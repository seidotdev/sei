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
        noise_public_key: key.into(),
        signing_public_key: None,
        role: DeviceRole::Owner,
        scopes_json: vec![],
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
    let grants = serde_json::json!([
        {"permission":"workspace.write", "target":{"agent":A}},
        {"permission":"workspace.write", "target":{"agent":B}},
        {"permission":"gate.approve", "target":{"agent":A}}
    ]);
    let paired = serde_json::from_value(serde_json::json!({
        "id":device,"host_id":host,"member_id":"owner","label":"phone","device_kind":"ios",
        "noise_public_key":"key","role":"owner","scopes_json":grants,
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
    let pair = |id, grants| {
        let device: PairedDevice = serde_json::from_value(serde_json::json!({
            "id":id,"host_id":host,"member_id":"owner","label":"test","device_kind":"cli",
            "noise_public_key":id,"role":"owner","scopes_json":grants,
            "paired_via":"local_approval","created_at":"now"
        }))
        .unwrap();
        StorageWrite::PairDevice(device)
    };
    let grants = serde_json::json!([
        {"permission":"workspace.write","target":{"project":first}},
        {"permission":"gate.approve","target":{"project":second}},
        {"permission":"access.manage","target":{"space":space}}
    ]);
    submit(&pool, vec![pair(parent, grants.clone())]).unwrap();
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
                ])
            )]
        )
        .unwrap_err()
        .code,
        ErrorCode::ScopeForbidden
    );
    commit(
        parent,
        vec![pair(
            child,
            serde_json::json!([
                {"permission":"workspace.write","target":{"agent":A}}
            ]),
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

fn setup_with_projects() -> (tempfile::TempDir, StorePool, Connection) {
    let (dir, pool, db) = setup();
    db.execute_batch("INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','local','local','now');
        INSERT INTO space_state(singleton,space_id,updated_at) VALUES(1,'spc_01ARZ3NDEKTSV4RRFFQ69G5FAV','now');").unwrap();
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

#[test]
fn upgrading_the_previous_layout_preserves_history_and_rolls_back_failed_ddl() {
    use sei_types::error::ErrorCode;
    use sha2::{Digest, Sha256};
    // Reconstruct the exact pre-proof SQL. The pinned digest guards against fixture drift.
    let previous: String = include_str!("../migrations/0001_initial.sql")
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
    for pass in 0..3 {
        if pass == 1 {
            // The interim writer also upgraded old files with ALTER TABLE while retaining version 1.
            db.execute_batch("PRAGMA user_version=1").unwrap();
        }
        let pool = StorePool::open(&space).unwrap();
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            2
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

#[test]
fn interim_inline_layout_keeps_the_original_proof_and_requires_its_guard() {
    let (dir, pool, db) = setup();
    let space = dir.path().join("space");
    let batch = || vec![append(head(A, 1, 0), &[1])];
    let receipt = submit(&pool, batch()).unwrap();
    let version = || {
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap()
    };
    assert_eq!(version(), 2);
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
    drop(pool);
    db.execute_batch("PRAGMA user_version=1; DELETE FROM rpc_idempotency_receipts")
        .unwrap();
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
    assert_eq!(version(), 2);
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
