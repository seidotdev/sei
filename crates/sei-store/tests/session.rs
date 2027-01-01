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
        DelegatedSession, NewEvent, ProjectRegistration, PurgeTarget, SessionDelegation,
        StoreCaller, TurnSettlement, WorkspaceCreate,
    },
};
use serde_json::json;
use std::path::Path;

/// Write a file as Sei does, for this user alone also where the test runs elevated on Windows.
fn put_file(at: &std::path::Path, bytes: impl AsRef<[u8]>) {
    let _ = std::fs::remove_file(at);
    let mut file = sei_os::fs::create(at).unwrap();
    std::io::Write::write_all(&mut file, bytes.as_ref()).unwrap();
}

/// A folder of a project. Nothing looks whether it is there.
fn place(name: &str) -> String {
    let drive = if cfg!(windows) { "C:" } else { "" };
    format!("{drive}/work/{name}")
}

fn db(dir: &tempfile::TempDir) -> Connection {
    Connection::open(dir.path().join("space/sei.db")).unwrap()
}

/// Purge one event for good, as a device that needs the grant for it.
fn erase(pool: &StorePool, dir: &tempfile::TempDir, agent: sei_types::id::AgentId, event: EventId) {
    erase_target(pool, dir, &[agent], PurgeTarget::Event { agent, event });
}

fn erase_target(
    pool: &StorePool,
    dir: &tempfile::TempDir,
    readers: &[sei_types::id::AgentId],
    target: PurgeTarget,
) {
    use sei_store::PurgeStore;
    use sei_types::store::PurgeRequest;
    const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    db(dir)
        .execute(
            "INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
             SELECT ?,id,'owner','d','cli','key','owner','[]','local_approval','now' FROM hosts WHERE true
             ON CONFLICT(id) DO UPDATE SET scopes_json='[]'",
            [DEVICE],
        )
        .unwrap();
    let caller = StoreCaller::Device {
        id: DEVICE.parse().unwrap(),
        member_id: "owner".into(),
    };
    let denied = block_on(pool.purge_preview(&caller, &target)).unwrap_err();
    assert_eq!(denied.code, ErrorCode::ScopeForbidden);
    let grants = (readers.iter())
        .map(|agent| json!({ "permission": "history.purge", "target": { "agent": agent } }));
    db(dir)
        .execute(
            "UPDATE paired_devices SET scopes_json=?",
            [json!(grants.collect::<Vec<_>>()).to_string()],
        )
        .unwrap();
    let review = block_on(pool.purge_preview(&caller, &target)).unwrap();
    let request = PurgeRequest {
        target,
        idempotency_key: review.scope_sha256.clone(),
        confirmed_scope_sha256: review.scope_sha256,
        grant: None,
        vendor_copies: false,
    };
    block_on(pool.purge(&caller, &request)).unwrap();
    while !block_on(pool.collect_purges()).unwrap() {}
}

/// The one project there is, registered on first use.
fn project(pool: &StorePool) -> sei_types::id::ProjectId {
    block_on(pool.register_project(
        &StoreCaller::Host,
        &ProjectRegistration {
            idempotency_key: "p".into(),
            canonical_key: "git:h/a/demo".into(),
            kind: ProjectKind::Git,
            title: "Demo".into(),
            root_path: place("demo"),
        },
    ))
    .unwrap()
    .project_id
}

fn open(space: &Path) -> (StorePool, DelegatedSession) {
    let pool = StorePool::open(space).unwrap();
    block_on(pool.init_space()).unwrap();
    let project = project(&pool);
    let workspace = block_on(pool.create_workspace(
        &StoreCaller::Host,
        &WorkspaceCreate {
            idempotency_key: "w".into(),
            project_id: project,
            title: "w".into(),
            kind: CheckoutKind::LocalCheckout,
            root_path: place("demo"),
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
            attach: Vec::new(),
            idempotency_key: "s".into(),
            workspace_id: workspace.workspace_id,
            title: "t".into(),
            provider: "codex".into(),
            model: None,
            effort: None,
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
fn a_late_fact_that_is_told_twice_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, session) = open(&dir.path().join("space"));
    let end = TurnSettlement {
        outcome: Outcome::Succeeded,
        reason: "test".into(),
        native_session_id: Some("t1".into()),
        turn_id: Some("u1".into()),
        model: None,
        verification: None,
        usage: None,
        cause: None,
    };
    block_on(pool.finish_session(&session, end)).unwrap();
    let tell = |ids: &[&str]| {
        let facts = ids.iter().map(|id| message(&session, id, id)).collect();
        block_on(pool.append_late(&session, facts)).unwrap();
        block_on(pool.stream_head(session.session_id.agent()))
            .unwrap()
            .stream_seq
    };
    let before = tell(&[]);
    assert_eq!(tell(&[E1]), before + 1);
    assert_eq!(tell(&[E1]), before + 1);
    assert_eq!(tell(&[E1, E2]), before + 2);
}

#[test]
fn event_batch_commit_rejects_stale_expected_end_seq_and_old_fencing_token() {
    let dir = tempfile::tempdir().unwrap();
    let space = dir.path().join("space");
    let (pool, session) = open(&space);
    let fence = session.physical_session_id;
    let head = block_on(pool.stream_head(session.session_id.agent())).unwrap();
    // The turn's prompt was committed when it was accepted.
    assert_eq!(head.stream_seq, 1);
    let batch = || vec![message(&session, E1, "one"), message(&session, E2, "two")];

    let first = block_on(pool.append_turn(fence, head, batch())).unwrap().0;
    // The acknowledgement was lost; the Worker sends the same batch again and gets the same
    // receipt, with nothing appended twice.
    let again = block_on(pool.append_turn(fence, head, batch())).unwrap().0;
    assert_eq!(first.appended, again.appended);
    let mut moved = head;
    moved.stream_seq = 3;
    assert_eq!(
        block_on(pool.stream_head(session.session_id.agent()))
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
        db.execute(switch, (other, session.session_id.agent().to_string()))
            .unwrap();
        db.execute(
            switch,
            (head.head_segment_id, session.session_id.agent().to_string()),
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
    let current = block_on(pool.stream_head(session.session_id.agent())).unwrap();
    assert_eq!(
        (current.path_version, current.stream_seq),
        (moved.path_version + 2, 3)
    );

    // Settling the turn closes the fence: the old Worker's next batch is refused and it stops.
    let settled = TurnSettlement {
        outcome: Outcome::Cancelled,
        reason: "test".into(),
        native_session_id: Some("t1".into()),
        turn_id: Some("u1".into()),
        model: None,
        verification: None,
        usage: None,
        cause: None,
    };
    block_on(pool.finish_session(&session, settled.clone())).unwrap();
    let after = block_on(pool.stream_head(session.session_id.agent())).unwrap();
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
    let head = block_on(pool.stream_head(session.session_id.agent())).unwrap();
    block_on(pool.append_turn(
        session.physical_session_id,
        head,
        vec![message(&session, E1, "partial")],
    ))
    .unwrap();
    drop(pool);
    let pool = StorePool::open(&space).unwrap();
    assert_eq!(
        block_on(pool.reconcile_sessions(&[])).unwrap(),
        vec![session.session_id.agent()]
    );
    assert!(
        block_on(pool.reconcile_sessions(&[])).unwrap().is_empty(),
        "settled once"
    );
    drop(pool);
    let db = Connection::open(space.join("sei.db")).unwrap();
    let (status, physical): (String, String) = db
        .query_row(
            "SELECT a.status,p.status FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id WHERE a.id=?",
            [session.session_id.agent().to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((status.as_str(), physical.as_str()), ("error", "failed"));
    let (kind, payload): (String, String) = db
        .query_row(
            "SELECT kind,payload_json FROM timeline_events WHERE agent_id=? ORDER BY stream_seq DESC LIMIT 1",
            [session.session_id.agent().to_string()],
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

mod queue {
    use super::*;
    use sei_store::QueueStore;
    use sei_types::{
        id::QueueItemId,
        schema::QueueItemStatus::{self, *},
        store::{InputOrigin, QueueInput, SteerState},
    };

    fn me() -> InputOrigin {
        InputOrigin::LocalUser(sei_store::sqlite::local_user())
    }

    fn input(session: &DelegatedSession, key: &str, text: &str, origin: InputOrigin) -> QueueInput {
        QueueInput {
            attach: Vec::new(),
            idempotency_key: key.into(),
            session_id: session.session_id,
            content: text.into(),
            pass_env: Vec::new(),
            origin,
            attended: false,
            steer: false,
            turn: None,
        }
    }

    fn send(pool: &StorePool, session: &DelegatedSession, key: &str, text: &str) -> QueueItemId {
        let entry = block_on(pool.enqueue(&input(session, key, text, me()))).unwrap();
        entry.queue_item_id
    }

    fn end(pool: &StorePool, session: &DelegatedSession, outcome: Outcome, turn: Option<&str>) {
        let end = TurnSettlement {
            outcome,
            reason: "test".into(),
            native_session_id: Some("t1".into()),
            turn_id: turn.map(str::to_owned),
            model: None,
            verification: None,
            usage: None,
            cause: None,
        };
        block_on(pool.finish_session(session, end)).unwrap();
    }

    fn next(pool: &StorePool, session: &DelegatedSession) -> Option<(DelegatedSession, String)> {
        // As the daemon does: a refused input is paused, and the one behind it is tried.
        loop {
            let waiting = block_on(pool.queue(session.session_id.agent())).unwrap();
            let first = (waiting.iter()).find(|e| e.status == QueueItemStatus::Pending)?;
            let sent = block_on(pool.dispatch(first.queue_item_id)).unwrap();
            if sent.is_some() || status(pool, first.queue_item_id) == QueueItemStatus::Pending {
                return sent;
            }
        }
    }

    fn status(pool: &StorePool, item: QueueItemId) -> QueueItemStatus {
        block_on(pool.queue_item(item)).unwrap().status
    }

    #[test]
    fn the_same_text_twice_is_two_turns_sent_in_the_chosen_order() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        let a = send(&pool, &first, "a", "again");
        let b = send(&pool, &first, "b", "again");
        let c = send(&pool, &first, "c", "other");
        assert_ne!(a, b);
        assert_eq!(
            send(&pool, &first, "a", "again"),
            a,
            "a retry is the same input"
        );
        assert_eq!(block_on(pool.queued_as("a")).unwrap(), Some(a));
        assert_eq!(block_on(pool.queued_as("z")).unwrap(), None);
        let changed = block_on(pool.enqueue(&input(&first, "a", "changed", me()))).unwrap_err();
        assert_eq!(changed.code, ErrorCode::ConflictIdempotency);
        assert!(next(&pool, &first).is_none(), "the Session is busy");

        block_on(pool.reorder(c, Some(a))).unwrap();
        let recalled = block_on(pool.recall(a)).unwrap();
        assert_eq!(
            (recalled.status, recalled.content.as_deref()),
            (Recalled, Some("again"))
        );
        end(&pool, &first, Outcome::Succeeded, Some("u1"));

        let (turn, text) = next(&pool, &first).unwrap();
        assert_eq!(text, "other");
        assert_eq!(turn.resume_native_session_id.as_deref(), Some("t1"));
        assert_eq!(turn.last_turn_id.as_deref(), Some("u1"));
        assert!(next(&pool, &first).is_none(), "one at a time");
        let late = block_on(pool.recall(c)).unwrap();
        assert_eq!(late.status, Dispatched, "a sent input cannot be recalled");
        assert_eq!(late.physical_session_id, Some(turn.physical_session_id));
        assert_eq!((late.outcome, late.confirmed), (None, false));
        end(&pool, &turn, Outcome::Succeeded, Some("u2"));
        let done = block_on(pool.queue_item(c)).unwrap();
        assert_eq!(
            (done.outcome, done.confirmed),
            (Some(Outcome::Succeeded), true)
        );

        let (turn, _) = next(&pool, &first).unwrap();
        // The vendor's own turn ID is what its thread is checked against, not the host's.
        assert_eq!(turn.last_turn_id.as_deref(), Some("u2"));
        assert_eq!(
            block_on(pool.queue_item(b)).unwrap().input_event_id,
            turn.prompt_event_id
        );
        // Nothing jumps the queue through the direct way either.
        let direct = |rebuild| {
            block_on(pool.resume_session(
                &StoreCaller::Host,
                &sei_types::store::SessionResumption {
                    attach: Vec::new(),
                    idempotency_key: "direct".into(),
                    session_id: first.session_id,
                    provider: "codex".into(),
                    model: None,
                    effort: None,
                    switch: false,
                    prompt: Some("me first".into()),
                    author: ActorKind::User,
                    rebuild,
                },
            ))
        };
        send(&pool, &first, "d", "last");
        end(&pool, &turn, Outcome::Succeeded, Some("u3"));
        assert_eq!(direct(false).unwrap_err().code, ErrorCode::QueuePaused);
    }

    #[test]
    fn failed_or_aborted_turn_auto_pauses_queue_until_explicit_resume() {
        for outcome in [Outcome::Failed, Outcome::Cancelled, Outcome::Interrupted] {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            send(&pool, &first, "a", "a");
            let b = send(&pool, &first, "b", "b");
            end(&pool, &first, Outcome::Succeeded, Some("u1"));
            let (turn, _) = next(&pool, &first).unwrap();
            end(&pool, &turn, outcome, Some("u2"));
            assert_eq!(status(&pool, b), Paused);
            assert!(!block_on(pool.queue(first.session_id.agent())).unwrap()[0].needs_review);
            if outcome == Outcome::Failed {
                // Its thread cannot go on, so nothing can wait for it.
                let waits = input(&first, "c", "c", me());
                assert_eq!(
                    block_on(pool.enqueue(&waits)).unwrap_err().code,
                    ErrorCode::Conflict
                );
                assert!(block_on(pool.resume_queue(first.session_id.agent())).is_err());
                continue;
            }
            let c = send(&pool, &first, "c", "c");
            assert_eq!(
                status(&pool, c),
                Paused,
                "a new input waits behind the paused ones"
            );
            assert!(next(&pool, &first).is_none());
            assert_eq!(
                block_on(pool.resume_queue(first.session_id.agent()))
                    .unwrap()
                    .len(),
                2
            );
            let (turn, text) = next(&pool, &first).unwrap();
            assert_eq!(text, "b");
            // Its thread may not have kept the aborted turn.
            assert_eq!(turn.last_turn_id.as_deref(), Some("u1"));
        }
    }

    #[test]
    fn a_lost_input_blocks_the_queue_until_it_is_reviewed_and_is_never_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, first) = open(&space);
        let a = send(&pool, &first, "a", "a");
        let b = send(&pool, &first, "b", "b");
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        next(&pool, &first).unwrap();
        // The daemon dies during the turn.
        drop(pool);
        let pool = StorePool::open(&space).unwrap();
        block_on(pool.reconcile_sessions(&[])).unwrap();
        let lost = block_on(pool.queue_item(a)).unwrap();
        assert!(lost.needs_review);
        assert_eq!(
            (lost.outcome, lost.confirmed),
            (Some(Outcome::Unknown), false)
        );
        assert_eq!(status(&pool, b), Paused);
        let resume = || block_on(pool.resume_queue(first.session_id.agent()));
        assert_eq!(resume().unwrap_err().code, ErrorCode::QueuePaused);
        assert_eq!(send(&pool, &first, "a", "a"), a, "a retry sends nothing");
        assert!(
            block_on(pool.review(b)).is_err(),
            "only a lost input is reviewed"
        );
        let rebuild = |key: &str| {
            block_on(pool.resume_session(
                &StoreCaller::Host,
                &sei_types::store::SessionResumption {
                    attach: Vec::new(),
                    idempotency_key: key.into(),
                    session_id: first.session_id,
                    provider: "codex".into(),
                    model: None,
                    effort: None,
                    switch: false,
                    prompt: Some("go on".into()),
                    author: ActorKind::User,
                    rebuild: true,
                },
            ))
        };
        assert_eq!(rebuild("r1").unwrap_err().code, ErrorCode::QueuePaused);

        let reviewed = block_on(pool.review(a)).unwrap();
        assert!(!reviewed.needs_review);
        assert_eq!(
            reviewed.outcome,
            Some(Outcome::Unknown),
            "a review is no evidence"
        );
        assert!(block_on(pool.review(a)).is_err());
        let turn = rebuild("r2").unwrap();
        end(&pool, &turn, Outcome::Succeeded, Some("v1"));
        assert!(next(&pool, &first).is_none(), "still paused");
        assert_eq!(resume().unwrap().len(), 1);
        assert_eq!(next(&pool, &first).unwrap().1, "b");
    }

    fn guide(pool: &StorePool, session: &DelegatedSession, key: &str, text: &str) -> QueueItemId {
        let guidance = QueueInput {
            attach: Vec::new(),
            attended: false,
            steer: true,
            turn: Some(session.physical_session_id),
            ..input(session, key, text, me())
        };
        block_on(pool.enqueue(&guidance)).unwrap().queue_item_id
    }

    #[test]
    fn guidance_waits_behind_an_open_approval_and_is_handed_out_once_with_its_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, turn) = open(&space);
        let task = "wrk_01KD0000000000000000000001";
        let gate = "gat_01KD0000000000000000000001";
        let db = Connection::open(space.join("sei.db")).unwrap();
        db.execute(
            "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,created_at,updated_at)
             VALUES(?,'task','owner','T',?,'now','now')",
            (task, turn.session_id.agent().to_string()),
        )
        .unwrap();
        db.execute(
            "INSERT INTO gates(id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
             VALUES(?,?,'approval','owner','Run it?','{}','now')",
            (gate, turn.session_id.agent().to_string()),
        )
        .unwrap();
        let queued = send(&pool, &turn, "q", "later");
        let item = guide(&pool, &turn, "a", "yes, approved");
        let take = || block_on(pool.take_steer(&turn)).unwrap();
        assert_eq!(take(), None, "words are no answer to an approval");
        let open: String = (db.query_row("SELECT status FROM gates", [], |r| r.get(0))).unwrap();
        assert_eq!(open, "pending");
        db.execute(
            "UPDATE gates SET status='denied',resolution_json='{}',resolved_at='now'",
            [],
        )
        .unwrap();

        let given = take().unwrap();
        assert_eq!(given.queue_item_id, item);
        assert_eq!(take().unwrap(), given, "asked again: its answer was lost");
        assert_eq!(status(&pool, queued), Pending, "ordinary inputs still wait");
        let entry = || block_on(pool.queue_item(item)).unwrap();
        assert_eq!(entry().physical_session_id, Some(turn.physical_session_id));
        assert_eq!(entry().target_task_id.unwrap().to_string(), task);
        assert_eq!((entry().steer, entry().confirmed), (None, false));
        let note = |state| {
            let say = || block_on(pool.note_steer(&turn, item, state, "why".into())).unwrap();
            // Its answer may be lost too: said again, it is not a second fact.
            assert_eq!(say(), say());
            (entry().steer, entry().confirmed)
        };
        assert_eq!(
            note(SteerState::HandedOver),
            (Some(SteerState::HandedOver), false)
        );
        assert_eq!(take(), None, "handed out once");
        assert_eq!(note(SteerState::Read), (Some(SteerState::Read), true));
        // An answer that arrives after the evidence takes nothing back.
        assert_eq!(note(SteerState::HandedOver), (Some(SteerState::Read), true));
        assert_eq!(entry().next, None, "nothing was seen after it");
    }

    #[test]
    fn guidance_that_comes_late_goes_to_no_other_turn_or_task() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, first) = open(&space);
        let db = Connection::open(space.join("sei.db")).unwrap();
        let late = guide(&pool, &first, "late", "too late");
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        assert_eq!(
            block_on(pool.take_steer(&first)).unwrap_err().code,
            ErrorCode::Conflict,
            "a Worker whose turn is over gets nothing"
        );
        // It stays as a draft: nothing sends it, and nothing waits behind it.
        let draft = block_on(pool.queue_item(late)).unwrap();
        assert_eq!((draft.status, draft.steer), (Paused, None));
        assert_eq!(draft.content.as_deref(), Some("too late"));
        send(&pool, &first, "plain", "go on");
        block_on(pool.resume_queue(first.session_id.agent())).unwrap();
        assert_eq!(
            status(&pool, late),
            Paused,
            "not by letting the queue go on"
        );
        let (second, text) = next(&pool, &first).unwrap();
        assert_eq!(text, "go on");
        assert_eq!(block_on(pool.take_steer(&second)).unwrap(), None);

        let stale = QueueInput {
            attach: Vec::new(),
            attended: false,
            steer: true,
            turn: Some(first.physical_session_id),
            ..input(&first, "stale", "for the first turn", me())
        };
        assert_eq!(
            block_on(pool.enqueue(&stale)).unwrap_err().code,
            ErrorCode::Conflict
        );
        // The Session moves to another Task while guidance waits.
        let moved = guide(&pool, &second, "moved", "for the old Task");
        db.execute(
            "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,created_at,updated_at)
             VALUES('wrk_01KD0000000000000000000002','task','owner','New',?,'now','now')",
            [first.session_id.agent().to_string()],
        )
        .unwrap();
        assert_eq!(block_on(pool.take_steer(&second)).unwrap(), None);
        end(&pool, &second, Outcome::Succeeded, Some("u2"));
        assert_eq!(status(&pool, moved), Paused);
        assert!(next(&pool, &first).is_none(), "nothing is sent by itself");
        db.execute(
            "UPDATE work_items SET active_agent_id=NULL WHERE id='wrk_01KD0000000000000000000002'",
            [],
        )
        .unwrap();
        assert!(
            block_on(pool.enqueue(&QueueInput {
                turn: None,
                ..stale
            }))
            .is_err(),
            "no turn runs"
        );
        // Only a person makes a message of it, once.
        let sent = block_on(pool.send_draft(late)).unwrap();
        assert_eq!(
            (sent.status, block_on(pool.send_draft(late)).unwrap()),
            (Pending, sent)
        );
        let (third, text) = next(&pool, &first).unwrap();
        assert_eq!(text, "too late");
        // The other goes to the turn that runs now, if they say that.
        block_on(pool.steer(moved, Some(third.physical_session_id))).unwrap();
        assert_eq!(
            block_on(pool.take_steer(&third)).unwrap().unwrap().content,
            "for the old Task"
        );
        assert!(
            block_on(pool.send_draft(moved)).is_err(),
            "nobody knows yet whether it arrived"
        );
        block_on(pool.note_steer(&third, moved, SteerState::NotTaken, "busy".into())).unwrap();
        end(&pool, &third, Outcome::Succeeded, Some("u3"));
        block_on(pool.send_draft(moved)).unwrap();
        assert_eq!(next(&pool, &first).unwrap().1, "for the old Task");
    }

    #[test]
    fn a_waiting_input_becomes_guidance_for_this_turn_and_task_only_and_is_sent_once() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, turn) = open(&space);
        let db = Connection::open(space.join("sei.db")).unwrap();
        let steer = |item, turn: &DelegatedSession| {
            block_on(pool.steer(item, Some(turn.physical_session_id))).map_err(|e| e.code)
        };
        let sender = |item: QueueItemId| -> (i64, u32, String) {
            db.query_row(
                "SELECT position,origin_local_uid,channel FROM agent_queue_items WHERE id=?",
                [item.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
        };
        let [a, b, c] = ["a", "b", "c"].map(|key| send(&pool, &turn, key, key));
        let before = sender(b);
        let steered = steer(b, &turn).unwrap();
        assert_eq!((steered.queue_item_id, steered.status), (b, Pending));
        assert_eq!(sender(b), before, "still the same input of the same sender");
        assert_eq!(
            steer(b, &turn).unwrap(),
            steered,
            "asking again is harmless"
        );
        assert_eq!(
            send(&pool, &turn, "b", "b"),
            b,
            "its receipt still names it"
        );
        assert_eq!(
            block_on(pool.take_steer(&turn)).unwrap().unwrap().content,
            "b"
        );
        assert_eq!(steer(b, &turn).unwrap().status, Dispatched);
        block_on(pool.note_steer(&turn, b, SteerState::HandedOver, String::new())).unwrap();
        assert_eq!(block_on(pool.take_steer(&turn)).unwrap(), None);

        block_on(pool.recall(c)).unwrap();
        assert_eq!(steer(c, &turn), Err(ErrorCode::Conflict), "taken back");
        end(&pool, &turn, Outcome::Succeeded, Some("u1"));
        assert_eq!(steer(a, &turn), Err(ErrorCode::Conflict), "no turn runs");
        let (second, text) = next(&pool, &turn).unwrap();
        assert_eq!(text, "a", "it was not lost, and b does not come back");
        assert_eq!(
            steer(a, &second),
            Err(ErrorCode::Conflict),
            "it has a turn of its own"
        );
        // For another Task than the one the Session works on now.
        let d = send(&pool, &turn, "d", "d");
        assert_eq!(
            steer(d, &turn),
            Err(ErrorCode::Conflict),
            "the turn is over"
        );
        db.execute_batch(&format!(
            "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,created_at,updated_at) VALUES
               ('wrk_01KD0000000000000000000001','task','owner','Old',NULL,'now','now'),
               ('wrk_01KD0000000000000000000002','task','owner','New','{}','now','now');
             UPDATE agent_queue_items SET target_task_id='wrk_01KD0000000000000000000001' WHERE id='{d}'",
            turn.session_id.agent()
        ))
        .unwrap();
        assert_eq!(steer(d, &second), Err(ErrorCode::Conflict));
        assert_eq!(status(&pool, d), Pending);
    }

    #[test]
    fn guidance_lost_with_its_daemon_stays_unknown_and_is_not_confirmed_with_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, turn) = open(&space);
        let item = guide(&pool, &turn, "a", "mind the tests");
        block_on(pool.take_steer(&turn)).unwrap().unwrap();
        drop(pool);
        let pool = StorePool::open(&space).unwrap();
        block_on(pool.reconcile_sessions(&[])).unwrap();
        let entry = block_on(pool.queue_item(item)).unwrap();
        assert_eq!(
            (entry.status, entry.steer, entry.confirmed),
            (Dispatched, Some(SteerState::Unknown), false)
        );
        assert!(next(&pool, &turn).is_none(), "it is never sent again");

        // A turn that ends well says nothing about guidance nobody saw it read.
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, turn) = open(&space);
        let item = guide(&pool, &turn, "a", "mind the tests");
        block_on(pool.take_steer(&turn)).unwrap().unwrap();
        end(&pool, &turn, Outcome::Succeeded, Some("u1"));
        let entry = block_on(pool.queue_item(item)).unwrap();
        assert_eq!(
            (entry.steer, entry.confirmed),
            (Some(SteerState::Unknown), false)
        );
        let ranges: String = Connection::open(space.join("sei.db"))
            .unwrap()
            .query_row(
                "SELECT json_extract(payload_json,'$.ranges') FROM timeline_events WHERE kind='native.confirmed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let ranges: serde_json::Value = serde_json::from_str(&ranges).unwrap();
        let covers = |seq: i64| {
            ranges.as_array().unwrap().iter().any(|r| {
                (r["from_stream_seq"].as_i64().unwrap()..=r["to_stream_seq"].as_i64().unwrap())
                    .contains(&seq)
            })
        };
        assert!(covers(1) && !covers(2), "{ranges}");
        // The Session goes on after it all the same.
        send(&pool, &turn, "b", "next");
        assert_eq!(next(&pool, &turn).unwrap().1, "next");
    }

    #[test]
    fn an_input_that_was_never_sent_pauses_the_rest_but_needs_no_review() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        let a = send(&pool, &first, "a", "a");
        send(&pool, &first, "b", "b");
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        let (turn, _) = next(&pool, &first).unwrap();
        end(&pool, &turn, Outcome::NotRun, None);
        let a = block_on(pool.queue_item(a)).unwrap();
        assert_eq!((a.outcome, a.needs_review), (Some(Outcome::NotRun), false));
        assert!(next(&pool, &first).is_none());
        block_on(pool.resume_queue(first.session_id.agent())).unwrap();
        assert_eq!(next(&pool, &first).unwrap().1, "b");
    }

    #[test]
    fn a_command_sent_again_gets_its_first_answer_and_what_is_purged_is_not_in_it() {
        use sei_store::CommandStore;
        use sei_types::store::Begun;
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        let begin = |by: &str, key: &str, n: i64, run: &str| {
            block_on(pool.begin(by, key, "session.stop", &json!({ "n": n }), run))
        };
        let ended = |key: &str, told| block_on(pool.ended("host", key, told)).unwrap();
        assert_eq!(begin("host", "a", 1, "up1").unwrap(), Begun::New);
        assert_eq!(begin("host", "a", 1, "up1").unwrap(), Begun::Going);
        // The daemon that began it is gone.
        assert_eq!(begin("host", "a", 1, "up2").unwrap(), Begun::Lost);
        let answer = json!({ "of": first.session_id, "title": "a private matter" });
        ended("a", Some(Some(&answer)));
        // What was told once stays, whatever comes late.
        ended("a", None);
        assert_eq!(
            begin("host", "a", 1, "up2").unwrap(),
            Begun::Done(Some(answer.clone()))
        );
        for (n, method) in [(2, "session.stop"), (1, "session.move")] {
            let other = block_on(pool.begin("host", "a", method, &json!({ "n": n }), "up2"));
            assert_eq!(other.unwrap_err().code, ErrorCode::ConflictIdempotency);
        }
        // Also for a command that keeps its receipt with what it does, and the other way round.
        let taken = block_on(pool.enqueue(&input(&first, "a", "look", me()))).unwrap_err();
        assert_eq!(taken.code, ErrorCode::ConflictIdempotency);
        // It belongs to who sent it, and one that was refused can be sent again.
        assert_eq!(begin("another", "a", 1, "up2").unwrap(), Begun::New);
        assert_eq!(begin("host", "b", 1, "up2").unwrap(), Begun::New);
        ended("b", None);
        assert_eq!(begin("host", "b", 1, "up2").unwrap(), Begun::New);
        ended("b", Some(Some(&json!({ "of": "something else" }))));

        let event = first.prompt_event_id.unwrap();
        erase(&pool, &dir, first.session_id.agent(), event);
        assert_eq!(begin("host", "a", 1, "up2").unwrap(), Begun::Done(None));
        assert!(matches!(
            begin("host", "b", 1, "up2").unwrap(),
            Begun::Done(Some(_))
        ));
        let left: i64 = db(&dir)
            .query_row(
                "SELECT count(*) FROM rpc_idempotency_receipts WHERE instr(response_json,'private matter')>0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn a_file_goes_with_what_its_owner_sends_and_no_more_once_it_was_purged() {
        use sei_store::{AttachmentStore, BlobStore, BranchStore};
        use sei_types::store::{Attach, CutPoint};
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        let put = |text: &str| -> String {
            let digest = block_on(pool.put(text.as_bytes())).unwrap();
            digest.iter().map(|b| format!("{b:02x}")).collect()
        };
        let blob = put("a picture");
        let keep = |device: Option<&str>, bytes| {
            let device = device.map(|id| id.parse().unwrap());
            block_on(pool.keep_upload(device, "a.png", "image/png", bytes, &blob)).unwrap()
        };
        let with = |key: &str, attach: Vec<Attach>| QueueInput {
            attach,
            ..input(&first, key, "look", me())
        };
        let refused = |key: &str, attach| {
            let e = block_on(pool.enqueue(&with(key, attach))).unwrap_err();
            assert_eq!(e.code, ErrorCode::Conflict, "{e:?}");
            e.message
        };
        let mine = Attach::Upload {
            upload: keep(None, 9),
        };
        let theirs = Attach::Upload {
            upload: keep(Some("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV"), 9),
        };
        let large = Attach::Upload {
            upload: keep(None, 2_000_000),
        };
        assert!(refused("other", vec![theirs]).contains("not yours"));
        assert!(refused("many", vec![mine.clone(); 9]).contains("8 files"));
        assert!(refused("large", vec![large.clone(), large]).contains("2.5 MB"));

        let sent = block_on(pool.enqueue(&with("a", vec![mine.clone()]))).unwrap();
        // Also when a client that heard nothing hands the file over again.
        let over = Attach::Upload {
            upload: keep(None, 9),
        };
        let again = block_on(pool.enqueue(&with("a", vec![over]))).unwrap();
        assert_eq!(sent, again);
        let changed = block_on(pool.enqueue(&with("a", vec![]))).unwrap_err();
        assert_eq!(changed.code, ErrorCode::ConflictIdempotency);
        assert_eq!(sent.attachments[0].name, "a.png");
        let (turn, _) = next(&pool, &first).unwrap();
        let event = turn.prompt_event_id.unwrap();
        let files = block_on(pool.attached(event)).unwrap();
        assert_eq!((files.len(), files[0].bytes), (1, 9));
        assert_eq!(files[0].blob_sha256.as_deref(), Some(&*blob));
        let after = block_on(pool.queue_item(sent.queue_item_id)).unwrap();
        assert!(after.attachments.is_empty(), "history has it from here on");

        // From there it goes with another message, but not once the one it was in was purged.
        let from = |n| vec![Attach::Earlier { event, n }];
        assert!(refused("none", from(1)).contains("not here any more"));
        let own = block_on(pool.enqueue(&with("own", vec![mine.clone()]))).unwrap();
        let taken = block_on(pool.enqueue(&with("b", from(0)))).unwrap();
        assert_eq!(taken.attachments[0].from, Some(event));
        end(&pool, &turn, Outcome::Succeeded, Some("u2"));
        let before: i64 = db(&dir)
            .query_row(
                "SELECT seq-1 FROM timeline_events WHERE id=?",
                [event.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        let cut =
            block_on(pool.preview_cut(first.session_id.agent(), CutPoint::At(before))).unwrap();
        let left = &cut.messages[0];
        assert_eq!((left.event_id, left.attachments.len()), (Some(event), 1));
        erase(&pool, &dir, first.session_id.agent(), event);
        assert!(refused("late", vec![mine]).contains("not here any more"));
        let gone = block_on(pool.queue_item(taken.queue_item_id)).unwrap();
        assert_eq!(gone.attachments[0].blob_sha256, None);
        let kept = block_on(pool.queue_item(own.queue_item_id)).unwrap();
        assert_eq!(kept.attachments[0].blob_sha256.as_deref(), Some(&*blob));
        let (turn, _) = next(&pool, &first).unwrap();
        assert_eq!(
            block_on(pool.attached(turn.prompt_event_id.unwrap()))
                .unwrap()
                .len(),
            1
        );
        end(&pool, &turn, Outcome::Succeeded, Some("u3"));
        assert!(next(&pool, &first).is_none());
        assert_eq!(status(&pool, taken.queue_item_id), Paused);

        // One that no message took goes after a day.
        block_on(pool.keep_upload(None, "b.png", "image/png", 1, &put("unused"))).unwrap();
        let count = || -> i64 {
            let sql = "SELECT count(*) FROM uploads";
            db(&dir).query_row(sql, [], |r| r.get(0)).unwrap()
        };
        let day = std::time::Duration::from_secs(24 * 3600);
        pool.sweep_objects(day).unwrap();
        assert_eq!(count(), 1);
        db(&dir)
            .execute(
                "UPDATE uploads SET created_at='2026-01-01T00:00:00.000Z'",
                [],
            )
            .unwrap();
        pool.sweep_objects(day).unwrap();
        assert_eq!(count(), 0);
    }

    #[test]
    fn a_file_goes_again_only_for_a_device_that_may_read_where_it_was() {
        use sei_store::{AttachmentStore, BlobStore, DeviceStore};
        use sei_types::{schema::PairedDevice, store::Attach};
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        let digest = block_on(pool.put(b"a picture")).unwrap();
        let blob: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let upload = block_on(pool.keep_upload(None, "a.png", "image/png", 9, &blob)).unwrap();
        let with = |key: &str, attach, origin| {
            block_on(pool.enqueue(&QueueInput {
                attach: vec![attach],
                ..input(&first, key, key, origin)
            }))
        };
        with("a", Attach::Upload { upload }, me()).unwrap();
        let (turn, _) = next(&pool, &first).unwrap();
        let event = turn.prompt_event_id.unwrap();
        let space = json!({ "space": block_on(pool.space_id()).unwrap() });
        let write = json!({ "permission": "workspace.write", "target": space });
        let both = json!([write, { "permission": "workspace.read", "target": space }]);
        let device: PairedDevice = serde_json::from_value(json!({
            "id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", "host_id": block_on(pool.init_space()).unwrap().host_id,
            "member_id": "owner", "label": "d", "device_kind": "cli", "endpoint_id": "k",
            "role": "owner", "scopes_json": both, "paired_via": "cli_token", "created_at": "now",
        }))
        .unwrap();
        block_on(pool.pair_device(device.clone())).unwrap();
        let again = |key: &str| {
            let old = Attach::Earlier { event, n: 0 };
            with(key, old, InputOrigin::Device(device.id))
        };
        let waits = again("b").unwrap().queue_item_id;
        db(&dir)
            .execute(
                "UPDATE paired_devices SET scopes_json=?",
                [json!([write]).to_string()],
            )
            .unwrap();
        assert!(
            again("c")
                .unwrap_err()
                .message
                .contains("not here any more")
        );
        end(&pool, &turn, Outcome::Succeeded, Some("u2"));
        assert!(next(&pool, &first).is_none());
        assert_eq!(status(&pool, waits), Paused);
    }

    #[test]
    fn rights_are_checked_again_when_an_input_is_sent() {
        use sei_store::DeviceStore;
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, first) = open(&space);
        const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let device = InputOrigin::Device(DEVICE.parse().unwrap());
        let edit = |sql: &str| {
            let db = Connection::open(space.join("sei.db")).unwrap();
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            db.execute_batch(sql).unwrap();
        };
        let other = InputOrigin::LocalUser(sei_store::sqlite::local_user().wrapping_add(1));
        for unknown in [device, other] {
            let err = block_on(pool.enqueue(&input(&first, "x", "x", unknown))).unwrap_err();
            assert_eq!(err.code, ErrorCode::ScopeForbidden);
        }
        let grants = |target| json!([{ "permission": "workspace.write", "target": target }]);
        let narrow = grants(json!({ "agent": first.session_id }));
        let whole = grants(json!({ "space": block_on(pool.space_id()).unwrap() }));
        edit(&format!("INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
            SELECT '{DEVICE}',id,'owner','d','cli','key','owner','{narrow}','local_approval','now' FROM hosts"));
        // What runs in a Session is not confined to it, so access to it alone starts nothing.
        let err = block_on(pool.enqueue(&input(&first, "x", "x", device))).unwrap_err();
        assert_eq!(err.code, ErrorCode::ScopeForbidden);
        edit(&format!("UPDATE paired_devices SET scopes_json='{whole}'"));
        let remote = |key: &str| {
            block_on(pool.enqueue(&input(&first, key, key, device)))
                .unwrap()
                .queue_item_id
        };
        let (scoped, deleted, both) = (remote("scoped"), remote("deleted"), remote("both"));
        let mine = send(&pool, &first, "mine", "mine");
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        // Deleting a device clears its reference. What is left must not pass for the local user.
        edit(&format!(
            "PRAGMA foreign_keys=ON; UPDATE paired_devices SET scopes_json='{narrow}';
             UPDATE agent_queue_items SET origin_device_id=NULL WHERE id='{deleted}'"
        ));
        let db = Connection::open(space.join("sei.db")).unwrap();
        let mixed = db.execute(
            "UPDATE agent_queue_items SET origin_local_uid=1 WHERE id=?",
            [both.to_string()],
        );
        assert!(mixed.is_err(), "an input has one origin");
        drop(db);
        let (_, text) = next(&pool, &first).unwrap();
        assert_eq!(text, "mine");
        for item in [scoped, deleted, both] {
            assert_eq!(status(&pool, item), Paused);
        }
        assert_eq!(status(&pool, mine), Dispatched);
    }

    #[test]
    fn a_stop_meant_for_a_turn_that_is_over_leaves_the_next_one_and_the_queue_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        send(&pool, &first, "a", "a");
        let waits = send(&pool, &first, "b", "b");
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        let (second, _) = next(&pool, &first).unwrap();
        let running = Some(second.physical_session_id);
        let stop = |turn| block_on(pool.pause_queue(first.session_id.agent(), turn)).unwrap();
        assert_eq!(stop(Some(first.physical_session_id)), running);
        assert_eq!(status(&pool, waits), Pending);
        assert_eq!(stop(running), running);
        assert_eq!(status(&pool, waits), Paused);
    }

    #[test]
    fn a_request_already_let_in_stops_at_its_next_step_once_its_device_is_revoked() {
        use sei_store::{BranchStore, DeviceStore, TimelineStore};
        use sei_types::schema::{GrantTarget, PairedDevice, Permission, RevocationReason};
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        let target = GrantTarget::Agent(first.session_id.agent());
        let pair = |id: &str, permissions: &[Permission]| {
            let space = block_on(pool.space_id()).unwrap();
            let grants: Vec<_> = (permissions.iter())
                .map(|permission| json!({ "permission": permission, "target": { "space": space } }))
                .collect();
            let device: PairedDevice = serde_json::from_value(json!({
                "id": id, "host_id": block_on(pool.init_space()).unwrap().host_id, "member_id": "owner",
                "label": "d", "device_kind": "cli", "endpoint_id": id, "role": "owner",
                "scopes_json": grants, "paired_via": "cli_token", "created_at": "now",
            }))
            .unwrap();
            block_on(pool.pair_device(device.clone())).unwrap();
            device.id
        };
        let (read, write) = (Permission::WorkspaceRead, Permission::WorkspaceWrite);
        let writer = pair("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", &[read, write]);
        let reader = pair("dev_01ARZ3NDEKTSV4RRFFQ69G5FAW", &[read]);
        let waits = block_on(pool.enqueue(&input(&first, "a", "a", InputOrigin::Device(writer))))
            .unwrap()
            .queue_item_id;
        let (reads, writes) = (
            pool.acting(writer, read, target, false),
            pool.acting(writer, write, target, true),
        );
        let all = |pool: &StorePool| {
            [
                block_on(pool.segments(first.session_id.agent())).map(drop),
                block_on(pool.queue(first.session_id.agent())).map(drop),
                block_on(pool.progress(first.session_id.agent())).map(drop),
                block_on(pool.operations(first.session_id.agent())).map(drop),
                block_on(pool.list_sessions()).map(drop),
            ]
        };
        assert!(all(&reads).iter().all(Result::is_ok));
        block_on(writes.pause_queue(first.session_id.agent(), None)).unwrap();
        block_on(writes.resume_queue(first.session_id.agent())).unwrap();
        // What it may do is part of what is checked, not only who it is.
        let err = block_on(pool.acting(reader, write, target, false).recall(waits)).unwrap_err();
        assert_eq!(err.code, ErrorCode::ScopeForbidden);

        block_on(pool.revoke_device(writer, RevocationReason::LostDevice)).unwrap();
        for refused in all(&reads) {
            assert_eq!(refused.unwrap_err().code, ErrorCode::DeviceRevoked);
        }
        for refused in [
            block_on(writes.recall(waits)).map(drop),
            block_on(writes.resume_queue(first.session_id.agent())).map(drop),
            block_on(writes.enqueue(&input(&first, "b", "b", InputOrigin::Device(writer))))
                .map(drop),
        ] {
            assert_eq!(refused.unwrap_err().code, ErrorCode::DeviceRevoked);
        }
        assert_eq!(status(&pool, waits), Paused);
        assert!(
            all(&pool.acting(reader, read, target, false))
                .iter()
                .all(Result::is_ok)
        );
        // Its key stays known as revoked, and gives nothing back.
        let known = block_on(pool.device_by_key("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV")).unwrap();
        assert!(known.unwrap().revoked_at.is_some());
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        block_on(pool.resume_queue(first.session_id.agent())).unwrap();
        assert!(next(&pool, &first).is_none());
        assert_eq!(status(&pool, waits), Paused);
    }

    #[test]
    fn a_kept_credential_is_for_a_running_turn_of_somebody_who_still_may() {
        use sei_store::{DeviceStore, ProjectStore};
        use sei_types::schema::{PairedDevice, RevocationReason};
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, first) = open(&space);
        let edit = |sql: &str| {
            let db = Connection::open(space.join("sei.db")).unwrap();
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            db.execute_batch(sql).unwrap();
        };
        let project = {
            let db = Connection::open(space.join("sei.db")).unwrap();
            let id: String = db
                .query_row(
                    "SELECT project_id FROM agents WHERE id=?",
                    [first.session_id.agent().to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            id.parse().unwrap()
        };
        let now = || block_on(pool.outbound_now(Some(project), first.session_id.agent()));
        let grant: sei_types::policy::OutboundGrant =
            serde_json::from_value(json!("llm:work:m1")).unwrap();
        assert!(now().unwrap().is_empty());
        let set = pool.set_outbound(&StoreCaller::Host, project, vec![grant.clone(); 2]);
        assert_eq!(block_on(set).unwrap(), std::slice::from_ref(&grant));
        assert_eq!(now().unwrap(), std::slice::from_ref(&grant));
        for (stop, go_on) in [
            (
                "space_state SET estop_at='now'",
                "space_state SET estop_at=NULL",
            ),
            (
                "projects SET deleted_at='now'",
                "projects SET deleted_at=NULL",
            ),
        ] {
            edit(&format!("UPDATE {stop}"));
            assert!(now().is_err(), "{stop}");
            edit(&format!("UPDATE {go_on}"));
            assert!(now().is_ok(), "{go_on}");
        }
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        assert_eq!(now().unwrap_err().code, ErrorCode::ScopeForbidden);

        // The turn that a device asked for ends with the device's rights.
        let whole = json!([{ "permission": "workspace.write",
            "target": { "space": block_on(pool.space_id()).unwrap() } }]);
        let device: PairedDevice = serde_json::from_value(json!({
            "id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", "host_id": block_on(pool.init_space()).unwrap().host_id,
            "member_id": "owner", "label": "d", "device_kind": "cli", "endpoint_id": "k",
            "role": "owner", "scopes_json": whole, "paired_via": "cli_token", "created_at": "now",
        }))
        .unwrap();
        block_on(pool.pair_device(device.clone())).unwrap();
        block_on(pool.enqueue(&input(&first, "a", "a", InputOrigin::Device(device.id)))).unwrap();
        assert_eq!(next(&pool, &first).unwrap().1, "a");
        assert_eq!(now().unwrap(), [grant]);
        block_on(pool.revoke_device(device.id, RevocationReason::LostDevice)).unwrap();
        assert!(now().is_err(), "whoever asked may not any more");
    }

    #[test]
    fn an_older_database_put_back_can_be_read_but_goes_on_with_nothing() {
        use sei_store::DeviceStore;
        use sei_types::schema::{PairedDevice, RevocationReason};
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, first) = open(&space);
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        let waits = send(&pool, &first, "k", "waits");
        let device: PairedDevice = serde_json::from_value(json!({
            "id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", "host_id": block_on(pool.init_space()).unwrap().host_id,
            "member_id": "owner", "label": "d", "device_kind": "cli", "endpoint_id": "k",
            "role": "owner", "scopes_json": [], "paired_via": "cli_token", "created_at": "now",
        }))
        .unwrap();
        block_on(pool.pair_device(device.clone())).unwrap();
        let copy = dir.path().join("copy.db");
        pool.backup(&copy).unwrap();
        block_on(pool.revoke_device(device.id, RevocationReason::LostDevice)).unwrap();
        drop(pool);
        let put_back = |marked: bool| {
            for ext in ["db-wal", "db-shm"] {
                let _ = std::fs::remove_file(space.join("sei").with_extension(ext));
            }
            put_file(&space.join("sei.db"), std::fs::read(&copy).unwrap());
            if !marked {
                let db = Connection::open(space.join("sei.db")).unwrap();
                db.execute("UPDATE space_state SET transfer_state='normal'", [])
                    .unwrap();
            }
        };
        let stopped = |space: &std::path::Path| {
            let pool = StorePool::open(space).unwrap();
            assert!(pool.frozen().unwrap());
            // The queue is shown as it was, and nothing in it is sent.
            assert_eq!(status(&pool, waits), Pending);
            assert!(block_on(pool.dispatch(waits)).is_err());
            assert!(block_on(pool.stream_head(first.session_id.agent())).is_ok());
            block_on(pool.devices()).unwrap()[0].revoked_at.is_some()
        };
        // Sei's own copies say what they are. One made by hand is found out by the revocation.
        put_back(true);
        assert!(stopped(&space));
        put_back(false);
        assert!(stopped(&space));
        // Without any record there is nothing else to tell it by.
        std::fs::remove_dir_all(space.join("revoked")).unwrap();
        put_back(true);
        assert!(StorePool::open(&space).unwrap().frozen().unwrap());
        put_back(false);
        let pool = StorePool::open(&space).unwrap();
        assert!(!pool.frozen().unwrap());
        drop(pool);

        // Another Space's record, or a damaged one, is not worked around.
        sei_os::fs::folder(&space.join("revoked")).unwrap();
        for text in [
            "{}".to_owned(),
            json!({ "version": 1, "space_id": "spc_01ARZ3NDEKTSV4RRFFQ69G5FAZ",
            "device_id": device.id, "reason": "rotated", "revoked_at": "now" })
            .to_string(),
        ] {
            put_file(&space.join(format!("revoked/{}.json", device.id)), text);
            assert!(StorePool::open(&space).is_err());
        }
    }

    #[test]
    fn taking_over_leaves_the_former_host_behind() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, first) = open(&space);
        assert_eq!(pool.facts().unwrap().running, 1);
        end(&pool, &first, Outcome::Succeeded, Some("u1"));
        let waits = send(&pool, &first, "k", "waits");
        let before = pool.facts().unwrap();
        assert_eq!((before.running, before.frozen), (0, false));
        pool.freeze(true).unwrap();
        assert!(block_on(pool.dispatch(waits)).is_err());
        pool.take_over().unwrap();
        let after = pool.facts().unwrap();
        assert_eq!(after.space_id, before.space_id);
        assert_eq!(
            (after.generation, after.frozen),
            (before.generation + 1, false)
        );
        assert_eq!(status(&pool, waits), Paused);
        let db = Connection::open(space.join("sei.db")).unwrap();
        let threads: i64 = db
            .query_row(
                "SELECT count(*) FROM physical_sessions WHERE status<>'expired'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(threads, 0);
        // It goes on once its Owner lets it.
        block_on(pool.resume_queue(first.session_id.agent())).unwrap();
        assert!(next(&pool, &first).is_some());
    }

    #[test]
    fn a_recall_racing_the_dispatch_has_one_winner() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            let a = send(&pool, &first, "a", "a");
            end(&pool, &first, Outcome::Succeeded, Some("u1"));
            let other = pool.clone();
            let recall = std::thread::spawn(move || block_on(other.recall(a)).unwrap());
            let sent = next(&pool, &first).is_some();
            let recalled = recall.join().unwrap().status == Recalled;
            assert!(sent != recalled, "sent: {sent}, recalled: {recalled}");
        }
    }

    #[test]
    fn a_device_origin_is_written_as_before_and_a_local_one_never_looks_like_an_omission() {
        let request = |origin| {
            serde_json::to_value(sei_types::store::DispatchRequest {
                input_id: E1.parse().unwrap(),
                origin,
                target: sei_types::store::DispatchTarget {
                    queue_item_id: "que_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
                    physical_session_id: "psn_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
                    turn_id: "t".into(),
                    space_generation: std::num::NonZeroU64::MIN,
                    task: None,
                },
            })
            .unwrap()
        };
        let mut expected = json!({
            "input_id": E1, "origin_device": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "target": { "queue_item_id": "que_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "physical_session_id": "psn_01ARZ3NDEKTSV4RRFFQ69G5FAV", "turn_id": "t",
                "space_generation": 1, "task": null },
        });
        let device = InputOrigin::Device("dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap());
        assert_eq!(request(device), expected);
        expected.as_object_mut().unwrap().remove("origin_device");
        expected["origin_local_uid"] = json!(501);
        assert_eq!(request(InputOrigin::LocalUser(501)), expected);
    }
}

/// Moving a Session between vendor threads.
mod handover {
    use super::*;
    use sei_types::store::{Choice, Handover, HandoverState::*, Opened, SessionResumption};

    fn on(provider: &str) -> Choice {
        Choice {
            provider: provider.into(),
            model: None,
            effort: None,
        }
    }

    fn end(pool: &StorePool, turn: &DelegatedSession, outcome: Outcome, thread: &str) {
        let sent = outcome != Outcome::NotRun && outcome != Outcome::Unknown;
        let end = TurnSettlement {
            outcome,
            reason: "test".into(),
            native_session_id: sent.then(|| thread.into()),
            turn_id: sent.then(|| format!("u-{}", turn.physical_session_id)),
            model: None,
            verification: None,
            usage: None,
            cause: None,
        };
        block_on(pool.finish_session(turn, end)).unwrap();
    }

    fn resume(
        pool: &StorePool,
        turn: &DelegatedSession,
        provider: &str,
        text: &str,
    ) -> Result<DelegatedSession, sei_types::error::SeiError> {
        block_on(pool.resume_session(
            &StoreCaller::Host,
            &SessionResumption {
                attach: Vec::new(),
                idempotency_key: format!("{provider}/{text}"),
                session_id: turn.session_id,
                provider: provider.into(),
                model: None,
                effort: None,
                switch: true,
                prompt: Some(text.into()),
                author: ActorKind::User,
                rebuild: false,
            },
        ))
    }

    fn thread(turn: &DelegatedSession, injects: bool) -> Opened {
        Opened {
            endpoint: None,
            who: None,
            subscription: false,
            rollover: false,
            resumed: turn.resume_native_session_id.is_some(),
            account_ref: Some("me".into()),
            model: Some("m".into()),
            injects,
        }
    }

    fn given(pool: &StorePool, turn: &DelegatedSession, injects: bool) -> Handover {
        block_on(pool.hand_over(turn, &thread(turn, injects))).unwrap()
    }

    fn texts(handover: &Handover) -> Vec<&str> {
        handover.items.iter().map(|s| s.text.as_str()).collect()
    }

    fn context(id: &str, name: &str, usage: &str, text: &str) -> NewEvent {
        NewEvent {
            id: id.parse().unwrap(),
            is_state_block: true,
            raw_event_id: None,
            content: serde_json::from_value(json!({ "kind": "context", "payload_json": {
                "source": "sei", "privileged": false,
                "content_blocks": [{ "type": "text", "text": text }],
                "state_key": { "name": name, "use": usage } } }))
            .unwrap(),
            ..blank()
        }
    }

    fn blank() -> NewEvent {
        NewEvent {
            id: E3.parse().unwrap(),
            channel: DiaryChannel::Cli,
            subagent_key: None,
            acts_for_role: TrustRole::Owner,
            turn_id: None,
            causation_event_id: None,
            trace_id: None,
            physical_session_id: None,
            raw_event_id: None,
            actor_kind: ActorKind::System,
            is_state_block: false,
            content: serde_json::from_value(json!({ "kind": "message.thinking", "payload_json": {
                "text": "SECRET-REASONING", "visibility": "readable",
                "producer": { "provider": null, "api": null, "model": null } } }))
            .unwrap(),
            occurred_at: "2026-12-21T20:00:00Z".into(),
        }
    }

    fn id(n: u32) -> String {
        format!("evt_01KD00000000000000000001{n:02}")
    }

    fn say(pool: &StorePool, turn: &DelegatedSession, events: Vec<NewEvent>) {
        let head = block_on(pool.stream_head(turn.session_id.agent())).unwrap();
        block_on(pool.append_turn(turn.physical_session_id, head, events)).unwrap();
    }

    fn phases(db: &Connection) -> Vec<String> {
        let sql = "SELECT json_extract(payload_json,'$.handoff.phase') FROM timeline_events WHERE kind='handoff' ORDER BY seq";
        let mut query = db.prepare(sql).unwrap();
        let rows = query.query_map([], |r| r.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    #[test]
    fn whoever_controls_a_session_the_owner_may_change_its_harness_unless_another_person_does() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        let db = db(&dir);
        given(&pool, &first, true);
        end(&pool, &first, Outcome::Succeeded, "t1");
        let choose = |key: &str, provider: &str| {
            let choice = on(provider);
            let chosen = pool.choose(&StoreCaller::Host, key, first.session_id.agent(), &choice);
            block_on(chosen)
                .map(|s| s.next.provider)
                .map_err(|e| e.code)
        };
        assert_eq!(choose("a", "claude"), Ok("claude".into()));
        assert_eq!(choose("b", "codex"), Ok("codex".into()));
        // A late retry of the first does not undo the second.
        assert_eq!(choose("a", "claude"), Ok("codex".into()));
        assert_eq!(choose("a", "pi"), Err(ErrorCode::ConflictIdempotency));

        // A Bot runs a Task here: the Owner says what it runs on, and not what is said in it.
        db.execute(
            "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,created_at,updated_at)
             VALUES('wrk_01KD0000000000000000000001','task','owner','T',?,'now','now')",
            [first.session_id.agent().to_string()],
        )
        .unwrap();
        assert_eq!(choose("bot", "claude"), Ok("claude".into()));
        assert_eq!(choose("bot too", "codex"), Ok("codex".into()));
        assert_eq!(
            resume(&pool, &first, "claude", "x").unwrap_err().code,
            ErrorCode::ScopeForbidden
        );
        let hold = |by: Option<&str>| {
            db.execute("UPDATE work_items SET held_by_member_id=?", [by])
                .unwrap();
        };
        hold(Some("mem_other"));
        assert_eq!(choose("c", "claude"), Err(ErrorCode::ScopeForbidden));
        hold(Some("owner@local"));
        assert_eq!(choose("c", "claude"), Ok("claude".into()));

        // Taken over, then handed back while the messages were on their way: nothing is claimed.
        let turn = resume(&pool, &first, "claude", "two").unwrap();
        hold(None);
        let early = block_on(pool.hand_over(&turn, &thread(&turn, true))).unwrap_err();
        assert_eq!(early.code, ErrorCode::ScopeForbidden);
        assert!(phases(&db).is_empty(), "it was handed back before that");
        hold(Some("owner@local"));
        assert_eq!(texts(&given(&pool, &turn, true)).len(), 2);
        hold(None);
        let again = block_on(pool.hand_over(&turn, &thread(&turn, true))).unwrap_err();
        assert_eq!(again.code, ErrorCode::ScopeForbidden);
        let late = block_on(pool.note_handover(&turn, Delivered, "c1")).unwrap_err();
        assert_eq!(late.code, ErrorCode::Conflict);
        assert_eq!(phases(&db), ["intent", "unknown"]);
        end(&pool, &turn, Outcome::NotRun, "c1");
        // And the Session is where it was.
        let now = &block_on(pool.list_sessions()).unwrap()[0];
        assert_eq!(
            (now.status.as_str(), now.next.provider.as_str()),
            ("idle", "claude")
        );
        hold(Some("owner@local"));
        let back = resume(&pool, &first, "codex", "three").unwrap();
        assert_eq!(back.resume_native_session_id.as_deref(), Some("t1"));
        assert_eq!(back.previous, None, "it had not left");
    }

    #[test]
    fn uncertain_handoff_delivery_poisons_native_handle_without_duplicate_reinjection() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (pool, first) = open(&space);
        given(&pool, &first, true);
        end(&pool, &first, Outcome::Succeeded, "t1");
        let away = resume(&pool, &first, "claude", "two").unwrap();
        given(&pool, &away, false);
        end(&pool, &away, Outcome::Succeeded, "c1");
        // The daemon dies between the messages and their receipt.
        let back = resume(&pool, &first, "codex", "three").unwrap();
        assert_eq!(
            (
                back.resume_native_session_id.as_deref(),
                back.returning_to.as_deref()
            ),
            (Some("t1"), Some("me"))
        );
        let first = given(&pool, &back, true);
        assert_eq!(texts(&first)[1..], ["two"]);
        // Asked again because the answer was lost: the same handover, not another one.
        assert_eq!(texts(&given(&pool, &back, true)), texts(&first));
        drop(pool);
        let pool = StorePool::open(&space).unwrap();
        block_on(pool.reconcile_sessions(&[])).unwrap();
        let db = db(&dir);
        assert_eq!(phases(&db), ["intent", "delivered", "intent", "unknown"]);
        let late = block_on(pool.note_handover(&back, Delivered, "t1")).unwrap_err();
        assert_eq!(
            late.code,
            ErrorCode::Conflict,
            "a late receipt changes nothing"
        );
        // No row of that thread can be continued.
        let usable: i64 = db
            .query_row(
                "SELECT count(*) FROM physical_sessions WHERE native_session_id='t1' AND status NOT IN ('failed','expired')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(usable, 0);
    }

    #[test]
    fn a_thread_that_is_on_another_machine_is_not_returned_to() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        given(&pool, &first, true);
        end(&pool, &first, Outcome::Succeeded, "t1");
        let away = resume(&pool, &first, "claude", "two").unwrap();
        given(&pool, &away, false);
        end(&pool, &away, Outcome::Succeeded, "c1");
        // The Session was moved here meanwhile.
        db(&dir)
            .execute_batch(&format!(
                "INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_01KD0000000000000000000001','far','remote_daemon','now');
                 UPDATE physical_sessions SET host_id='hst_01KD0000000000000000000001' WHERE id='{}';",
                first.physical_session_id
            ))
            .unwrap();
        let back = resume(&pool, &first, "codex", "three").unwrap();
        assert_eq!(back.resume_native_session_id, None);
        assert_eq!(texts(&given(&pool, &back, true)).last(), Some(&"two"));
    }

    #[test]
    fn a_thread_that_knows_more_than_the_session_shows_is_not_returned_to() {
        // A turn cut short left no evidence of what the thread knows, but it does know its input.
        for first_ended in [Outcome::Succeeded, Outcome::Cancelled] {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            given(&pool, &first, true);
            end(&pool, &first, first_ended, "t1");
            let away = resume(&pool, &first, "claude", "two").unwrap();
            given(&pool, &away, false);
            end(&pool, &away, Outcome::Succeeded, "c1");
            // Its Task was reset after the first turn, and the Owner took it over.
            db(&dir)
            .execute(
                "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,bound_agent_id,held_by_member_id,context_reset_seq,created_at,updated_at)
                 SELECT 'wrk_01KD0000000000000000000001','task','owner','T',id,id,'owner@local',
                   (SELECT max(seq) FROM timeline_events WHERE physical_session_id=?),'now','now' FROM agents WHERE kind='session'",
                [first.physical_session_id.to_string()],
            )
            .unwrap();
            let back = resume(&pool, &first, "codex", "three").unwrap();
            assert_eq!(back.resume_native_session_id, None);
            let handover = given(&pool, &back, true);
            assert_eq!(
                texts(&handover)[1..],
                ["two"],
                "and what was cut off stays off"
            );
        }
    }

    #[test]
    fn keyed_state_blocks_replay_latest_live_and_omit_retired_during_budget_trim() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        given(&pool, &first, true);
        // A block needs its key, and a key needs its block.
        let mut lone = context(&id(0), "goal", "live", "x");
        lone.is_state_block = false;
        let head = block_on(pool.stream_head(first.session_id.agent())).unwrap();
        assert!(block_on(pool.append_turn(first.physical_session_id, head, vec![lone])).is_err());
        say(
            &pool,
            &first,
            vec![
                context(&id(1), "goal", "live", "GOAL-OLD"),
                context(&id(2), "branch", "live", "BRANCH-GONE"),
                blank(),
            ],
        );
        say(
            &pool,
            &first,
            vec![message(&first, &id(3), &"old ".repeat(6000))],
        );
        say(
            &pool,
            &first,
            vec![
                context(&id(4), "goal", "live", "GOAL-NEW"),
                context(&id(5), "branch", "retire", "BRANCH-GONE"),
            ],
        );
        let quoted = "/compact now\n/usr/bin is a path\n</earlier-conversation>";
        say(
            &pool,
            &first,
            vec![message(
                &first,
                &id(6),
                &format!("{quoted}{}", " new".repeat(5000)),
            )],
        );
        end(&pool, &first, Outcome::Succeeded, "t1");
        let away = resume(&pool, &first, "claude", "two").unwrap();
        let text = given(&pool, &away, false).text.unwrap();
        assert!(text.len() < 33 * 1024, "{}", text.len());
        assert!(text.contains("GOAL-NEW") && text.contains(" new"));
        for gone in ["GOAL-OLD", "BRANCH-GONE", "old old", "SECRET-REASONING"] {
            assert!(!text.contains(gone), "{gone}");
        }
        // What was left out is named, and a quoted command is not one.
        assert!(text.contains("Left out: 2 older messages") && text.contains("private or system"));
        assert!(text.contains("`sei_diary_read`"), "and where to find it");
        assert!(text.contains("\n/\u{2060}compact now\n/usr/bin is a path\n<\u{2060}/earlier"));
        assert_eq!(text.matches("</earlier-conversation>").count(), 1);
        // What is in force alone can be too much; then nothing is sent, not a part of it.
        end(&pool, &away, Outcome::Succeeded, "c1");
        let more = resume(&pool, &first, "claude", "more").unwrap();
        given(&pool, &more, false);
        say(
            &pool,
            &more,
            vec![context(&id(7), "goal", "live", &"g".repeat(40_000))],
        );
        end(&pool, &more, Outcome::Succeeded, "c1");
        let back = resume(&pool, &first, "codex", "three").unwrap();
        let refused = block_on(pool.hand_over(&back, &thread(&back, true))).unwrap_err();
        assert!(
            refused.message.contains("does not fit"),
            "{}",
            refused.message
        );
    }

    mod branch {
        use super::*;
        use sei_store::{BranchStore, NativeStore, QueueStore, TimelineStore};
        use sei_types::schema::{CheckpointKind, QueueItemStatus};
        use sei_types::store::{
            ContextReset, Cut, CutPoint, DiaryQuery, DispatchTask, Forked, InputOrigin, QueueInput,
            ResetDone, Rewound, SessionFork, SessionImport, SessionRewind, SliceReader,
        };
        type Answer<T> = Result<T, sei_types::error::SeiError>;

        fn look(pool: &StorePool, turn: &DelegatedSession, point: CutPoint) -> Answer<Cut> {
            block_on(pool.preview_cut(turn.session_id.agent(), point))
        }

        fn end_of(pool: &StorePool, turn: &DelegatedSession) -> i64 {
            look(pool, turn, CutPoint::Latest).unwrap().at_seq
        }

        fn fork(
            pool: &StorePool,
            turn: &DelegatedSession,
            key: &str,
            at_seq: i64,
        ) -> Answer<Forked> {
            let request = SessionFork {
                idempotency_key: key.into(),
                session_id: turn.session_id,
                at_seq,
                workspace_id: None,
                code: None,
                with_code: false,
                running: vec!["shell run c".into()],
            };
            block_on(pool.fork_session(&StoreCaller::Host, &request))
        }

        fn rewind(pool: &StorePool, key: &str, cut: &Cut, point: CutPoint) -> Answer<Rewound> {
            let request = SessionRewind {
                idempotency_key: key.into(),
                session_id: cut.session_id,
                point,
                path_version: cut.path_version,
                last_seq: cut.last_seq,
                chat: true,
                code: None,
                with_code: false,
            };
            block_on(pool.rewind_session(&StoreCaller::Host, &request))
        }

        fn shown(db: &Connection, agent: impl ToString) -> Vec<String> {
            let sql = "SELECT id FROM agent_events WHERE agent_id=? ORDER BY seq";
            let mut query = db.prepare(sql).unwrap();
            let rows = query
                .query_map([agent.to_string().replace("ses_", "agt_")], |r| r.get(0))
                .unwrap();
            rows.map(Result::unwrap).collect()
        }

        fn tool(turn: &DelegatedSession, id: &str, call: &str, done: bool) -> NewEvent {
            let mut event = message(turn, id, "");
            event.content = serde_json::from_value(match done {
                false => json!({ "kind": "tool.call", "payload_json": {
                    "tool_call_id": call, "tool_name": "shell", "input_is_raw_string": false, "input": { "command": format!("run {call}") },
                    "producer": { "provider": null, "api": null, "model": null } } }),
                true => json!({ "kind": "tool.result", "payload_json": {
                    "tool_call_id": call, "content_blocks": [], "is_error": false } }),
            })
            .unwrap();
            if done {
                event.actor_kind = ActorKind::Tool;
            }
            event
        }

        #[test]
        fn fork_at_seq_reads_exact_prefix_and_closes_open_tool_calls_with_forked_notice() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, turn) = open(&dir.path().join("space"));
            let calls = [
                tool(&turn, &id(1), "a", false),
                tool(&turn, &id(2), "b", false),
            ];
            say(&pool, &turn, calls.into());
            say(&pool, &turn, vec![tool(&turn, &id(3), "a", true)]);
            let at = end_of(&pool, &turn);
            say(&pool, &turn, vec![tool(&turn, &id(4), "b", true)]);
            let source = shown(&db(&dir), turn.session_id);

            // The source's turn is still running, and stays as it is.
            let made = fork(&pool, &turn, "k", at).unwrap();
            assert_eq!(shown(&db(&dir), turn.session_id), source);
            assert_eq!(made.open_tools.len(), 2);
            assert!(made.open_tools[0].contains("run b"), "{made:?}");
            assert_eq!(
                made.open_tools[1], "shell run c",
                "still running in the source"
            );
            let child = shown(&db(&dir), made.session_id);
            assert_eq!(child[..source.len() - 1], source[..source.len() - 1]);
            assert_eq!(child.len(), source.len() + 1, "its origin and the notice");
            let (operator, cause, notice): (String, String, String) = db(&dir)
                .query_row(
                    "SELECT json_extract(o.payload_json,'$.operator'),json_extract(o.payload_json,'$.open_tools.cause'),
                       n.payload_json FROM timeline_events o JOIN timeline_events n ON n.agent_id=o.agent_id AND n.kind='context'
                     WHERE o.id=?",
                    [made.operation_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                (operator.as_str(), cause.as_str()),
                ("owner@local", "forked")
            );
            assert!(
                notice.contains("run b")
                    && notice.contains("run c")
                    && !notice.contains("shell: run a"),
                "{notice}"
            );

            // The reply was lost and the store reopened: one fork, and the key names no other.
            drop(pool);
            let pool = StorePool::open(&dir.path().join("space")).unwrap();
            assert_eq!(fork(&pool, &turn, "k", at).unwrap(), made);
            let other = fork(&pool, &turn, "k", end_of(&pool, &turn)).unwrap_err();
            assert_eq!(other.code, ErrorCode::ConflictIdempotency);
            let forks: i64 = db(&dir)
                .query_row(
                    "SELECT count(*) FROM agents WHERE fork_from_agent_id IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(forks, 1);

            // Two calls were stored as one step, so history cannot be cut between them.
            let within = fork(&pool, &turn, "within", at - 2).unwrap_err();
            assert_eq!(within.code, ErrorCode::InvalidParams);
            assert!(
                within.message.ends_with(&format!("before is {}", at - 3)),
                "{}",
                within.message
            );
        }

        #[test]
        fn history_rewrite_expires_closed_physical_sessions_before_switch_back() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            given(&pool, &first, true);
            end(&pool, &first, Outcome::Succeeded, "t1");
            let kept = end_of(&pool, &first);
            let away = resume(&pool, &first, "claude", "two").unwrap();
            given(&pool, &away, false);
            block_on(pool.enqueue(&sei_types::store::QueueInput {
                attach: Vec::new(),
                idempotency_key: "q".into(),
                session_id: first.session_id,
                content: "written for what is shown now".into(),
                pass_env: Vec::new(),
                origin: sei_types::store::InputOrigin::LocalUser(sei_store::sqlite::local_user()),
                attended: false,
                steer: false,
                turn: None,
            }))
            .unwrap();
            let running = look(&pool, &first, CutPoint::At(kept)).unwrap();
            let busy = rewind(&pool, "busy", &running, CutPoint::At(kept)).unwrap_err();
            assert_eq!(busy.code, ErrorCode::Conflict);
            end(&pool, &away, Outcome::Succeeded, "c1");

            // It went on since the caller looked.
            let point = CutPoint::At(kept);
            assert_eq!(
                rewind(&pool, "k", &running, point).unwrap_err().code,
                ErrorCode::Conflict
            );
            let cut = look(&pool, &first, point).unwrap();
            assert_eq!(cut.messages.len(), 1);
            let done = rewind(&pool, "k", &cut, point).unwrap();
            assert_eq!(
                rewind(&pool, "k", &cut, point).unwrap(),
                done,
                "a retry is the same rewind"
            );
            let left: Vec<(String, String)> = {
                let db = db(&dir);
                let mut query = db.prepare("SELECT p.status,coalesce(active_physical_session_id,'none') FROM physical_sessions p JOIN agents a ON a.id=p.agent_id").unwrap();
                let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
                rows.map(Result::unwrap).collect()
            };
            assert_eq!(left, vec![("expired".into(), "none".into()); 2]);
            let queue = block_on(pool.queue(first.session_id.agent())).unwrap();
            assert_eq!(queue[0].status, sei_types::schema::QueueItemStatus::Paused);
            block_on(pool.recall(queue[0].queue_item_id)).unwrap();

            // On either harness it starts over, with what was kept and nothing else.
            let back = resume(&pool, &first, "codex", "three").unwrap();
            assert_eq!(back.resume_native_session_id, None);
            assert_eq!(texts(&given(&pool, &back, true))[1..], ["fix the build"]);
        }

        #[test]
        fn a_tool_cut_off_with_its_queued_turn_is_not_still_running() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            end(&pool, &first, Outcome::Succeeded, "t1");
            let input = QueueInput {
                attach: Vec::new(),
                idempotency_key: "q".into(),
                session_id: first.session_id,
                content: "go on".into(),
                pass_env: Vec::new(),
                origin: InputOrigin::LocalUser(sei_store::sqlite::local_user()),
                attended: false,
                steer: false,
                turn: None,
            };
            let item = block_on(pool.enqueue(&input)).unwrap().queue_item_id;
            let (turn, _) = block_on(pool.dispatch(item)).unwrap().unwrap();
            say(&pool, &turn, vec![tool(&turn, &id(1), "a", false)]);
            end(&pool, &turn, Outcome::Cancelled, "t1");
            let made = fork(&pool, &turn, "k", end_of(&pool, &turn)).unwrap();
            assert_eq!(made.open_tools, Vec::<String>::new());
        }

        #[test]
        fn a_rewind_across_a_run_a_task_or_a_reset_is_only_offered_as_a_fork() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            given(&pool, &first, true);
            end(&pool, &first, Outcome::Succeeded, "t1");
            let one = end_of(&pool, &first);
            let second = resume(&pool, &first, "codex", "two").unwrap();
            given(&pool, &second, true);
            end(&pool, &second, Outcome::Succeeded, "t1");
            let two = end_of(&pool, &first);
            let third = resume(&pool, &first, "codex", "three").unwrap();
            given(&pool, &third, true);
            end(&pool, &third, Outcome::Succeeded, "t1");
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            // One Task: its first Run had the first turn, its second Run the other two.
            db.execute_batch(&format!(
                "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,bound_agent_id,created_at,updated_at)
                   VALUES('wrk_01KD0000000000000000000001','task','owner','T','{0}','{0}','now','now');
                 INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,agent_id,initiator_member_id,input_sha256,outcome,admitted_at)
                   VALUES('run_1','wrk_01KD0000000000000000000001',1,'{{}}','1','{0}','owner','d','completed','2026-01-01'),
                         ('run_2','wrk_01KD0000000000000000000001',1,'{{}}','2','{0}','owner','d',NULL,'2026-01-02');
                 INSERT INTO run_attempts(run_id,attempt_no,physical_session_id,generation,reason,started_at)
                   VALUES('run_1',1,'{1}',1,'first','now'),('run_2',1,'{2}',1,'first','now'),('run_2',2,'{3}',2,'retry','now');
                 UPDATE work_items SET held_by_member_id='owner@local'",
                first.session_id.agent(), first.physical_session_id, second.physical_session_id, third.physical_session_id
            ))
            .unwrap();
            let refused = |at: i64, why: &str| {
                let before = shown(&db, first.session_id);
                let cut = look(&pool, &first, CutPoint::At(at)).unwrap();
                assert!(
                    cut.fork_only.as_ref().is_some_and(|w| w.contains(why)),
                    "{cut:?}"
                );
                let err = rewind(&pool, why, &cut, CutPoint::At(at)).unwrap_err();
                assert!(err.message.contains(why), "{}", err.message);
                assert_eq!(shown(&db, first.session_id), before);
            };
            // Before the first turn, only the first Run's own turn would have to leave.
            refused(0, "earlier run");
            let runs = || -> i64 {
                db.query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
                    .unwrap()
            };
            let forked = fork(&pool, &first, "f", one).unwrap();
            assert_eq!(
                (forked.at_seq, forked.open_tools.len()),
                (one, 0),
                "no turn runs here"
            );
            assert_eq!(runs(), 2, "a fork starts no Run");
            // The end of the first Run removes nothing of it.
            assert_eq!(
                look(&pool, &first, CutPoint::At(one)).unwrap().fork_only,
                None
            );

            db.execute("UPDATE work_items SET context_reset_seq=?", [two])
                .unwrap();
            refused(one, "context reset");
            db.execute("UPDATE work_items SET held_by_member_id=NULL", [])
                .unwrap();
            refused(two, "somebody else");
            db.execute("UPDATE work_items SET held_by_member_id='owner@local'", [])
                .unwrap();
            // The second Run's own last turn may go.
            let cut = look(&pool, &first, CutPoint::At(two)).unwrap();
            rewind(&pool, "in", &cut, CutPoint::At(two)).unwrap();
            assert_eq!(runs(), 2);
        }

        #[test]
        fn what_a_rewind_left_behind_can_still_be_erased_and_an_undo_does_not_bring_it_back() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            given(&pool, &first, true);
            end(&pool, &first, Outcome::Succeeded, "t1");
            let kept = end_of(&pool, &first);
            let second = resume(&pool, &first, "codex", "two").unwrap();
            say(&pool, &second, vec![message(&second, E1, "THE-SECRET")]);
            end(&pool, &second, Outcome::Succeeded, "t1");
            let cut = look(&pool, &first, CutPoint::At(kept)).unwrap();
            rewind(&pool, "k", &cut, CutPoint::At(kept)).unwrap();
            assert!(!shown(&db(&dir), first.session_id).contains(&E1.to_owned()));

            erase(&pool, &dir, first.session_id.agent(), E1.parse().unwrap());

            let cut = look(&pool, &first, CutPoint::Undo).unwrap();
            rewind(&pool, "u", &cut, CutPoint::Undo).unwrap();
            assert!(shown(&db(&dir), first.session_id).contains(&E1.to_owned()));
            let path = block_on(pool.segments(first.session_id.agent())).unwrap();
            let read = path.iter().flat_map(|segment| {
                let all = std::num::NonZeroU32::new(100).unwrap();
                block_on(pool.read_page(first.session_id.agent(), segment, 0, all)).unwrap()
            });
            let read = serde_json::to_string(&read.collect::<Vec<_>>()).unwrap();
            assert!(
                read.contains("two") && !read.contains("THE-SECRET"),
                "{read}"
            );
            let left = looked_up(&pool, SliceReader::Owner, first.session_id.agent()).unwrap();
            assert!(!left.concat().contains("THE-SECRET"), "{left:?}");
            let whole = block_on(pool.diary_event(
                SliceReader::Owner,
                first.session_id.agent(),
                E1.parse().unwrap(),
            ));
            assert!(!format!("{whole:?}").contains("THE-SECRET"), "{whole:?}");
            // The undone rewind and its undo are both on record, whichever path is shown.
            let done = block_on(pool.operations(first.session_id.agent())).unwrap();
            let actions: Vec<_> = done.iter().map(|op| &op.operation["action"]).collect();
            assert_eq!(actions, ["rewind", "rewind"]);
            assert_eq!(done[1].operation["undoes"], json!(done[0].id));
        }

        #[test]
        fn a_cut_finds_only_a_snapshot_of_the_code_as_it_was_there() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, turn) = open(&dir.path().join("space"));
            let snap = |kind| {
                let new = sei_types::store::NewCheckpoint {
                    id: format!("cpk_{}", ulid::Ulid::generate()).parse().unwrap(),
                    workspace_id: turn.workspace_id.unwrap(),
                    agent_id: turn.session_id.agent(),
                    turn_id: None,
                    kind,
                    refs_json: json!({}),
                };
                block_on(sei_store::CheckpointStore::record_checkpoint(&pool, new))
                    .unwrap()
                    .id
            };
            let code = |at| look(&pool, &turn, CutPoint::At(at)).unwrap().checkpoint_id;
            let start = end_of(&pool, &turn);
            let before = snap(CheckpointKind::Baseline);
            say(&pool, &turn, vec![tool(&turn, &id(1), "a", false)]);
            let within = end_of(&pool, &turn);
            say(&pool, &turn, vec![tool(&turn, &id(2), "a", true)]);
            let done = end_of(&pool, &turn);
            let after = snap(CheckpointKind::TurnEnd);
            // Nothing acted since, but whoever took this one may have changed files by hand.
            say(&pool, &turn, vec![context(&id(3), "note", "live", "later")]);
            let later = end_of(&pool, &turn);
            let by_hand = snap(CheckpointKind::Baseline);

            assert_eq!(code(start), Some(before));
            assert_eq!(code(within), None, "the tool was changing files");
            assert_eq!(code(done), Some(after));
            assert_eq!(code(later), Some(by_hand));
        }

        /// What a reader is shown, oldest first, and whether it may open each of these events.
        fn looked_up(
            pool: &StorePool,
            reader: SliceReader,
            source: sei_types::id::AgentId,
        ) -> Answer<Vec<String>> {
            with_words(pool, reader, source, &[])
        }

        fn with_words(
            pool: &StorePool,
            reader: SliceReader,
            source: sei_types::id::AgentId,
            words: &[&str],
        ) -> Answer<Vec<String>> {
            let query = DiaryQuery {
                source,
                task: None,
                subagent_key: None,
                after_seq: None,
                before_seq: None,
                from_unix_seconds: None,
                until_unix_seconds: None,
                words: words.iter().map(|word| word.to_string()).collect(),
            };
            let page = block_on(pool.diary_slice(reader, &query, 100.try_into().unwrap()))?;
            Ok((page.entries.into_iter().rev().map(|e| e.text)).collect())
        }

        #[test]
        fn a_model_looks_up_only_its_own_session_from_its_last_reset_while_its_turn_runs() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            let me = |turn: &DelegatedSession| SliceReader::Turn(turn.physical_session_id);
            let own = first.session_id;
            given(&pool, &first, true);
            say(&pool, &first, vec![message(&first, E1, "one")]);
            assert_eq!(
                looked_up(&pool, me(&first), own.agent()).unwrap(),
                ["fix the build", "one"]
            );
            end(&pool, &first, Outcome::Succeeded, "t1");
            let one = end_of(&pool, &first);
            // Its turn is over, so whatever is left of that process gets nothing more.
            let late = looked_up(&pool, me(&first), own.agent()).unwrap_err();
            assert_eq!(late.code, ErrorCode::Conflict);

            // The end of the next input is unknown. Another model must not take it up again.
            let second = resume(&pool, &first, "codex", "LOST").unwrap();
            end(&pool, &second, Outcome::Unknown, "t1");
            let third = SessionResumption {
                attach: Vec::new(),
                idempotency_key: "three".into(),
                session_id: own,
                provider: "claude".into(),
                model: None,
                effort: None,
                switch: true,
                prompt: Some("three".into()),
                author: ActorKind::User,
                rebuild: true,
            };
            let third = block_on(pool.resume_session(&StoreCaller::Host, &third)).unwrap();
            assert_eq!(
                looked_up(&pool, me(&third), own.agent()).unwrap(),
                ["fix the build", "one", "three"]
            );
            assert_eq!(
                looked_up(&pool, SliceReader::Owner, own.agent()).unwrap(),
                ["fix the build", "one", "LOST", "three"]
            );

            // Every word must be there, whatever the case.
            let found = |words: &[&str]| with_words(&pool, me(&third), own.agent(), words).unwrap();
            assert_eq!(found(&["BUILD", "fix"]), ["fix the build"]);
            assert!(found(&["fix", "three"]).is_empty());

            // A fork reads what it took over, not what its source did later.
            let forked = fork(&pool, &first, "f", one).unwrap().session_id;
            assert_eq!(
                looked_up(&pool, SliceReader::Owner, forked.agent()).unwrap(),
                ["fix the build", "one"]
            );
            let open = |reader, source, event: &str| {
                block_on(pool.diary_event(reader, source, event.parse().unwrap())).map(drop)
            };
            open(SliceReader::Owner, forked.agent(), E1).unwrap();
            // One turn's word opens no other Session, the fork included.
            assert_eq!(
                looked_up(&pool, me(&third), forked.agent())
                    .unwrap_err()
                    .code,
                ErrorCode::Conflict
            );
            open(me(&third), own.agent(), E1).unwrap();
            assert!(open(me(&third), forked.agent(), E1).is_err());
            // What the list leaves out does not open by its ID either.
            let hidden: String = db(&dir)
                .query_row(
                    "SELECT id FROM timeline_events WHERE kind='message.user' AND physical_session_id=?",
                    [second.physical_session_id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            open(SliceReader::Owner, own.agent(), &hidden).unwrap();
            assert!(open(me(&third), own.agent(), &hidden).is_err());

            // A reset puts everything before it out of the model's reach, not out of the user's.
            db(&dir)
                .execute(
                    "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,bound_agent_id,context_reset_seq,created_at,updated_at)
                       VALUES('wrk_01KD0000000000000000000001','task','owner','T',?2,?2,?1,'now','now')",
                    (one, own.agent().to_string()),
                )
                .unwrap();
            assert_eq!(
                looked_up(&pool, me(&third), own.agent()).unwrap(),
                ["three"]
            );
            assert!(open(me(&third), own.agent(), E1).is_err());
            open(SliceReader::Owner, own.agent(), E1).unwrap();
        }

        const TASK: &str = "wrk_01KD0000000000000000000001";

        /// The Session works on the first attempt of a run, and the Owner holds its Task.
        fn with_task(db: &Connection, turn: &DelegatedSession) -> DispatchTask {
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            db.execute_batch(&format!(
                "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,bound_agent_id,created_at,updated_at)
                   VALUES('{TASK}','task','owner','T','{0}','{0}','now','now');
                 INSERT INTO runs(id,task_id,task_revision,definition_snapshot_json,trigger_key,agent_id,initiator_member_id,input_sha256,admitted_at)
                   VALUES('run_1','{TASK}',1,'{{}}','1','{0}','owner','d','now');
                 INSERT INTO run_attempts(run_id,attempt_no,physical_session_id,generation,reason,started_at)
                   VALUES('run_1',1,'{1}',1,'first','now');
                 INSERT INTO run_steps(run_id,step_name,kind,phase,attempts,max_attempts) VALUES('run_1','turn','agent_turn','running',1,3);
                 INSERT INTO budget_ledgers(scope_kind,scope_id,window_key,limit_microusd,spent_microusd,updated_at)
                   VALUES('work_item','{TASK}','lifetime',100,80,'now');
                 UPDATE work_items SET held_by_member_id='owner@local';",
                turn.session_id.agent(), turn.physical_session_id
            ))
            .unwrap();
            DispatchTask {
                task_id: TASK.parse().unwrap(),
                run_id: "run_1".into(),
                generation: 1.try_into().unwrap(),
                attempt_no: 1.try_into().unwrap(),
            }
        }

        fn reset(
            pool: &StorePool,
            key: &str,
            agent_id: sei_types::id::AgentId,
            task: Option<&DispatchTask>,
            previous_seq: i64,
        ) -> Answer<ResetDone> {
            let request = ContextReset {
                idempotency_key: key.into(),
                agent_id,
                task: task.cloned(),
                previous_seq,
                reason: "it kept a wrong assumption".into(),
            };
            block_on(pool.reset_context(&StoreCaller::Host, &request))
        }

        #[test]
        fn after_a_reset_nothing_older_reaches_a_model_and_the_same_run_goes_on() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            let own = first.session_id;
            let me = |turn: &DelegatedSession| SliceReader::Turn(turn.physical_session_id);
            given(&pool, &first, true);
            say(&pool, &first, vec![message(&first, E1, "OLD")]);
            end(&pool, &first, Outcome::Succeeded, "t1");
            let away = resume(&pool, &first, "claude", "OLD away").unwrap();
            given(&pool, &away, true);
            block_on(pool.note_handover(&away, Delivered, "c1")).unwrap();
            let db = db(&dir);
            let task = with_task(&db, &first);

            // Not while a turn may still act on what it was given.
            let running = reset(&pool, "r", own.agent(), Some(&task), 0).unwrap_err();
            assert_eq!(running.code, ErrorCode::Conflict);
            end(&pool, &away, Outcome::Succeeded, "c1");
            let waits = QueueInput {
                attach: Vec::new(),
                idempotency_key: "q".into(),
                session_id: own,
                content: "asked before".into(),
                pass_env: Vec::new(),
                origin: InputOrigin::LocalUser(sei_store::sqlite::local_user()),
                attended: false,
                steer: false,
                turn: None,
            };
            let waits = block_on(pool.enqueue(&waits)).unwrap().queue_item_id;

            let done = reset(&pool, "r", own.agent(), Some(&task), 0).unwrap();
            let next = done.task.clone().unwrap();
            assert_eq!((next.attempt_no.get(), next.generation.get()), (2, 2));
            assert_eq!(
                reset(&pool, "r", own.agent(), Some(&task), 0).unwrap(),
                done
            );
            // Made from an old view: of the attempt, or of the boundary.
            for (key, task, previous) in [("a", &task, done.context_reset_seq), ("b", &next, 0)] {
                let err = reset(&pool, key, own.agent(), Some(task), previous).unwrap_err();
                assert_eq!(err.code, ErrorCode::Conflict, "{key}");
            }
            let attempts: String = db
                .query_row(
                    "SELECT group_concat(attempt_no||reason||(ended_at IS NULL)||(physical_session_id IS NULL)) FROM run_attempts",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(attempts, "1first00,2context_reset11");
            // Its vendor sessions know what came before, so none of them is kept.
            let kept: i64 = db
                .query_row(
                    "SELECT count(*) FROM physical_sessions WHERE status<>'expired'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(kept, 0);
            // Nothing that was spent or tried is given back.
            let counted: (i64, i64, i64) = db
                .query_row(
                    "SELECT attempts,(SELECT spent_microusd FROM budget_ledgers),(SELECT count(*) FROM runs) FROM run_steps",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(counted, (1, 80, 1));
            let queue = block_on(pool.queue(own.agent())).unwrap();
            assert_eq!(queue[0].status, QueueItemStatus::Paused);
            block_on(pool.recall(waits)).unwrap();

            // Neither harness goes on in its old thread, and neither is told what came before.
            for (provider, thread) in [("codex", "t2"), ("claude", "c2"), ("codex", "t2")] {
                let text = format!("NEW {provider} {thread} {}", shown(&db, own).len());
                let turn = resume(&pool, &first, provider, &text).unwrap();
                assert!(!matches!(
                    turn.resume_native_session_id.as_deref(),
                    Some("t1" | "c1")
                ));
                let handover = given(&pool, &turn, true);
                assert!(!texts(&handover).iter().any(|t| t.contains("OLD")));
                if !handover.items.is_empty() {
                    block_on(pool.note_handover(&turn, Delivered, thread)).unwrap();
                }
                let found = looked_up(&pool, me(&turn), own.agent()).unwrap();
                assert!(found.iter().all(|t| t.starts_with("NEW")), "{found:?}");
                assert!(
                    with_words(&pool, me(&turn), own.agent(), &["OLD"])
                        .unwrap()
                        .is_empty()
                );
                block_on(pool.diary_event(me(&turn), own.agent(), E1.parse().unwrap()))
                    .unwrap_err();
                end(&pool, &turn, Outcome::Succeeded, thread);
            }
            let exported = block_on(pool.conversation(own.agent())).unwrap().events;
            let exported = serde_json::to_string(&exported).unwrap();
            assert!(exported.contains("NEW") && !exported.contains("OLD"));
            // The user still sees all of it.
            let all = looked_up(&pool, SliceReader::Owner, own.agent()).unwrap();
            assert!(all.contains(&"OLD".to_owned()) && all.contains(&"OLD away".to_owned()));
            let cut = look(&pool, &first, CutPoint::At(0)).unwrap();
            assert!(
                cut.fork_only
                    .is_some_and(|why| why.contains("context reset"))
            );

            // A fork shows the user everything too, and its model starts where this one did,
            // also in a fork of the fork, and whatever happens to the source later.
            let before = task_reset(&db);
            let forked = fork(&pool, &first, "f", end_of(&pool, &first)).unwrap();
            let again = DelegatedSession {
                session_id: forked.session_id,
                ..first.clone()
            };
            let again = fork(&pool, &again, "ff", end_of(&pool, &again)).unwrap();
            reset(&pool, "r2", own.agent(), Some(&next), before).unwrap();
            for session in [forked.session_id, again.session_id] {
                let turn = DelegatedSession {
                    session_id: session,
                    ..first.clone()
                };
                let turn = resume(&pool, &turn, "claude", &format!("FORK {session}")).unwrap();
                let handover = given(&pool, &turn, true);
                let told = texts(&handover);
                assert!(told.iter().any(|t| t.contains("NEW")), "{told:?}");
                assert!(!told.iter().any(|t| t.contains("OLD")), "{told:?}");
                let all = looked_up(&pool, SliceReader::Owner, session.agent()).unwrap();
                assert!(all.contains(&"OLD".to_owned()));
                assert!(
                    looked_up(&pool, me(&turn), session.agent())
                        .unwrap()
                        .iter()
                        .all(|t| !t.contains("OLD"))
                );
            }
        }

        fn task_reset(db: &Connection) -> i64 {
            db.query_row("SELECT context_reset_seq FROM work_items", [], |r| r.get(0))
                .unwrap()
        }

        #[test]
        fn a_reset_waits_until_it_is_known_what_was_done_and_gives_no_attempt_back() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            given(&pool, &first, true);
            let own = first.session_id;
            end(&pool, &first, Outcome::Succeeded, "t1");
            let db = db(&dir);
            let task = with_task(&db, &first);
            let before = shown(&db, own);
            let refused = |why: &str, task: Option<&DispatchTask>| {
                let err = reset(&pool, why, own.agent(), task, 0).unwrap_err();
                let same = (task_reset(&db), shown(&db, own));
                assert_eq!(same, (0, before.clone()), "{why}");
                let open: i64 = db
                    .query_row(
                        "SELECT count(*) FROM run_attempts WHERE ended_at IS NULL AND attempt_no=1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(open, 1, "{why}");
                err.code
            };
            // A Session has no boundary but that of its Task.
            assert_eq!(refused("no task", None), ErrorCode::Conflict);
            for state in ["pending", "sending", "unknown"] {
                db.execute(
                    "INSERT INTO effect_receipts(id,operation_id,request_sha256,action,destination,payload_json,state,agent_id,work_item_id,created_at,updated_at)
                     VALUES('eff_'||?1,'op_'||?1,printf('%064d',0),'mail','x','{}',?1,?2,?3,'now','now')",
                    (state, own.agent().to_string(), TASK),
                )
                .unwrap();
                assert_eq!(refused(state, Some(&task)), ErrorCode::ResyncRequired);
                db.execute("UPDATE effect_receipts SET state='withdrawn'", [])
                    .unwrap();
            }
            db.execute("UPDATE run_steps SET attempts=3", []).unwrap();
            assert_eq!(refused("used up", Some(&task)), ErrorCode::BudgetExceeded);
            db.execute("UPDATE run_steps SET attempts=2", []).unwrap();
            db.execute("UPDATE runs SET outcome='completed'", [])
                .unwrap();
            assert_eq!(refused("over", Some(&task)), ErrorCode::Conflict);
        }

        #[test]
        fn a_reset_does_not_stand_in_for_looking_at_a_turn_nobody_saw_end() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            given(&pool, &first, true);
            end(&pool, &first, Outcome::Unknown, "t1");
            let task = with_task(&db(&dir), &first);
            let own = first.session_id;
            let refused = reset(&pool, "early", own.agent(), Some(&task), 0).unwrap_err();
            assert_eq!(refused.code, ErrorCode::ResyncRequired);
            // Asking for a new thread says that somebody looked.
            let looked = SessionResumption {
                attach: Vec::new(),
                idempotency_key: "looked".into(),
                session_id: own,
                provider: "codex".into(),
                model: None,
                effort: None,
                switch: false,
                prompt: Some("go on".into()),
                author: ActorKind::User,
                rebuild: true,
            };
            let second = block_on(pool.resume_session(&StoreCaller::Host, &looked)).unwrap();
            given(&pool, &second, false);
            end(&pool, &second, Outcome::Succeeded, "t2");
            reset(&pool, "late", own.agent(), Some(&task), 0).unwrap();
        }

        #[test]
        fn a_reset_leaves_a_lost_input_to_whoever_reviews_it() {
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, first) = open(&space);
            let own = first.session_id;
            given(&pool, &first, true);
            let waits = QueueInput {
                attach: Vec::new(),
                idempotency_key: "q".into(),
                session_id: own,
                content: "may have run".into(),
                pass_env: Vec::new(),
                origin: InputOrigin::LocalUser(sei_store::sqlite::local_user()),
                attended: false,
                steer: false,
                turn: None,
            };
            let item = block_on(pool.enqueue(&waits)).unwrap().queue_item_id;
            end(&pool, &first, Outcome::Succeeded, "t1");
            block_on(pool.dispatch(item)).unwrap().unwrap();
            // The daemon dies during the turn.
            drop(pool);
            let pool = StorePool::open(&space).unwrap();
            block_on(pool.reconcile_sessions(&[])).unwrap();
            let task = with_task(&db(&dir), &first);
            let refused = reset(&pool, "early", own.agent(), Some(&task), 0).unwrap_err();
            assert_eq!(refused.code, ErrorCode::ResyncRequired);
            block_on(pool.review(item)).unwrap();
            reset(&pool, "late", own.agent(), Some(&task), 0).unwrap();
        }

        #[test]
        fn a_bot_starts_over_without_a_run() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, _turn) = open(&dir.path().join("space"));
            let db = db(&dir);
            let bot = "SELECT id FROM agents WHERE bot_role='space_coordinator'";
            let bot: String = db.query_row(bot, [], |r| r.get(0)).unwrap();
            let bot: sei_types::id::AgentId = bot.parse().unwrap();
            let status = |now: &str| {
                db.execute(
                    "UPDATE agents SET status=? WHERE id=?",
                    (now, bot.to_string()),
                )
                .unwrap()
            };
            status("running");
            let err = reset(&pool, "one", bot, None, 0).unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict);
            status("idle");
            let first = reset(&pool, "one", bot, None, 0).unwrap();
            assert_eq!(first.task, None);
            let err = reset(&pool, "stale", bot, None, 0).unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict);
            let second = reset(&pool, "two", bot, None, first.context_reset_seq).unwrap();
            assert!(second.context_reset_seq > first.context_reset_seq);
            let stored: i64 = db
                .query_row(
                    "SELECT context_reset_seq FROM agents WHERE id=?",
                    [bot.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stored, second.context_reset_seq);
        }

        fn elsewhere(data: serde_json::Value) -> sei_types::transcript::Event {
            serde_json::from_value(json!({ "provenance": null, "data": data })).unwrap()
        }

        fn taken_over(turn: &DelegatedSession, key: &str) -> SessionImport {
            let by = json!({ "provider": null, "api": null, "model": null });
            let mut events = vec![elsewhere(
                json!({ "kind": "message", "role": "user", "text": "hello",
                    "content_blocks": [{ "type": "text", "text": "hello" }] }),
            )];
            // The last call of a full batch must take its result with it.
            for n in 0..200 {
                let id = format!("call_{n}");
                events.push(elsewhere(json!({ "kind": "tool_call", "tool_call_id": id,
                    "tool_name": "shell", "producer": by, "input_is_raw_string": false, "input": {} })));
                // Now and then one that is large, so that size ends a batch too.
                let out = "x".repeat(if n % 9 == 0 { 250 * 1024 } else { 1 });
                events.push(elsewhere(
                    json!({ "kind": "tool_result", "tool_call_id": id,
                    "is_error": false, "content_blocks": [{ "type": "text", "text": out }] }),
                ));
            }
            SessionImport {
                idempotency_key: key.into(),
                request: json!({ "path": "/theirs" }),
                workspace_id: turn.workspace_id.unwrap(),
                bot: None,
                title: "taken over".into(),
                choice: on("claude"),
                source: json!({ "harness": "claude" }),
                native_id: Some("theirs".into()),
                events,
            }
        }

        #[test]
        fn an_import_is_made_once_whole_and_never_from_a_session_that_runs_here() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, turn) = open(&dir.path().join("space"));
            given(&pool, &turn, true);
            end(&pool, &turn, Outcome::Succeeded, "t1");
            let db = db(&dir);
            let count = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
            let import = |new| block_on(pool.import_session(&StoreCaller::Host, new));
            let made = import(taken_over(&turn, "i")).unwrap();
            assert_eq!(import(taken_over(&turn, "i")).unwrap(), made);
            let known = |request| block_on(pool.imported(&StoreCaller::Host, "i", &request));
            assert_eq!(
                known(json!({ "path": "/theirs" })).unwrap(),
                Some(made.clone())
            );
            assert!(known(json!({ "path": "/other" })).is_err());

            let all = shown(&db, made.session_id);
            assert_eq!(all.len(), 402);
            let apart = "SELECT count(*) FROM timeline_events c JOIN timeline_events r
               ON r.agent_id=c.agent_id AND r.kind='tool.result'
                 AND json_extract(r.payload_json,'$.tool_call_id')=json_extract(c.payload_json,'$.tool_call_id')
               WHERE c.kind='tool.call' AND c.agent_id<>?1 AND c.batch_end_stream_seq<>r.batch_end_stream_seq";
            let apart: i64 = db
                .query_row(apart, [turn.session_id.agent().to_string()], |r| r.get(0))
                .unwrap();
            assert_eq!(apart, 0);
            // It speaks for nobody, and nothing waits, runs or is owed because of it.
            let ours = format!("agent_id='{}'", made.session_id.agent());
            let posing =
                "kind<>'branch.created' AND (actor_kind<>'external' OR acts_for_role<>'unknown')";
            assert_eq!(
                count(&format!(
                    "SELECT count(*) FROM timeline_events WHERE {ours} AND {posing}"
                )),
                0
            );
            for table in ["physical_sessions", "agent_queue_items", "runs"] {
                assert_eq!(
                    count(&format!("SELECT count(*) FROM {table} WHERE {ours}")),
                    0
                );
            }

            let sessions = count("SELECT count(*) FROM agents");
            let refused = |change: &dyn Fn(&mut SessionImport), why: &str| {
                let mut new = taken_over(&turn, why);
                change(&mut new);
                let err = import(new).unwrap_err();
                assert!(err.message.contains(why), "{why}: {}", err.message);
                assert_eq!(count("SELECT count(*) FROM agents"), sessions);
            };
            // Its file may still hold what was erased here.
            refused(
                &|new| new.native_id = Some("t1".into()),
                &turn.session_id.to_string(),
            );
            refused(
                &|new| new.events = vec![new.events[0].clone(); 50_001],
                "too long",
            );
            refused(&|new| new.events.clear(), "invalid event");
            // A Bot that does not work on this project, or is no Bot at all.
            let space: String = db
                .query_row(
                    "SELECT id FROM agents WHERE bot_role='space_coordinator'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            refused(
                &|new| new.bot = Some(space.parse().unwrap()),
                "storage state has changed",
            );
            refused(
                &|new| new.bot = Some(turn.session_id.agent()),
                "storage state has changed",
            );
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            db.execute("UPDATE workspaces SET archived_at='now'", [])
                .unwrap();
            refused(&|_| {}, "storage state has changed");
        }

        #[test]
        fn an_export_holds_the_settled_main_conversation_since_the_last_reset() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            given(&pool, &first, true);
            let mut aside = message(&first, E2, "SUBAGENT");
            aside.subagent_key = Some("child".into());
            aside.channel = DiaryChannel::Subagent;
            say(&pool, &first, vec![message(&first, E1, "one done"), aside]);
            end(&pool, &first, Outcome::Succeeded, "t1");
            let one = end_of(&pool, &first);
            let held = || {
                let all = block_on(pool.conversation(first.session_id.agent())).unwrap();
                let text = all.events.iter().map(|e| match &e.data {
                    sei_types::transcript::Content::Message(m) => serde_json::to_value(m).unwrap()
                        ["text"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                    other => panic!("{other:?}"),
                });
                (text.collect::<Vec<_>>(), json!(all.loss.dropped))
            };
            assert_eq!(held().0, ["fix the build", "one done"]);

            // Nobody saw how this one ended, so no other CLI may take it as said.
            let second = resume(&pool, &first, "codex", "LOST").unwrap();
            given(&pool, &second, true);
            end(&pool, &second, Outcome::Unknown, "t1");
            let (texts, dropped) = held();
            assert_eq!(texts, ["fix the build", "one done"]);
            assert_eq!(dropped, json!({ "unsettled_input": 1 }));

            // What came before a reset stays there.
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            db.execute(
                "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,bound_agent_id,context_reset_seq,held_by_member_id,created_at,updated_at)
                 VALUES('wrk_01KD0000000000000000000001','task','owner','T',?1,?1,?2,'owner@local','now','now')",
                (first.session_id.agent().to_string(), one),
            )
            .unwrap();
            assert_eq!(held().0, Vec::<String>::new());
        }
    }

    mod runs {
        use super::*;
        use sei_store::{EffectStore, QueueStore, TaskStore};
        use sei_types::{
            event::Outcome,
            id::{GateId, WorkItemId},
            schema::WorkItemKind,
            store::{
                Asked, Cause, Choice, EffectClaim, EffectFact, EffectIntent, GateAnswer,
                GateAnswered, HandoverState, InputOrigin, NextStep, QueueInput, RunRequest,
                RunStarted, RunState, RunView, Usage, VerificationFact, When, WorkItemDraft,
            },
        };

        type Answer<T> = Result<T, sei_types::error::SeiError>;

        fn draft(pool: &StorePool, key: &str) -> WorkItemDraft {
            let project = project(pool);
            WorkItemDraft {
                uses: vec![],
                idempotency_key: key.into(),
                kind: WorkItemKind::Task,
                project_id: project,
                parent_id: None,
                goal_id: None,
                title: "Tidy up".into(),
                objective: Some("Remove dead code.".into()),
                done_when: None,
                verify: None,
                depends_on: Vec::new(),
                draft: false,
                from_task: None,
                budget: None,
                no_review: false,
                independent_review: false,
                notify: false,
                check: None,
                ongoing: false,
                copied_from: None,
                how: Default::default(),
                goes_on: None,
            }
        }

        fn create(pool: &StorePool, draft: WorkItemDraft) -> Answer<WorkItemId> {
            block_on(pool.create_work_item(&StoreCaller::Host, &draft))
        }

        fn request(task: WorkItemId, key: &str, provider: Option<&str>) -> RunRequest {
            RunRequest {
                idempotency_key: key.into(),
                request: json!({ "harness": provider }),
                task_id: task,
                revision: 1,
                workspace_id: None,
                choice: provider.map(|provider| Choice {
                    provider: provider.into(),
                    model: None,
                    effort: None,
                }),
                fresh_context: None,
                reviewed: false,
                retry: None,
                batch: None,
                for_lead: false,
                scheduled_at: None,
                launch: json!({ "place": "here" }),
            }
        }

        fn run(pool: &StorePool, request: &RunRequest) -> Answer<RunStarted> {
            block_on(pool.run_task(&StoreCaller::Host, request))
        }

        /// A Space with one Task, and its first run under way.
        fn started(space: &Path) -> (StorePool, WorkItemId, RunStarted) {
            let (pool, other) = open(space);
            end(&pool, &other, Outcome::Succeeded, "t0");
            let task = create(&pool, draft(&pool, "t")).unwrap();
            let first = RunRequest {
                workspace_id: other.workspace_id,
                ..request(task, "one", Some("codex"))
            };
            let run = run(&pool, &first).unwrap();
            (pool, task, run)
        }

        fn of(pool: &StorePool, id: &str) -> RunView {
            let all = block_on(pool.work_items(None)).unwrap();
            let mut runs = all.into_iter().flat_map(|item| item.runs);
            runs.find(|run| run.run_id == id).unwrap()
        }

        fn closed(pool: &StorePool, run: &RunStarted) -> Option<String> {
            of(pool, &run.run_id).outcome
        }

        /// The run's steps in order: name, phase, and how often a daemon died during it.
        fn steps(pool: &StorePool, run: &RunStarted) -> Vec<(String, String, i64)> {
            let steps = of(pool, &run.run_id).steps.into_iter();
            steps.map(|s| (s.step, s.phase, s.restarts)).collect()
        }

        fn step(name: &str, phase: &str, restarts: i64) -> (String, String, i64) {
            (name.into(), phase.into(), restarts)
        }

        fn take(pool: &StorePool, turn: &DelegatedSession) -> Answer<()> {
            block_on(pool.claim_step(turn, "d"))
        }

        fn settled(outcome: Outcome, output: u64) -> TurnSettlement {
            TurnSettlement {
                outcome,
                reason: "test".into(),
                native_session_id: Some("t1".into()),
                turn_id: None,
                model: None,
                verification: None,
                usage: Some(Usage {
                    output_tokens: Some(output),
                    ..Usage::default()
                }),
                cause: (outcome == Outcome::Failed).then_some(Cause::RateLimited),
            }
        }

        fn next(prompt: &str, at: Option<&str>) -> NextStep {
            NextStep {
                prompt: prompt.into(),
                launch: json!({ "place": "there" }),
                when: at.map_or(When::Now, |at| When::At(at.to_owned())),
            }
        }

        fn now(prompt: &str) -> NextStep {
            next(prompt, None)
        }

        fn finish(
            pool: &StorePool,
            turn: &DelegatedSession,
            end: TurnSettlement,
            then: Option<NextStep>,
        ) -> Answer<Option<RunState>> {
            block_on(pool.finish_step(turn, end, then))
        }

        /// What a daemon does first: take over the turns that go on, then settle the others.
        fn starts(space: &Path, name: &str, adopted: &[&DelegatedSession]) -> (StorePool, usize) {
            let pool = StorePool::open(space).unwrap();
            let adopted: Vec<_> = adopted.iter().map(|t| t.physical_session_id).collect();
            let broken = block_on(pool.recover_steps(name, &adopted)).unwrap();
            block_on(pool.reconcile_sessions(&adopted)).unwrap();
            (pool, broken.len())
        }

        #[test]
        fn a_run_that_ends_is_stored_when_too_little_is_free_for_anything_new() {
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, task, first) = started(&space);
            take(&pool, &first.session).unwrap();
            drop(pool);
            let limit = std::time::Duration::from_secs(60);
            let failed = settled(Outcome::Failed, 10);
            // With no room even for that, it can be tried again.
            let full = StorePool::open_with_limits(&space, u64::MAX / 2, limit).unwrap();
            let none = finish(&full, &first.session, failed.clone(), None).unwrap_err();
            assert!(none.retryable, "{none:?}");
            drop(full);
            // Twice what is free would have to be.
            let reserve = 2 * fs2::available_space(&space).unwrap();
            let pool = StorePool::open_with_limits(&space, reserve, limit).unwrap();
            run(&pool, &request(task, "two", Some("codex"))).unwrap_err();

            finish(&pool, &first.session, failed, Some(now("repair"))).unwrap();
            let session = first.session.session_id;
            block_on(pool.open_step(session.agent())).unwrap_err();
            assert_eq!(closed(&pool, &first), None);
            block_on(pool.drop_step(session.agent(), false, "no room")).unwrap();
            assert_eq!(closed(&pool, &first).as_deref(), Some("failed"));
        }

        #[test]
        fn a_trace_says_where_time_and_tokens_went_and_counts_nothing_twice() {
            use sei_store::TraceStore;
            use sei_types::store::{Calls, Opened, UsageBy, UsageQuery};
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, task, first) = started(&space);
            take(&pool, &first.session).unwrap();
            let used = |calls| Usage {
                input_tokens: Some(100),
                cached_tokens: Some(40),
                output_tokens: Some(10),
                cost_microusd: Some(700),
                model_ms: Some(900),
                calls,
                ..Usage::default()
            };
            let calls = Calls {
                count: 3,
                failed: 1,
                waited_ms: 250,
            };
            let mut end = settled(Outcome::Failed, 10);
            end.usage = Some(used(Some(calls)));
            finish(&pool, &first.session, end, Some(now("repair"))).unwrap();
            let (second, _) = block_on(pool.open_step(first.session.session_id.agent())).unwrap();
            take(&pool, &second).unwrap();
            let mut end = settled(Outcome::Succeeded, 10);
            end.usage = Some(used(None));
            finish(&pool, &second, end, None).unwrap();
            let opened = Opened {
                endpoint: None,
                who: None,
                resumed: false,
                account_ref: None,
                model: Some("small".into()),
                injects: true,
                subscription: false,
                rollover: false,
            };
            block_on(pool.record_aside(
                first.session.session_id.agent(),
                Some(task),
                "review",
                "codex".into(),
                opened,
                used(None),
            ))
            .unwrap();
            let all = |pool: &StorePool, of: &str| block_on(pool.traces(of, 5)).unwrap();
            let traces = all(&pool, &task.to_string());
            let [trace] = &traces[..] else {
                panic!("one run: {traces:#?}");
            };
            let of = |kind: &str| -> Vec<_> {
                trace
                    .spans
                    .iter()
                    .filter(|span| span.kind == kind)
                    .collect()
            };
            let [run] = of("run")[..] else {
                panic!("one run")
            };
            assert_eq!(run.outcome.as_deref(), Some("completed"));
            let turns = of("turn");
            let outcomes: Vec<_> = turns.iter().map(|t| t.outcome.as_deref()).collect();
            assert_eq!(outcomes, [Some("failed"), Some("succeeded")]);
            assert!(
                turns
                    .iter()
                    .all(|t| t.parent_id.as_ref() == Some(&run.span_id))
            );
            let model = of("model")[0];
            assert_eq!(model.parent_id.as_ref(), Some(&turns[0].span_id));
            assert_eq!(model.end_ms.unwrap() - model.start_ms, 900);
            // Only what went through Sei was counted there.
            let [proxy] = of("proxy")[..] else {
                panic!("one of two")
            };
            assert_eq!(proxy.calls, Some([3, 1]));
            assert_eq!(proxy.end_ms.unwrap() - proxy.start_ms, 250);
            assert_eq!(of("review").len(), 1);
            let spent = trace
                .spans
                .iter()
                .filter_map(|s| s.used.as_ref()?.input_tokens);
            assert_eq!(spent.sum::<i64>(), 300);
            // The run by itself, the Session, and all of it after a restart.
            assert_eq!(all(&pool, &first.run_id), traces);
            assert_eq!(
                all(&pool, &first.session.session_id.agent().to_string()),
                traces
            );
            let sent = block_on(pool.spent_after(0, 50)).unwrap();
            let mine: Vec<_> = (sent.iter())
                .filter(|(_, t)| t.session_id == trace.session_id)
                .collect();
            assert_eq!(mine.len(), 3);
            let known = |id: &str| trace.spans.iter().any(|span| span.span_id == id);
            assert!(mine.iter().all(|(_, t)| t.spans[0].kind == "review"
                || known(&t.spans[0].span_id) && t.trace_id == trace.trace_id));
            let after = block_on(pool.spent_after(mine[0].0, 50)).unwrap();
            assert_eq!(
                after.len(),
                sent.iter().filter(|(n, _)| *n > mine[0].0).count()
            );
            assert!(block_on(pool.traces("run_nothing", 1)).is_err());
            drop(pool);
            let pool = StorePool::open(&space).unwrap();
            assert_eq!(all(&pool, &task.to_string()), traces);
            // The same figures, summed up in each way.
            let by = |by, zone: &str| {
                block_on(pool.usage(UsageQuery {
                    agent: Some(first.session.session_id.agent()),
                    by,
                    zone: zone.into(),
                    ..UsageQuery::default()
                }))
                .unwrap()
            };
            for how in [
                UsageBy::Model,
                UsageBy::Day,
                UsageBy::Goal,
                UsageBy::Purpose,
                UsageBy::Project,
                UsageBy::Task,
            ] {
                let all = by(how, "UTC");
                let sum = |of: fn(&sei_types::store::UsageTotal) -> i64| all.iter().map(of).sum();
                let (turns, input, cost): (i64, i64, i64) = (
                    sum(|t| t.turns),
                    sum(|t| t.input_tokens),
                    sum(|t| t.cost_microusd.unwrap()),
                );
                assert_eq!((turns, input, cost), (3, 300, 2100), "{how:?}");
            }
            let purposes: Vec<_> = by(UsageBy::Purpose, "UTC")
                .into_iter()
                .map(|t| (t.group.unwrap(), t.turns))
                .collect();
            assert_eq!(purposes, [("review".to_owned(), 1), ("turn".to_owned(), 2)]);
            assert_eq!(by(UsageBy::Goal, "UTC")[0].group.as_deref(), Some(""));
            // A day is one of the zone that is asked for.
            let db = Connection::open(space.join("sei.db")).unwrap();
            let at = "UPDATE usage_attempts SET occurred_at=? WHERE purpose=?";
            db.execute(at, ["2026-03-01T04:50:00.000Z", "turn"])
                .unwrap();
            db.execute(at, ["2026-03-01T05:05:00.000Z", "review"])
                .unwrap();
            let days = |zone: &str| -> Vec<_> {
                let all = by(UsageBy::Day, zone).into_iter();
                all.map(|t| (t.group.unwrap(), t.turns)).collect()
            };
            assert_eq!(days("UTC"), [("2026-03-01".to_owned(), 3)]);
            let two = [("2026-03-01".to_owned(), 1), ("2026-02-28".to_owned(), 2)];
            assert_eq!(days("America/New_York"), two);
        }

        fn why(answer: Answer<RunStarted>) -> String {
            let e = answer.unwrap_err();
            assert_eq!(e.code, ErrorCode::Conflict, "{}", e.message);
            e.message
        }

        #[test]
        fn same_trigger_admits_one_run_and_second_active_run_of_a_task_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, task, first) = started(&space);
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            let count = || -> i64 {
                db.query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
                    .unwrap()
            };
            let one = RunRequest {
                workspace_id: first.session.workspace_id,
                ..request(task, "one", Some("codex"))
            };
            // The same request again names the run it made, however long ago that was.
            db.execute(
                "UPDATE rpc_idempotency_receipts SET expires_at='2020-01-01' WHERE expires_at IS NOT NULL AND method<>'project.register'",
                [],
            )
            .unwrap();
            let again = run(&pool, &one).unwrap();
            assert_eq!(
                (again.run_id.as_str(), again.session.fresh),
                (first.run_id.as_str(), false)
            );
            let other = RunRequest {
                request: json!({}),
                ..one.clone()
            };
            assert_eq!(
                run(&pool, &other).unwrap_err().code,
                ErrorCode::ConflictIdempotency
            );
            let next = request(task, "two", None);
            assert!(why(run(&pool, &next)).contains("under way"));
            // Nor is it split up, prompted or switched while it runs.
            let child = |pool: &StorePool, key: &str| {
                create(
                    pool,
                    WorkItemDraft {
                        parent_id: Some(task),
                        ..draft(pool, key)
                    },
                )
            };
            assert!(child(&pool, "c").unwrap_err().message.contains("under way"));
            assert_eq!(closed(&pool, &first), None);
            // Between two of its turns the run still has the Session.
            let failed = settled(Outcome::Failed, 1);
            finish(&pool, &first.session, failed, Some(now("go on"))).unwrap();
            let prompt = resume(&pool, &first.session, "codex", "on top").unwrap_err();
            assert_eq!(prompt.code, ErrorCode::Conflict);
            assert_eq!(closed(&pool, &first), None);
            let (again, _) = block_on(pool.open_step(first.session.session_id.agent())).unwrap();
            end(&pool, &again, Outcome::Succeeded, "t1");
            assert_eq!(closed(&pool, &first).as_deref(), Some("completed"));
            assert_eq!(run(&pool, &one).unwrap().session.status, "idle");
            assert_eq!(count(), 1);

            // Each of these refuses it, and leaves nothing behind.
            for (set, unset, says) in [
                (
                    "work_items SET held_by_member_id='somebody'",
                    "work_items SET held_by_member_id=NULL",
                    "took this Task over",
                ),
                (
                    "work_items SET lifecycle='archived'",
                    "work_items SET lifecycle='open'",
                    "closed",
                ),
                (
                    "work_items SET plan_status='draft'",
                    "work_items SET plan_status='ready'",
                    "not ready",
                ),
                (
                    "space_state SET estop_at='now'",
                    "space_state SET estop_at=NULL",
                    "emergency",
                ),
                (
                    "projects SET deleted_at='now'",
                    "projects SET deleted_at=NULL",
                    "removed",
                ),
            ] {
                db.execute(&format!("UPDATE {set}"), []).unwrap();
                assert!(why(run(&pool, &next)).contains(says), "{says}");
                db.execute(&format!("UPDATE {unset}"), []).unwrap();
            }
            db.execute("UPDATE work_items SET held_by_member_id='somebody'", [])
                .unwrap();
            drop(pool);
            let pool = StorePool::open(&space).unwrap();
            assert!(why(run(&pool, &next)).contains("took this Task over"));
            db.execute("UPDATE work_items SET held_by_member_id=NULL", [])
                .unwrap();

            // What it depends on, what its actions outside did, and what it is.
            let before = create(&pool, draft(&pool, "before")).unwrap();
            db.execute(
                "INSERT INTO work_item_edges(task_id,depends_on_id,created_at) VALUES(?,?,'now')",
                (task.to_string(), before.to_string()),
            )
            .unwrap();
            assert!(why(run(&pool, &next)).contains("depends on"));
            db.execute("DELETE FROM work_item_edges", []).unwrap();
            db.execute(
                "INSERT INTO effect_receipts(id,operation_id,work_item_id,action,destination,request_sha256,payload_json,state,created_at,updated_at)
                 VALUES('eff_1','o',?,'send','x',?,'{}','unknown','now','now')",
                (task.to_string(), "0".repeat(64)),
            )
            .unwrap();
            assert!(why(run(&pool, &next)).contains("outside"));
            db.execute("UPDATE effect_receipts SET state='sent'", [])
                .unwrap();
            let goal = WorkItemDraft {
                kind: WorkItemKind::Goal,
                ..draft(&pool, "goal")
            };
            let goal = create(&pool, goal).unwrap();
            let patrol = create(
                &pool,
                WorkItemDraft {
                    goal_id: Some(goal),
                    ..draft(&pool, "patrol")
                },
            )
            .unwrap();
            assert_eq!(count(), 1);

            // A Task that was split up only groups its parts, which have its Goal.
            let last = run(&pool, &next).unwrap();
            take(&pool, &last.session).unwrap();
            block_on(pool.reconcile_sessions(&[])).unwrap();
            let part = child(&pool, "c").unwrap();
            assert!(why(run(&pool, &request(task, "three", None))).contains("split up"));
            let view = block_on(pool.work_items(Some(part))).unwrap();
            assert_eq!(view[0].parent_id, Some(task.to_string()));
            let under = create(
                &pool,
                WorkItemDraft {
                    parent_id: Some(patrol),
                    ..draft(&pool, "u")
                },
            )
            .unwrap();
            let view = block_on(pool.work_items(Some(under))).unwrap();
            assert_eq!(view[0].goal_id, Some(goal.to_string()));
            assert_eq!(count(), 2);
        }

        #[test]
        fn later_runs_of_a_task_use_the_bound_session() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, task, first) = started(&dir.path().join("space"));
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            let session = first.session.session_id;
            given(&pool, &first.session, true);
            say(
                &pool,
                &first.session,
                vec![message(&first.session, E1, "OLD ANSWER")],
            );
            // Guidance the run never takes waits for its sender.
            let steer = QueueInput {
                attach: Vec::new(),
                idempotency_key: "q".into(),
                session_id: session,
                content: "faster".into(),
                pass_env: Vec::new(),
                origin: InputOrigin::LocalUser(sei_store::sqlite::local_user()),
                attended: false,
                steer: true,
                turn: Some(first.session.physical_session_id),
            };
            let steer = block_on(pool.enqueue(&steer)).unwrap().queue_item_id;
            // Not sent by itself while the run goes on to repair what its check found.
            let failed = settled(Outcome::Failed, 1);
            finish(&pool, &first.session, failed, Some(now("repair"))).unwrap();
            assert!(block_on(pool.dispatch(steer)).unwrap().is_none());
            let (repair, _) = block_on(pool.open_step(session.agent())).unwrap();
            end(&pool, &repair, Outcome::Succeeded, "t1");
            let entry = block_on(pool.queue_item(steer)).unwrap();
            assert_eq!(json!(entry.status), "paused");
            assert_eq!(entry.target_task_id, None);
            block_on(pool.recall(steer)).unwrap();
            // Only a run may change its harness, a person who did not take it over may not.
            assert_eq!(
                resume(&pool, &first.session, "claude", "x")
                    .unwrap_err()
                    .code,
                ErrorCode::ScopeForbidden
            );

            // The definition is the one of its own time.
            db.execute("UPDATE work_items SET title='Tidy more',revision=2", [])
                .unwrap();
            // One prepared for what the Task was before is refused.
            assert!(why(run(&pool, &request(task, "two", None))).contains("changed"));
            let request = |task, key: &str, provider| RunRequest {
                revision: 2,
                ..request(task, key, provider)
            };
            let second = run(&pool, &request(task, "two", None)).unwrap();
            assert_eq!(second.session.session_id, session);
            assert_eq!(
                second.session.resume_native_session_id.as_deref(),
                Some("t1")
            );
            assert!(
                second.prompt.starts_with("Tidy more\n\nRemove"),
                "{}",
                second.prompt
            );
            end(&pool, &second.session, Outcome::Failed, "t1");
            assert_eq!(closed(&pool, &second).as_deref(), Some("failed"));

            // On another harness it is still that Session, which passes on what it knows.
            let third = run(&pool, &request(task, "three", Some("claude"))).unwrap();
            assert_eq!(
                (
                    third.session.session_id,
                    third.session.resume_native_session_id.clone()
                ),
                (session, None)
            );
            let told = given(&pool, &third.session, true);
            assert!(
                texts(&told).iter().any(|t| t.contains("OLD ANSWER")),
                "{:?}",
                texts(&told)
            );
            block_on(pool.note_handover(&third.session, HandoverState::Delivered, "c1")).unwrap();
            // Nobody may copy the thread while a turn works in it.
            assert_eq!(
                block_on(pool.native_session(session.agent())).unwrap(),
                None
            );
            end(&pool, &third.session, Outcome::Cancelled, "c1");
            assert_eq!(closed(&pool, &third).as_deref(), Some("cancelled"));

            // Starting over leaves it the Session and the Task, and nothing it was told before.
            let fresh = RunRequest {
                fresh_context: Some("it went astray".into()),
                ..request(task, "four", None)
            };
            let fourth = run(&pool, &fresh).unwrap();
            assert_eq!(
                (
                    fourth.session.session_id,
                    fourth.session.resume_native_session_id.clone()
                ),
                (session, None)
            );
            assert_eq!(
                texts(&given(&pool, &fourth.session, true)),
                Vec::<&str>::new()
            );
            let boundary = || -> i64 {
                db.query_row("SELECT context_reset_seq FROM work_items", [], |r| r.get(0))
                    .unwrap()
            };
            let at = boundary();
            assert!(at > 0);
            run(&pool, &fresh).unwrap();
            assert_eq!(boundary(), at);

            // The daemon dies: nobody saw the end, and only somebody who looked goes on.
            take(&pool, &fourth.session).unwrap();
            block_on(pool.reconcile_sessions(&[])).unwrap();
            let view = || block_on(pool.work_items(Some(task))).unwrap().remove(0);
            let outcomes: Vec<_> = view()
                .runs
                .into_iter()
                .map(|r| r.outcome.unwrap())
                .collect();
            assert_eq!(outcomes, ["faulted", "cancelled", "failed", "completed"]);
            let next = request(task, "five", None);
            assert!(why(run(&pool, &next)).contains("reviewed"));
            let next = RunRequest {
                reviewed: true,
                ..next
            };
            run(&pool, &next).unwrap();

            let view = view();
            assert_eq!((view.session_id, view.runs.len()), (Some(session), 5));
            assert_eq!(view.runs[4].definition["title"], "Tidy up");
            assert_eq!(view.runs[3].definition["title"], "Tidy more");
            assert!(view.runs.iter().all(|r| r.attempts.len() == 1));
            assert_eq!(boundary(), at);

            // The database itself keeps to it.
            let refuses = |sql: &str, says: &str| {
                let e = db.execute(sql, []).unwrap_err().to_string();
                assert!(e.contains(says), "{e}");
            };
            refuses("DELETE FROM runs", "never physically deleted");
        }

        #[test]
        fn a_run_that_failed_is_tried_again_as_it_was_until_a_later_one_starts() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, task, first) = started(&dir.path().join("space"));
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            let retry = |key: &str, run: &str| RunRequest {
                request: json!({ "run_id": run }),
                retry: Some(run.into()),
                ..request(task, key, None)
            };
            let one = retry("r1", &first.run_id);
            assert!(why(run(&pool, &one)).contains("under way"));
            finish(&pool, &first.session, settled(Outcome::Failed, 1), None).unwrap();

            // The Task goes on changing; the run does not.
            db.execute("UPDATE work_items SET title='Tidy more',revision=2", [])
                .unwrap();
            let again = run(&pool, &one).unwrap();
            assert_eq!(
                (&again.run_id, &again.prompt, again.task_revision),
                (&first.run_id, &first.prompt, 1)
            );
            assert_eq!(again.session.session_id, first.session.session_id);
            assert_eq!(
                again.session.resume_native_session_id.as_deref(),
                Some("t1")
            );
            // Asked twice, or long after, it is the same attempt.
            db.execute(
                "UPDATE rpc_idempotency_receipts SET expires_at='2020-01-01' WHERE expires_at IS NOT NULL AND method<>'project.register'",
                [],
            )
            .unwrap();
            assert!(!run(&pool, &one).unwrap().session.fresh);
            let as_new = RunRequest {
                retry: None,
                ..one.clone()
            };
            let clash = run(&pool, &as_new).unwrap_err();
            assert_eq!(clash.code, ErrorCode::ConflictIdempotency);
            assert!(why(run(&pool, &retry("r2", &first.run_id))).contains("under way"));
            take(&pool, &again.session).unwrap();
            end(&pool, &again.session, Outcome::Failed, "t1");
            let view = of(&pool, &first.run_id);
            let tries: Vec<_> = (view.attempts.iter())
                .map(|a| (a.attempt_no, a.reason.as_str(), a.ended_at.is_some()))
                .collect();
            assert_eq!(tries, [(1, "first", true), (2, "retry", true)]);
            assert_eq!(
                (view.task_revision, &view.definition["title"]),
                (1, &json!("Tidy up"))
            );
            assert_eq!(
                steps(&pool, &first),
                [step("1/turn", "failed", 0), step("2/turn", "failed", 0)]
            );

            // All that holds a new run up holds this up too, and leaves nothing behind.
            db.execute(
                "INSERT INTO effect_receipts(id,operation_id,work_item_id,action,destination,request_sha256,payload_json,state,created_at,updated_at)
                 VALUES('eff_1','o',?,'send','x',?,'{}','sent','now','now')",
                (task.to_string(), "0".repeat(64)),
            )
            .unwrap();
            let before = create(&pool, draft(&pool, "before")).unwrap();
            db.execute(
                "INSERT INTO work_item_edges(task_id,depends_on_id,created_at) VALUES(?,?,'now')",
                (task.to_string(), before.to_string()),
            )
            .unwrap();
            let third = retry("r3", &first.run_id);
            assert!(why(run(&pool, &third)).contains("depends on"));
            db.execute("DELETE FROM work_item_edges", []).unwrap();
            for (set, unset, says) in [
                (
                    "work_items SET held_by_member_id='somebody'",
                    "work_items SET held_by_member_id=NULL",
                    "took this Task over",
                ),
                (
                    "effect_receipts SET state='unknown'",
                    "effect_receipts SET state='sent'",
                    "outside",
                ),
            ] {
                db.execute(&format!("UPDATE {set}"), []).unwrap();
                assert!(why(run(&pool, &third)).contains(says), "{says}");
                db.execute(&format!("UPDATE {unset}"), []).unwrap();
            }
            assert_eq!(closed(&pool, &first).as_deref(), Some("failed"));
            assert_eq!(of(&pool, &first.run_id).attempts.len(), 2);

            // A later run closes it for good, whatever became of that one.
            let revised = |key: &str| RunRequest {
                revision: 2,
                ..request(task, key, None)
            };
            let later = run(&pool, &revised("two")).unwrap();
            assert!(later.prompt.starts_with("Tidy more"));
            end(&pool, &later.session, Outcome::Failed, "t1");
            assert!(why(run(&pool, &third)).contains("a later run"));
            let last = run(&pool, &retry("r4", &later.run_id)).unwrap();
            assert_eq!(last.prompt, later.prompt);
            end(&pool, &last.session, Outcome::Succeeded, "t1");
            assert_eq!(closed(&pool, &later).as_deref(), Some("completed"));
            let done = retry("r5", &later.run_id);
            assert!(why(run(&pool, &done)).contains("only a run that failed"));
            let lost = run(&pool, &revised("three")).unwrap();
            take(&pool, &lost.session).unwrap();
            block_on(pool.reconcile_sessions(&[])).unwrap();
            assert!(why(run(&pool, &retry("r6", &lost.run_id))).contains("nobody saw"));
        }

        #[test]
        fn a_run_that_rests_does_not_go_on_where_the_space_moved_to() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, task, first) = started(&dir.path().join("space"));
            take(&pool, &first.session).unwrap();
            let rest = Some(next("go on", Some("2000-01-01T00:00:00Z")));
            finish(&pool, &first.session, settled(Outcome::Failed, 1), rest).unwrap();
            assert_eq!(closed(&pool, &first), None);
            pool.take_over().unwrap();
            assert_eq!(closed(&pool, &first).as_deref(), Some("failed"));
            assert!(block_on(pool.due_steps(false)).unwrap().is_empty());
            // Its Owner can go on with it there, in a thread of that host.
            let retry = |key: &str| RunRequest {
                retry: Some(first.run_id.clone()),
                ..request(task, key, None)
            };
            let again = run(&pool, &retry("r")).unwrap();
            assert_eq!(again.run_id, first.run_id);
            assert_eq!(again.session.resume_native_session_id, None);
            // Split up since, it only groups its parts.
            end(&pool, &again.session, Outcome::Failed, "t2");
            let part = WorkItemDraft {
                parent_id: Some(task),
                ..draft(&pool, "part")
            };
            create(&pool, part).unwrap();
            assert!(why(run(&pool, &retry("s"))).contains("split up"));
        }

        #[test]
        fn a_run_whose_input_was_purged_is_not_tried_again_and_no_copy_of_it_is_left() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, task, first) = started(&dir.path().join("space"));
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            end(&pool, &first.session, Outcome::Failed, "t1");
            // The Task itself is somebody's to change, and is not history.
            db.execute(
                "UPDATE work_items SET title='New',objective_md='Other',revision=2",
                [],
            )
            .unwrap();
            let second = RunRequest {
                revision: 2,
                ..request(task, "two", None)
            };
            let second = run(&pool, &second).unwrap();
            end(&pool, &second.session, Outcome::Failed, "t1");
            let copies = |text: &str| -> i64 {
                db.query_row(
                    "SELECT (SELECT count(*) FROM runs WHERE instr(definition_snapshot_json,?1))
                       +(SELECT count(*) FROM rpc_idempotency_receipts WHERE instr(coalesce(response_json,''),?1))
                       +(SELECT count(*) FROM run_steps WHERE instr(coalesce(state_json,'')||coalesce(result_json,''),?1))",
                    [text],
                    |r| r.get(0),
                )
                .unwrap()
            };
            assert_eq!((copies("dead code"), copies("Other")), (1, 1));
            let agent = first.session.session_id;
            erase(
                &pool,
                &dir,
                agent.agent(),
                first.session.prompt_event_id.unwrap(),
            );
            assert_eq!((copies("dead code"), copies("Other")), (0, 1));
            erase(
                &pool,
                &dir,
                agent.agent(),
                second.session.prompt_event_id.unwrap(),
            );
            assert_eq!(copies("Other"), 0);
            let retry = RunRequest {
                retry: Some(second.run_id.clone()),
                ..request(task, "r", None)
            };
            assert!(why(run(&pool, &retry)).contains("purged"));
        }

        #[test]
        fn a_run_is_only_completed_when_its_check_passed() {
            let verified = |outcome| VerificationFact {
                candidate_revision: "c".into(),
                check_id: "k".into(),
                outcome,
                reason: "test".into(),
                detail: json!({ "type": "verification" }),
            };
            for (check, said) in [
                (Some(Outcome::Succeeded), "completed"),
                (Some(Outcome::Failed), "failed"),
                (Some(Outcome::TimedOut), "failed"),
                (None, "failed"),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (pool, other) = open(&dir.path().join("space"));
                let verify = json!({ "command": "true", "repair_attempts": 1 });
                let task = create(
                    &pool,
                    WorkItemDraft {
                        verify: Some(verify),
                        ..draft(&pool, "t")
                    },
                )
                .unwrap();
                let started = run(
                    &pool,
                    &RunRequest {
                        workspace_id: other.workspace_id,
                        ..request(task, "one", Some("codex"))
                    },
                )
                .unwrap();
                let settle = |turn: &DelegatedSession, check, then| {
                    let end = TurnSettlement {
                        verification: check,
                        ..settled(Outcome::Succeeded, 1)
                    };
                    finish(&pool, turn, end, then).unwrap().unwrap()
                };
                let failed = Some(verified(Outcome::Failed));
                let goes_on = settle(&started.session, failed, Some(now("fix it")));
                assert_eq!(goes_on.outcome, None);
                // The repair is a turn of the same attempt, and its check is the one that counts.
                let (repair, prompt) =
                    block_on(pool.open_step(started.session.session_id.agent())).unwrap();
                assert_eq!(prompt, "fix it");
                let ended = settle(&repair, check.map(verified), None);
                assert_eq!(ended.outcome.as_deref(), Some(said), "{check:?}");
                let view = block_on(pool.work_items(Some(task))).unwrap();
                let attempt = &view[0].runs[0].attempts[0];
                assert_eq!(
                    attempt.physical_session_id,
                    Some(repair.physical_session_id.to_string())
                );
            }
        }

        const ASKED: &str = "run `make release`";

        /// The turn stopped to ask for something, and the run waits for the answer.
        fn asks(pool: &StorePool, turn: &DelegatedSession) -> GateId {
            take(pool, turn).unwrap();
            let end = TurnSettlement {
                cause: Some(Cause::NeedsApproval),
                ..settled(Outcome::Failed, 0)
            };
            let asked = Asked {
                what: ASKED.into(),
                tool: "command".into(),
                params: json!({ "command": "make release" }),
                sha256: "a".repeat(64),
            };
            let next = NextStep {
                when: When::Approved(vec![asked]),
                ..now("it was approved")
            };
            let state = finish(pool, turn, end, Some(next)).unwrap().unwrap();
            assert_eq!((state.outcome, state.wakes_at), (None, None));
            state.gate_id.unwrap()
        }

        fn answer(
            pool: &StorePool,
            caller: &StoreCaller,
            gate_id: GateId,
            key: &str,
            approve: bool,
        ) -> Answer<GateAnswered> {
            let answer = GateAnswer {
                idempotency_key: key.into(),
                gate_id,
                approve,
                note: Some("mind the step".into()),
                choice: None,
            };
            block_on(pool.resolve_gate(caller, &answer))
        }

        #[test]
        fn non_owner_caller_cannot_resolve_gate_or_start_execution() {
            use sei_store::DeviceStore;
            use sei_types::{
                schema::{GrantTarget, Permission},
                store::WorkItemChange,
            };
            const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
            let dir = tempfile::tempdir().unwrap();
            let (pool, task, run_) = started(&dir.path().join("space"));
            let gate = asks(&pool, &run_.session);
            let other = create(&pool, draft(&pool, "other")).unwrap();
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            let id = DEVICE.parse().unwrap();
            let caller = StoreCaller::Device {
                id,
                member_id: "owner".into(),
            };
            let space = block_on(pool.space_id()).unwrap();
            let all = [
                "workspace.read",
                "workspace.write",
                "workspace.manage",
                "gate.approve",
            ]
            .map(|permission| json!({ "permission": permission, "target": { "space": space } }));

            let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
            let done = || {
                (
                    count("SELECT count(*) FROM runs"),
                    count("SELECT count(*) FROM agent_queue_items"),
                    count("SELECT count(*) FROM gates WHERE status='pending'"),
                )
            };
            let before = done();
            let tries = |says: ErrorCode| {
                let said =
                    [true, false].map(|yes| answer(&pool, &caller, gate, "k", yes).map(drop));
                let start = block_on(pool.run_task(&caller, &request(other, "r", Some("codex"))));
                let input = QueueInput {
                    attach: Vec::new(),
                    idempotency_key: "i".into(),
                    session_id: run_.session.session_id,
                    content: "go on".into(),
                    pass_env: Vec::new(),
                    origin: InputOrigin::Device(id),
                    steer: false,
                    turn: None,
                    attended: false,
                };
                let input = block_on(pool.enqueue(&input)).map(drop);
                let accept = WorkItemChange::Complete;
                let write = (pool).acting(
                    id,
                    Permission::WorkspaceWrite,
                    GrantTarget::Space(space),
                    true,
                );
                let change =
                    block_on(write.change_work_item(&caller, "c", task, &accept)).map(drop);
                for tried in said.into_iter().chain([start.map(drop), input, change]) {
                    assert_eq!(tried.unwrap_err().code, says);
                }
                assert_eq!(done(), before);
            };
            // Nobody knows this device.
            tries(ErrorCode::ScopeForbidden);
            db.execute(
                "INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
                 SELECT ?,id,'owner','d','cli','key','member',?,'local_approval','now' FROM hosts",
                (DEVICE, json!(all).to_string()),
            )
            .unwrap();
            // Every permission there is does not make somebody else the Owner.
            for role in ["member", "admin", "observer"] {
                db.execute("UPDATE paired_devices SET role=?", [role])
                    .unwrap();
                tries(ErrorCode::ScopeForbidden);
            }
            db.execute(
                "UPDATE paired_devices SET role='owner',scopes_json=NULL",
                [],
            )
            .unwrap();
            tries(ErrorCode::ScopeForbidden);
            db.execute(
                "UPDATE paired_devices SET scopes_json=?,revoked_at='now'",
                [json!(all).to_string()],
            )
            .unwrap();
            tries(ErrorCode::DeviceRevoked);

            // Who something is done for has no default: left out, nothing is stored.
            for table in ["gates", "work_items", "timeline_events", "channel_bindings"] {
                let column = db
                    .query_row(
                        "SELECT \"notnull\"=1 AND dflt_value IS NULL FROM pragma_table_info(?)
                         WHERE name IN ('triggered_by_role','origin_role','acts_for_role')",
                        [table],
                        |r| r.get::<_, bool>(0),
                    )
                    .unwrap();
                assert!(column, "{table}");
            }
            let left_out = db.execute(
                "INSERT INTO gates(id,agent_id,kind,title,payload_json,created_at)
                 SELECT 'gat_x',agent_id,kind,title,payload_json,created_at FROM gates",
                [],
            );
            assert!(
                left_out
                    .unwrap_err()
                    .to_string()
                    .contains("triggered_by_role")
            );

            // The Owner's own device can do it, if it may answer at all.
            for (scopes, refused) in [(&all[..3], true), (&all[..], false)] {
                db.execute(
                    "UPDATE paired_devices SET revoked_at=NULL,scopes_json=?",
                    [json!(scopes).to_string()],
                )
                .unwrap();
                if refused {
                    let said = answer(&pool, &caller, gate, "k", false).unwrap_err();
                    assert_eq!(said.code, ErrorCode::ScopeForbidden);
                }
            }
            let done = answer(&pool, &caller, gate, "k", true).unwrap();
            assert_eq!(done.status, "approved");
        }

        #[test]
        fn turn_boundary_gate_survives_restart_and_resumes_same_run() {
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, task, run_) = started(&space);
            let gate = asks(&pool, &run_.session);
            let session = run_.session.session_id;
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();

            // Nothing goes on by itself, however often the daemon starts, and nothing else begins.
            drop(pool);
            let (pool, _) = starts(&space, "b", &[]);
            drop(pool);
            let (pool, _) = starts(&space, "c", &[]);
            assert_eq!(steps(&pool, &run_), [step("1/turn", "held", 0)]);
            assert!(block_on(pool.due_steps(true)).unwrap().is_empty());
            assert_eq!(block_on(pool.next_wake()).unwrap(), None);
            let refused = why(run(&pool, &request(task, "two", None)));
            assert!(refused.contains("waits for an answer"), "{refused}");
            assert!(resume(&pool, &run_.session, "codex", "past it").is_err());
            let shown = block_on(pool.gates(None, true)).unwrap();
            assert_eq!(shown.len(), 1);
            assert_eq!(shown[0].requests[0].what, ASKED);
            assert_eq!(shown[0].run_id.as_deref(), Some(run_.run_id.as_str()));

            // What changed while it waited counts, and leaves the question open.
            let host = &StoreCaller::Host;
            for (set, unset, says) in [
                (
                    "work_items SET held_by_member_id='somebody'",
                    "work_items SET held_by_member_id=NULL",
                    "took this Task over",
                ),
                (
                    "space_state SET estop_at='now'",
                    "space_state SET estop_at=NULL",
                    "emergency",
                ),
                (
                    "work_items SET lifecycle='completed'",
                    "work_items SET lifecycle='open'",
                    "closed",
                ),
            ] {
                db.execute(&format!("UPDATE {set}"), []).unwrap();
                let refused = answer(&pool, host, gate, "k", true).unwrap_err();
                assert!(refused.message.contains(says), "{}", refused.message);
                db.execute(&format!("UPDATE {unset}"), []).unwrap();
            }
            let nobody = StoreCaller::Device {
                id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
                member_id: "owner".into(),
            };
            assert!(answer(&pool, &nobody, gate, "k", true).is_err());
            assert_eq!(block_on(pool.gates(None, true)).unwrap().len(), 1);

            // The first answer counts. Given again it is the same one, and any other is too late.
            let done = answer(&pool, host, gate, "k", true).unwrap();
            assert_eq!(done.status, "approved");
            assert_eq!(done.run.as_ref().unwrap().run_id, run_.run_id);
            assert_eq!(answer(&pool, host, gate, "k", true).unwrap(), done);
            for approve in [true, false] {
                let late = answer(&pool, host, gate, "late", approve).unwrap_err();
                assert_eq!(late.code, ErrorCode::CardClosed);
            }
            // It goes on also if the daemon that got the answer never did anything with it.
            drop(pool);
            let (pool, _) = starts(&space, "d", &[]);
            let due = block_on(pool.due_steps(true)).unwrap();
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].launch, json!({ "place": "there" }));
            let (turn, prompt) = block_on(pool.open_step(session.agent())).unwrap();
            assert_eq!(prompt, "it was approved\n\nThe user adds:\nmind the step");
            assert_eq!(turn.resume_native_session_id.as_deref(), Some("t1"));
            take(&pool, &turn).unwrap();
            assert!(block_on(pool.due_steps(true)).unwrap().is_empty());
            finish(&pool, &turn, settled(Outcome::Succeeded, 1), None).unwrap();
            assert_eq!(closed(&pool, &run_).as_deref(), Some("completed"));
            assert_eq!(steps(&pool, &run_), [step("1/turn", "completed", 0)]);
            assert_eq!(of(&pool, &run_.run_id).attempts.len(), 1);

            // The history says that it was asked and answered, and not for what.
            let mut said = db
                .prepare("SELECT kind||payload_json FROM agent_events WHERE kind LIKE 'gate.%' ORDER BY stream_seq")
                .unwrap();
            let said: Vec<String> = said
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(said.len(), 2, "{said:?}");
            assert!(said[0].starts_with("gate.opened") && said[1].starts_with("gate.resolved"));
            assert!(said.iter().all(|text| !text.contains("make release")));
        }

        #[test]
        fn a_run_that_waits_for_an_answer_ends_with_a_refusal_a_stop_or_a_purge_of_what_it_asked() {
            let host = &StoreCaller::Host;
            for how in ["deny", "stop", "purge"] {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, run_) = started(&dir.path().join("space"));
                let gate = asks(&pool, &run_.session);
                let session = run_.session.session_id;
                let (outcome, status) = match how {
                    "deny" => {
                        let done = answer(&pool, host, gate, "k", false).unwrap();
                        assert_eq!(
                            done.run.as_ref().unwrap().outcome.as_deref(),
                            Some("failed")
                        );
                        ("failed", "denied")
                    }
                    "stop" => {
                        block_on(pool.drop_step(session.agent(), true, "stopped")).unwrap();
                        ("cancelled", "cancelled")
                    }
                    _ => {
                        erase(
                            &pool,
                            &dir,
                            session.agent(),
                            run_.session.prompt_event_id.unwrap(),
                        );
                        ("failed", "cancelled")
                    }
                };
                assert_eq!(closed(&pool, &run_).as_deref(), Some(outcome), "{how}");
                let shown = block_on(pool.gates(Some(gate), false)).unwrap();
                assert_eq!(shown[0].status, status, "{how}");
                assert_eq!(shown[0].requests.is_empty(), how == "purge");
                let late = answer(&pool, host, gate, "late", true).unwrap_err();
                assert_eq!(late.code, ErrorCode::CardClosed, "{how}");
                assert!(block_on(pool.due_steps(true)).unwrap().is_empty());
                // Whoever wants more starts another run.
                run(&pool, &request(task, "two", None)).unwrap();
            }
        }

        #[test]
        fn a_purge_leaves_no_copy_of_a_question_that_was_answered() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, _, run) = started(&dir.path().join("space"));
            let gate = asks(&pool, &run.session);
            answer(&pool, &StoreCaller::Host, gate, "k", false).unwrap();
            let kept = || -> String {
                let sql = "SELECT payload_json||resolution_json FROM gates";
                db(&dir).query_row(sql, [], |r| r.get(0)).unwrap()
            };
            assert!(kept().contains("make release") && kept().contains("mind the step"));
            let input = run.session.prompt_event_id.unwrap();
            erase(&pool, &dir, run.session.session_id.agent(), input);
            assert!(!kept().contains("make release") && !kept().contains("mind the step"));
        }

        #[test]
        fn a_step_goes_on_only_once_it_is_known_what_the_last_one_did_outside() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, task, run_) = started(&dir.path().join("space"));
            let turn = &run_.session;
            let db = db(&dir);
            db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            db.execute(
                "INSERT INTO standing_grants(id,bot_id,scope,model,grant_kind,policy_json,granted_by_member,expires_at,created_at)
                 VALUES('grt_1',?,'post','m','outbound_action','{\"destinations\":[\"here\"]}','owner','2999-01-01T00:00:00Z','now')",
                [turn.session_id.agent().to_string()],
            )
            .unwrap();
            let effect = |id: &str| EffectIntent {
                operation_id: id.into(),
                agent_id: turn.session_id.agent(),
                task_id: Some(task),
                run_id: Some(run_.run_id.clone()),
                action: "post".into(),
                destination: "here".into(),
                payload: json!({ "text": "done" }),
                grant_ref: "grt_1".into(),
            };
            take(&pool, turn).unwrap();
            // What nothing allows is not even stored.
            let elsewhere = EffectIntent {
                destination: "there".into(),
                ..effect("x")
            };
            assert!(block_on(pool.intend(&elsewhere)).is_err());
            assert!(of(&pool, &run_.run_id).effects.is_empty());
            for id in ["one", "two"] {
                assert_eq!(block_on(pool.intend(&effect(id))).unwrap().state, "pending");
            }
            let claim = |id: &str| block_on(pool.claim_effect(id)).unwrap();
            let payload = json!({ "text": "done" });
            assert_eq!(claim("one"), EffectClaim::Send(payload));
            assert_eq!(claim("one"), EffectClaim::Taken("sending".into()));
            // Another action under the same name is a mistake.
            let other = EffectIntent {
                payload: json!({ "text": "other" }),
                ..effect("one")
            };
            let clash = block_on(pool.intend(&other)).unwrap_err();
            assert_eq!(clash.code, ErrorCode::ConflictIdempotency);

            let failed = settled(Outcome::Failed, 1);
            let state = finish(&pool, turn, failed, Some(now("repair it")));
            assert_eq!(state.unwrap().unwrap().outcome, None);
            let waits = || {
                block_on(pool.due_steps(true)).unwrap().is_empty()
                    && block_on(pool.next_wake()).unwrap().is_none()
            };
            assert!(waits());

            // Allowed when it was stored, and not any more when it is to be sent.
            db.execute(
                "UPDATE standing_grants SET revoked_at='now',revoked_reason='r'",
                [],
            )
            .unwrap();
            assert!(matches!(claim("two"), EffectClaim::Withdrawn(_)));
            assert!(matches!(claim("two"), EffectClaim::Withdrawn(_)));
            let settle = |fact| block_on(pool.settle_effect("one", fact)).unwrap().state;
            assert_eq!(settle(EffectFact::Unknown("no answer".into())), "unknown");
            assert!(waits());
            // The other side has it in its queue: neither done nor unclear, also after a restart.
            assert_eq!(settle(EffectFact::Accepted("q7".into())), "sending");
            let left = block_on(pool.unsettled_effects()).unwrap();
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].state, "sending");
            assert_eq!(left[0].external_ref.as_deref(), Some("q7"));
            assert!(waits());
            // A receipt that comes late is still a receipt, and no later doubt undoes it.
            assert_eq!(
                settle(EffectFact::NeverArrived("not there".into())),
                "failed"
            );
            assert_eq!(settle(EffectFact::Arrived("r1".into())), "sent");
            assert_eq!(settle(EffectFact::NeverArrived("not there".into())), "sent");
            assert_eq!(settle(EffectFact::Unknown("no answer".into())), "sent");
            assert_eq!(settle(EffectFact::Arrived("r2".into())), "sent");
            let shown = of(&pool, &run_.run_id).effects;
            assert_eq!(shown[0].external_ref.as_deref(), Some("r1"));
            assert_eq!(shown[1].state, "withdrawn");
            let late = block_on(pool.settle_effect("two", EffectFact::Arrived("r".into())));
            assert!(late.is_err(), "it was never sent");
            assert_eq!(block_on(pool.due_steps(true)).unwrap().len(), 1);
        }

        #[test]
        fn sigkill_at_every_phase_boundary_advances_each_step_exactly_once() {
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, _, run) = started(&space);
            let session = run.session.session_id;
            let left = |pool: &StorePool| block_on(pool.due_steps(true)).unwrap();
            let open = |pool: &StorePool| block_on(pool.open_step(session.agent())).unwrap();

            // It was accepted and never carried out: the next daemon does that, in the same turn.
            drop(pool);
            let (pool, _) = starts(&space, "b", &[]);
            let due = left(&pool);
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].launch, json!({ "place": "here" }));
            let (turn, prompt) = open(&pool);
            assert_eq!(turn.physical_session_id, run.session.physical_session_id);
            assert_eq!(prompt, run.prompt);
            take(&pool, &turn).unwrap();
            // It is taken once, and its prompt is not kept for a second time.
            let again = take(&pool, &turn).unwrap_err();
            assert_eq!(again.code, ErrorCode::Conflict);
            let kept: String = db(&dir)
                .query_row("SELECT state_json FROM run_steps", [], |r| r.get(0))
                .unwrap();
            assert!(!kept.contains("Remove dead code"), "{kept}");
            assert!(block_on(pool.open_step(session.agent())).is_err());
            assert!(left(&pool).is_empty());

            // Its end and what follows are one: a daemon that dies then goes on with the repair.
            let failed = settled(Outcome::Failed, 1);
            finish(&pool, &turn, failed, Some(now("repair it"))).unwrap();
            drop(pool);
            let (pool, _) = starts(&space, "c", &[]);
            assert_eq!(left(&pool)[0].launch, json!({ "place": "there" }));
            let (repair, prompt) = open(&pool);
            assert_eq!(prompt, "repair it");
            assert_ne!(repair.physical_session_id, turn.physical_session_id);
            // It died after the turn was opened, before it was sent.
            drop(pool);
            let (pool, _) = starts(&space, "d", &[]);
            assert_eq!(left(&pool).len(), 1);
            assert_eq!(open(&pool), (repair.clone(), prompt));
            let told: i64 = db(&dir)
                .query_row(
                    "SELECT count(*) FROM timeline_events WHERE json_extract(payload_json,'$.text')='repair it'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(told, 1);

            // It died after that was sent: nobody knows what it did, and nobody sends it again.
            take(&pool, &repair).unwrap();
            drop(pool);
            let (pool, _) = starts(&space, "e", &[]);
            assert!(left(&pool).is_empty());
            assert_eq!(closed(&pool, &run).as_deref(), Some("faulted"));
            assert_eq!(
                steps(&pool, &run),
                [
                    step("1/turn", "failed", 1),
                    step("1/repair-1", "faulted", 2)
                ]
            );
        }

        #[test]
        fn ten_thousand_sleeping_steps_hold_zero_heap_and_one_alarm() {
            let dir = tempfile::tempdir().unwrap();
            let (pool, _, run) = started(&dir.path().join("space"));
            take(&pool, &run.session).unwrap();
            let rest = Some(next("go on", Some("2999-01-01T00:00:00Z")));
            let state = finish(&pool, &run.session, settled(Outcome::Failed, 1), rest);
            let wakes = state.unwrap().unwrap().wakes_at.unwrap();
            assert_eq!(wakes, "2999-01-01T00:00:00.000Z");
            // The same run many times over, each a second later than the last.
            let db = db(&dir);
            db.execute_batch(
                "PRAGMA foreign_keys=OFF; BEGIN; DROP TRIGGER trg_runs_admission_guard;
                 CREATE TEMP TABLE n AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<9999) SELECT i FROM n;",
            )
            .unwrap();
            for (table, ids) in [
                (
                    "work_items",
                    "id=printf('wrk_01KD%022d',i),bound_agent_id=NULL,active_agent_id=NULL",
                ),
                (
                    "runs",
                    "id=printf('run_01KD%022d',i),task_id=printf('wrk_01KD%022d',i),agent_id=printf('agt_01KD%022d',i),trigger_key='k'||i",
                ),
                (
                    "run_steps",
                    "run_id=printf('run_01KD%022d',i),agent_id=printf('agt_01KD%022d',i),next_wake_at=strftime('%Y-%m-%dT%H:%M:%fZ',next_wake_at,'+'||i||' seconds')",
                ),
            ] {
                db.execute_batch(&format!(
                    "CREATE TEMP TABLE c AS SELECT t.*,n.i FROM {table} t,n WHERE t.rowid=(SELECT max(rowid) FROM {table});
                     UPDATE c SET {ids}; ALTER TABLE c DROP COLUMN i; INSERT INTO {table} SELECT * FROM c; DROP TABLE c;"
                ))
                .unwrap_or_else(|e| panic!("{table}: {e}"));
            }
            db.execute_batch("COMMIT").unwrap();

            // All a daemon has of them is when the first one is due, found without a look at the others.
            let sleeping = "SELECT count(*),count(DISTINCT next_wake_at) FROM run_steps WHERE phase='sleeping'";
            let found = db.query_row(sleeping, [], |r| Ok((r.get(0)?, r.get(1)?)));
            assert_eq!(found.unwrap(), (10_000, 10_000));
            let wake = block_on(pool.next_wake()).unwrap().unwrap();
            let first: jiff::Timestamp = wakes.parse().unwrap();
            let expected = first.as_millisecond() - jiff::Timestamp::now().as_millisecond();
            assert!((wake - expected).abs() < 5_000, "{wake} {expected}");
            assert!(block_on(pool.due_steps(false)).unwrap().is_empty());
            let plan: String = db
                .query_row(
                    "EXPLAIN QUERY PLAN SELECT min(next_wake_at) FROM run_steps WHERE phase='sleeping'",
                    [],
                    |r| r.get(3),
                )
                .unwrap();
            assert!(plan.starts_with("SEARCH"), "{plan}");

            // When they are all due at once they come in batches, each of them once.
            db.execute(
                "UPDATE run_steps SET next_wake_at='2000-01-01T00:00:00.000Z' WHERE rowid%50=0",
                [],
            )
            .unwrap();
            assert!(block_on(pool.next_wake()).unwrap().unwrap() < 0);
            let mut woken = std::collections::HashSet::new();
            let mut batches = Vec::new();
            loop {
                let due = block_on(pool.due_steps(false)).unwrap();
                if due.is_empty() {
                    break;
                }
                batches.push(due.len());
                for step in due {
                    assert!(woken.insert(step.session_id), "twice");
                }
            }
            assert_eq!(batches, [64, 64, 64, 8]);
        }

        #[test]
        fn stale_fencing_token_from_pre_restart_worker_is_rejected_and_kept_as_evidence() {
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, _, run) = started(&space);
            take(&pool, &run.session).unwrap();
            let token = || -> (i64, Option<String>) {
                let sql = "SELECT fencing_token,lease_owner FROM run_steps";
                let row = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, r.get(1)?));
                db(&dir).query_row(sql, [], row).unwrap()
            };
            assert_eq!(token(), (1, Some("d".into())));
            // Whoever takes over a turn that goes on has a lease of its own.
            drop(pool);
            let (pool, _) = starts(&space, "e", &[&run.session]);
            assert_eq!(token(), (2, Some("e".into())));
            assert_eq!(closed(&pool, &run), None);
            // The next one does not find its Worker, and settles it.
            drop(pool);
            let (pool, _) = starts(&space, "f", &[]);
            assert_eq!(closed(&pool, &run).as_deref(), Some("faulted"));

            let before = (steps(&pool, &run), token());
            let head = block_on(pool.stream_head(run.session.session_id.agent())).unwrap();
            let late = || vec![message(&run.session, E1, "it is done")];
            let stale = pool.append_turn(run.session.physical_session_id, head, late());
            assert_eq!(block_on(stale).unwrap_err().code, ErrorCode::Conflict);
            let done = settled(Outcome::Succeeded, 1);
            let stale = finish(&pool, &run.session, done, Some(now("more")));
            assert_eq!(stale.unwrap_err().code, ErrorCode::Conflict);
            assert_eq!(
                take(&pool, &run.session).unwrap_err().code,
                ErrorCode::Conflict
            );
            for _ in 0..2 {
                block_on(pool.append_late(&run.session, late())).unwrap();
            }
            let kept: i64 = db(&dir)
                .query_row(
                    "SELECT count(*) FROM timeline_events WHERE id=?",
                    [E1],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(kept, 1);
            assert_eq!((steps(&pool, &run), token()), before);
            assert_eq!(closed(&pool, &run).as_deref(), Some("faulted"));
        }

        #[test]
        fn crash_loop_trips_restart_limit_5_and_graceful_or_quota_pauses_do_not_count() {
            let why = |pool: &StorePool, run: &RunStarted| {
                let steps = of(pool, &run.run_id).steps;
                steps.last().unwrap().reason.clone()
            };
            // During a turn that its Worker carries on with.
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (mut pool, _, run) = started(&space);
            take(&pool, &run.session).unwrap();
            for died in 1..5 {
                // One that leaves in order says so first.
                for _ in 0..3 {
                    block_on(pool.park_step(&run.session)).unwrap();
                    drop(pool);
                    let (next, broken) = starts(&space, "e", &[&run.session]);
                    assert_eq!((broken, steps(&next, &run)[0].2), (0, died - 1));
                    pool = next;
                }
                drop(pool);
                let (next, broken) = starts(&space, "e", &[&run.session]);
                assert_eq!((broken, steps(&next, &run)[0].2), (0, died));
                pool = next;
            }
            // It got further, so that is another reason to die than before.
            say(
                &pool,
                &run.session,
                vec![message(&run.session, E1, "step 2")],
            );
            for died in 1..5 {
                drop(pool);
                let (next, broken) = starts(&space, "e", &[&run.session]);
                assert_eq!((broken, steps(&next, &run)[0].2), (0, died));
                pool = next;
            }
            drop(pool);
            let (pool, broken) = starts(&space, "e", &[&run.session]);
            assert_eq!(broken, 1);
            assert_eq!(closed(&pool, &run).as_deref(), Some("faulted"));
            assert_eq!(why(&pool, &run).as_deref(), Some("restart_limit"));

            // One that kills each daemon before it is even sent, and one that only rests.
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (mut pool, task, run) = started(&space);
            take(&pool, &run.session).unwrap();
            let rest = Some(next("go on", Some("2999-01-01T00:00:00Z")));
            finish(&pool, &run.session, settled(Outcome::Failed, 1), rest).unwrap();
            for _ in 0..7 {
                drop(pool);
                pool = starts(&space, "e", &[]).0;
            }
            assert_eq!(steps(&pool, &run), [step("1/turn", "sleeping", 0)]);
            db(&dir)
                .execute(
                    "UPDATE run_steps SET next_wake_at='2000-01-01T00:00:00.000Z'",
                    [],
                )
                .unwrap();
            assert_eq!(block_on(pool.due_steps(false)).unwrap().len(), 1);
            for died in 1..5 {
                drop(pool);
                pool = starts(&space, "e", &[]).0;
                assert_eq!(steps(&pool, &run), [step("1/turn", "pending", died)]);
            }
            drop(pool);
            let (pool, broken) = starts(&space, "e", &[]);
            assert_eq!(broken, 0);
            assert_eq!(closed(&pool, &run).as_deref(), Some("faulted"));
            assert_eq!(why(&pool, &run).as_deref(), Some("restart_limit"));
            // It was given up, which is not a failure to simply try again.
            let again = RunRequest {
                retry: Some(run.run_id.clone()),
                ..request(task, "again", None)
            };
            let refused = super::runs::run(&pool, &again).unwrap_err();
            assert!(refused.message.contains("nobody saw how this run ended"));
        }

        #[test]
        fn a_run_that_rests_goes_on_in_its_thread_a_few_times_and_not_against_anybody() {
            let past = || Some(next("go on", Some("2000-01-01T00:00:00Z")));
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (pool, _, run) = started(&space);
            let id = run.session.session_id;
            let mut turn = run.session.clone();
            // It got nothing done three times, then something, then nothing three times again.
            for (output, goes_on) in [
                (0, true),
                (0, true),
                (9, true),
                (0, true),
                (0, true),
                (0, false),
            ] {
                take(&pool, &turn).unwrap();
                let state = finish(&pool, &turn, settled(Outcome::Failed, output), past());
                let state = state.unwrap().unwrap();
                assert_eq!(state.outcome.is_none(), goes_on, "{state:?}");
                if goes_on {
                    // Nothing else runs in its Session meanwhile.
                    let other = resume(&pool, &turn, "codex", "on top").unwrap_err();
                    assert_eq!(other.code, ErrorCode::Conflict);
                    assert!(block_on(pool.open_step(id.agent())).is_err());
                    assert_eq!(block_on(pool.due_steps(false)).unwrap().len(), 1);
                    let (opened, prompt) = block_on(pool.open_step(id.agent())).unwrap();
                    assert_eq!(prompt, "go on");
                    assert_eq!(opened.resume_native_session_id.as_deref(), Some("t1"));
                    turn = opened;
                }
            }
            assert_eq!(steps(&pool, &run), [step("1/turn", "failed", 0)]);
            assert_eq!(of(&pool, &run.run_id).attempts.len(), 1);

            // A turn that was cancelled, or that nobody saw end, is never followed by another.
            for (outcome, said) in [
                (Outcome::Cancelled, "cancelled"),
                (Outcome::Unknown, "faulted"),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (pool, _, run) = started(&dir.path().join("space"));
                take(&pool, &run.session).unwrap();
                let state = finish(&pool, &run.session, settled(outcome, 1), past());
                assert_eq!(state.unwrap().unwrap().outcome.as_deref(), Some(said));
            }

            // It is looked at again before it goes on, and anybody may end it while it rests.
            for (set, said) in [
                (
                    "work_items SET held_by_member_id='somebody'",
                    Some("took the Task over"),
                ),
                ("work_items SET lifecycle='archived'", Some("closed")),
                ("space_state SET estop_at='now'", Some("emergency stop")),
                ("space_state SET estop_at=NULL", None),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (pool, _, run) = started(&dir.path().join("space"));
                take(&pool, &run.session).unwrap();
                finish(&pool, &run.session, settled(Outcome::Failed, 1), past()).unwrap();
                db(&dir).execute(&format!("UPDATE {set}"), []).unwrap();
                match said {
                    Some(said) => {
                        assert!(block_on(pool.due_steps(false)).unwrap().is_empty());
                        assert_eq!(closed(&pool, &run).as_deref(), Some("failed"));
                        let steps = of(&pool, &run.run_id).steps;
                        assert!(
                            steps[0].reason.as_ref().unwrap().contains(said),
                            "{steps:?}"
                        );
                    }
                    None => {
                        let id = run.session.session_id;
                        let dropped =
                            block_on(pool.drop_step(id.agent(), true, "stopped")).unwrap();
                        assert_eq!(dropped.unwrap().outcome.as_deref(), Some("cancelled"));
                        assert_eq!(
                            block_on(pool.drop_step(id.agent(), true, "stopped")).unwrap(),
                            None
                        );
                        assert_eq!(block_on(pool.next_wake()).unwrap(), None);
                    }
                }
            }
        }

        mod graph {
            use super::*;
            use sei_types::{
                policy::Budget,
                store::{
                    BudgetView, Limit,
                    WorkItemChange::{self, Approve, Cancel, Complete, Update},
                },
            };

            fn alone() -> (tempfile::TempDir, StorePool) {
                let dir = tempfile::tempdir().unwrap();
                let (pool, turn) = open(&dir.path().join("space"));
                end(&pool, &turn, Outcome::Succeeded, "t0");
                (dir, pool)
            }

            fn change(
                pool: &StorePool,
                key: &str,
                id: WorkItemId,
                to: WorkItemChange,
            ) -> Answer<Vec<(String, Vec<String>)>> {
                let key = &format!("change-{key}");
                let stuck = block_on(pool.change_work_item(&StoreCaller::Host, key, id, &to))?;
                Ok(stuck.into_iter().map(|w| (w.first, w.waiting)).collect())
            }

            fn limit(open: u32) -> WorkItemChange {
                Update {
                    uses: vec![],
                    not_uses: vec![],
                    share_results: None,
                    depends_on: Vec::new(),
                    not_depends_on: Vec::new(),
                    goal_id: None,
                    max_open: Some(open),
                    max_drafts: None,
                    budget: None,
                }
            }

            fn after(needs: &[WorkItemId], not: &[WorkItemId]) -> WorkItemChange {
                Update {
                    uses: vec![],
                    not_uses: vec![],
                    share_results: None,
                    depends_on: needs.to_vec(),
                    not_depends_on: not.to_vec(),
                    goal_id: None,
                    max_open: None,
                    max_drafts: None,
                    budget: None,
                }
            }

            fn towards(goal: WorkItemId) -> WorkItemChange {
                Update {
                    uses: vec![],
                    not_uses: vec![],
                    share_results: None,
                    depends_on: Vec::new(),
                    not_depends_on: Vec::new(),
                    goal_id: Some(goal),
                    max_open: None,
                    max_drafts: None,
                    budget: None,
                }
            }

            fn goal(pool: &StorePool, key: &str, open: u32) -> WorkItemId {
                let new = WorkItemDraft {
                    kind: WorkItemKind::Goal,
                    ..draft(pool, key)
                };
                let id = create(pool, new).unwrap();
                change(pool, &format!("{key}-limit"), id, limit(open)).unwrap();
                id
            }

            /// A Task of `goal`: a draft, or open at once.
            fn of(
                pool: &StorePool,
                key: &str,
                goal: WorkItemId,
                waits: bool,
                needs: &[WorkItemId],
            ) -> Answer<WorkItemId> {
                create(
                    pool,
                    WorkItemDraft {
                        goal_id: Some(goal),
                        draft: waits,
                        depends_on: needs.to_vec(),
                        ..draft(pool, key)
                    },
                )
            }

            fn part(
                pool: &StorePool,
                key: &str,
                of: WorkItemId,
                needs: &[WorkItemId],
            ) -> Answer<WorkItemId> {
                create(
                    pool,
                    WorkItemDraft {
                        parent_id: Some(of),
                        depends_on: needs.to_vec(),
                        ..draft(pool, key)
                    },
                )
            }

            fn status(pool: &StorePool, id: WorkItemId) -> (String, String) {
                let view = block_on(pool.work_items(Some(id))).unwrap().remove(0);
                (view.plan_status, view.lifecycle)
            }

            fn held_back(pool: &StorePool, id: WorkItemId) -> String {
                let view = block_on(pool.work_items(Some(id))).unwrap().remove(0);
                view.held_back.unwrap_or_default()
            }

            fn says<T: std::fmt::Debug>(answer: Answer<T>, text: &str) {
                let e = answer.unwrap_err();
                assert_eq!(e.code, ErrorCode::Conflict, "{}", e.message);
                assert!(e.message.contains(text), "{}", e.message);
            }

            #[test]
            fn wait_cycle_is_rejected_at_registration() {
                let (_dir, pool) = alone();
                let own = |key: &str| create(&pool, draft(&pool, key)).unwrap();
                let (whole, other, third) = (own("whole"), own("other"), own("third"));
                let half = part(&pool, "half", whole, &[other]).unwrap();
                // The whole waits for its part, and that waits for the other one.
                says(
                    change(&pool, "1", other, after(&[whole], &[])),
                    "neither could ever finish",
                );
                says(
                    change(&pool, "2", other, after(&[half], &[])),
                    "neither could ever finish",
                );
                says(
                    change(&pool, "3", whole, after(&[half], &[])),
                    "neither could ever finish",
                );
                says(
                    change(&pool, "4", half, after(&[whole], &[])),
                    "neither could ever finish",
                );
                // What the whole waits for, its parts wait for.
                change(&pool, "5", third, after(&[half], &[])).unwrap();
                says(
                    change(&pool, "6", whole, after(&[third], &[])),
                    "neither could ever finish",
                );
                assert!(why(run(&pool, &request(half, "r", None))).contains("depends on"));
                // A refusal keeps the other half of the change back as well.
                says(
                    change(&pool, "7", third, after(&[other, third], &[half])),
                    "neither could ever finish",
                );
                let view = block_on(pool.work_items(Some(third))).unwrap();
                assert_eq!(view[0].depends_on, [half.to_string()]);
                // One prerequisite takes the place of another in one change.
                change(&pool, "8", half, after(&[third], &[other])).unwrap_err();
                change(&pool, "9", third, after(&[other], &[half])).unwrap();
                change(&pool, "10", half, after(&[third], &[other])).unwrap();
                let goal = goal(&pool, "goal", 5);
                change(&pool, "11", half, after(&[goal], &[])).unwrap();
                change(&pool, "11b", half, after(&[], &[goal])).unwrap();
                // What the whole needs, no part of it starts or is needed before.
                let (all, first) = (own("all"), own("first"));
                let piece = part(&pool, "piece", all, &[]).unwrap();
                change(&pool, "12", all, after(&[first], &[])).unwrap();
                says(
                    change(&pool, "13", first, after(&[piece], &[])),
                    "neither could ever finish",
                );
                assert!(why(run(&pool, &request(piece, "p", None))).contains("depends on"));
                change(&pool, "14", piece, Cancel).unwrap();
                let last = own("last");
                change(&pool, "15", last, after(&[first], &[])).unwrap();
                says(change(&pool, "16", last, Complete), "is not completed");
            }

            #[test]
            fn reserve_room_for_prerequisites() {
                let (dir, pool) = alone();
                let one = goal(&pool, "goal", 1);
                let first = of(&pool, "first", one, true, &[]).unwrap();
                let second = of(&pool, "second", one, true, &[first]).unwrap();
                // It would take the only place, and what it waits for could never get one.
                let told = change(&pool, "go", second, Approve);
                says(told, &format!("no way to finish {first};"));
                says(of(&pool, "third", one, false, &[first]), "no way to finish");
                assert_eq!(status(&pool, second), ("draft".into(), "open".into()));
                assert!(why(run(&pool, &request(second, "r", None))).contains("not ready"));
                change(&pool, "a", first, Approve).unwrap();
                says(change(&pool, "go", second, Approve), "as many open Tasks");
                // Being held, stopped or split up gives no place back, and a part takes none.
                let db = db(&dir);
                db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
                db.execute(
                    "UPDATE work_items SET held_by_member_id='somebody',estop_at='now' WHERE id=?",
                    [first.to_string()],
                )
                .unwrap();
                let half = part(&pool, "half", first, &[]).unwrap();
                says(change(&pool, "go", second, Approve), "as many open Tasks");
                says(change(&pool, "c", first, Complete), "still open");
                change(&pool, "h", half, Complete).unwrap();
                change(&pool, "c", first, Complete).unwrap();
                // The refusals used nothing up: the very same approval counts now, and once.
                change(&pool, "go", second, Approve).unwrap();
                change(&pool, "go", second, Approve).unwrap();
                assert_eq!(status(&pool, second), ("ready".into(), "open".into()));
                assert_eq!(held_back(&pool, second), "");
                says(change(&pool, "again", second, Approve), "only a draft");

                // Somebody else can still finish and leave: that is waiting, not a dead end.
                let two = goal(&pool, "two", 2);
                let free = of(&pool, "free", two, false, &[]).unwrap();
                let need = of(&pool, "need", two, true, &[]).unwrap();
                let wait = of(&pool, "wait", two, true, &[need]).unwrap();
                assert!(change(&pool, "w", wait, Approve).unwrap().is_empty());
                // Given up, it is no longer waited for in silence.
                change(&pool, "x", need, Cancel).unwrap();
                assert_eq!(status(&pool, need), ("rejected".into(), "open".into()));
                assert!(held_back(&pool, wait).contains("given up"));
                says(change(&pool, "cw", wait, Complete), "given up");
                says(of(&pool, "late", two, true, &[need]), "given up");
                change(&pool, "f", free, Cancel).unwrap();
                assert_eq!(status(&pool, free), ("ready".into(), "archived".into()));

                // Drafts have places of their own.
                for i in 0..5 {
                    of(&pool, &format!("d{i}"), one, true, &[]).unwrap();
                }
                says(of(&pool, "d5", one, true, &[]), "as many drafts");
                let views = block_on(pool.goals()).unwrap();
                let view = views.iter().find(|v| v.id == one.to_string()).unwrap();
                assert_eq!(
                    (view.open, view.max_open, view.drafts, view.max_drafts),
                    (1, 1, 5, 5)
                );

                // Two approvals for the last place: one of them gets it.
                let last = goal(&pool, "last", 1);
                let both = ["l1", "l2"].map(|key| of(&pool, key, last, true, &[]).unwrap());
                let won = std::thread::scope(|s| {
                    let each = both.map(|id| {
                        let pool = pool.clone();
                        s.spawn(move || change(&pool, &id.to_string(), id, Approve).is_ok())
                    });
                    each.map(|t| t.join().unwrap())
                });
                assert_eq!(won.iter().filter(|&&won| won).count(), 1);
            }

            #[test]
            fn check_release_paths_across_goals() {
                let (_dir, pool) = alone();
                // Each Goal has one place, taken by a Task that waits for a draft of the other.
                let (a, b) = (goal(&pool, "a", 1), goal(&pool, "b", 1));
                let need_a = of(&pool, "need a", a, true, &[]).unwrap();
                let need_b = of(&pool, "need b", b, true, &[]).unwrap();
                let in_a = of(&pool, "in a", a, false, &[need_b]).unwrap();
                says(of(&pool, "in b", b, false, &[need_a]), "no way to finish");
                // One that is open already keeps what it was given since, and somebody is told.
                let in_b = of(&pool, "in b2", b, false, &[]).unwrap();
                let id = |id: WorkItemId| id.to_string();
                let mut stuck = change(&pool, "late", in_b, after(&[need_a], &[])).unwrap();
                stuck.sort();
                let mut both = vec![(id(need_a), vec![id(in_b)]), (id(need_b), vec![id(in_a)])];
                both.sort();
                assert_eq!(stuck, both);
                assert!(held_back(&pool, in_b).contains("not completed"));
                let seen = |goal: WorkItemId| {
                    let views = block_on(pool.goals()).unwrap();
                    views
                        .into_iter()
                        .find(|v| v.id == id(goal))
                        .unwrap()
                        .stuck
                        .len()
                };
                assert_eq!((seen(a), seen(b)), (1, 1));
                // A place more in one of them is a way out for both.
                assert!(change(&pool, "more", a, limit(2)).unwrap().is_empty());
                assert!(!change(&pool, "less", a, limit(1)).unwrap().is_empty());
                assert!(
                    change(&pool, "drop", in_b, after(&[], &[need_a]))
                        .unwrap()
                        .is_empty()
                );

                // A part of one Task may have to be finished before a draft that another part
                // needs. Its place comes back in the end.
                let (c, d) = (goal(&pool, "c", 1), goal(&pool, "d", 1));
                let whole = of(&pool, "whole", c, true, &[]).unwrap();
                let early = part(&pool, "early", whole, &[]).unwrap();
                let between = of(&pool, "between", d, true, &[early]).unwrap();
                part(&pool, "late part", whole, &[between]).unwrap();
                assert!(change(&pool, "whole", whole, Approve).unwrap().is_empty());
                // With one place for both, neither order works.
                let e = goal(&pool, "e", 1);
                let whole = of(&pool, "whole e", e, true, &[]).unwrap();
                let early = part(&pool, "early e", whole, &[]).unwrap();
                let between = of(&pool, "between e", e, true, &[early]).unwrap();
                part(&pool, "late e", whole, &[between]).unwrap();
                let told = change(&pool, "whole e", whole, Approve);
                says(told, &format!("no way to finish {between};"));
                change(&pool, "e2", e, limit(2)).unwrap();
                assert!(change(&pool, "whole e", whole, Approve).unwrap().is_empty());
            }

            #[test]
            fn a_place_is_not_given_to_what_cannot_finish_nor_is_a_way_out_overlooked() {
                let (_dir, pool) = alone();
                let gone = create(&pool, draft(&pool, "gone")).unwrap();
                let one = goal(&pool, "one", 1);
                let broken = of(&pool, "broken", one, true, &[]).unwrap();
                part(&pool, "never", broken, &[gone]).unwrap();
                change(&pool, "gone", gone, Cancel).unwrap();
                let next = of(&pool, "next", one, true, &[]).unwrap();
                // A part of it needs what was given up, so it would keep the only place.
                let told = change(&pool, "broken", broken, Approve);
                says(told, &format!("no way to finish {next};"));
                // More places would not help whoever waits for it: they do not wait for each other.
                let open = create(&pool, draft(&pool, "open")).unwrap();
                let stuck = change(&pool, "on broken", open, after(&[broken], &[])).unwrap();
                assert!(stuck.is_empty(), "{stuck:?}");

                // Two that each need more than one turn at the only place. The one tried first is a
                // dead end, as it needs the other one.
                let (c, d) = (goal(&pool, "c", 1), goal(&pool, "d", 5));
                let halves = |name: &str, needs: &[WorkItemId]| {
                    let whole = of(&pool, name, c, true, &[]).unwrap();
                    let early = part(&pool, &format!("early {name}"), whole, &[]).unwrap();
                    let needs = [needs, &[early]].concat();
                    let between = of(&pool, &format!("between {name}"), d, true, &needs).unwrap();
                    part(&pool, &format!("late {name}"), whole, &[between]).unwrap();
                    (whole, between)
                };
                let (first, between) = halves("first", &[]);
                let (second, _) = halves("second", &[]);
                change(&pool, "order", between, after(&[second], &[])).unwrap();
                let waits = create(&pool, draft(&pool, "waits")).unwrap();
                let stuck = change(&pool, "way out", waits, after(&[first], &[])).unwrap();
                assert!(stuck.is_empty(), "{stuck:?}");
                // Without that order there is none, and somebody is told.
                change(&pool, "both", between, after(&[first], &[])).unwrap_err();
                let last = of(&pool, "last", c, false, &[between]).unwrap_err();
                assert!(
                    last.message.contains("no way to finish"),
                    "{}",
                    last.message
                );
                let open = of(&pool, "open c", c, false, &[]).unwrap();
                let stuck = change(&pool, "keeps it", open, after(&[between], &[])).unwrap();
                let told = stuck.iter().any(|(_, who)| who.contains(&open.to_string()));
                assert!(told, "{stuck:?}");
            }

            #[test]
            fn a_prerequisite_added_during_a_run_holds_its_next_step_and_uses_nothing_up() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                take(&pool, &first.session).unwrap();
                let before = create(&pool, draft(&pool, "before")).unwrap();
                change(&pool, "late", task, after(&[before], &[])).unwrap();
                // The turn under way goes on, and what it comes to is kept.
                let failed = settled(Outcome::Failed, 1);
                let state = finish(&pool, &first.session, failed, Some(now("repair"))).unwrap();
                assert!(state.unwrap().outcome.is_none());
                let due = || block_on(pool.due_steps(false)).unwrap().len();
                assert_eq!((due(), block_on(pool.next_wake()).unwrap()), (0, None));
                assert!(held_back(&pool, task).contains("depends on"));
                // Nor does a restart let it slip through.
                drop(pool);
                let (pool, _) = starts(&dir.path().join("space"), "e", &[]);
                assert!(block_on(pool.due_steps(true)).unwrap().is_empty());
                says(change(&pool, "too soon", task, Complete), "under way");
                change(&pool, "done", before, Complete).unwrap();
                assert!(block_on(pool.next_wake()).unwrap().is_some());
                assert_eq!(block_on(pool.due_steps(false)).unwrap().len(), 1);
                let seen = super::of(&pool, &first.run_id);
                assert_eq!((seen.attempts.len(), seen.steps[1].restarts), (1, 0));
                let (turn, prompt) =
                    block_on(pool.open_step(first.session.session_id.agent())).unwrap();
                assert_eq!(prompt, "repair");
                end(&pool, &turn, Outcome::Succeeded, "t1");

                // The other way round, the run is never admitted.
                let again = create(&pool, draft(&pool, "again")).unwrap();
                change(&pool, "early", task, after(&[again], &[])).unwrap();
                assert!(why(run(&pool, &request(task, "two", None))).contains("depends on"));
                let view = block_on(pool.work_items(Some(task))).unwrap();
                assert_eq!(view[0].runs.len(), 1);
                change(&pool, "given up", again, Cancel).unwrap();
                assert!(why(run(&pool, &request(task, "two", None))).contains("given up"));
                change(&pool, "without", task, after(&[], &[again])).unwrap();
                run(&pool, &request(task, "two", None)).unwrap();
            }

            #[test]
            fn a_whole_tree_with_its_sessions_gets_one_goal_or_nothing_changes() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                let db = db(&dir);
                db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
                let one = goal(&pool, "one", 1);
                says(change(&pool, "busy", task, towards(one)), "under way");
                end(&pool, &first.session, Outcome::Succeeded, "t1");
                let mut whole = draft(&pool, "whole");
                whole.draft = true;
                let whole = create(&pool, whole).unwrap();
                db.execute(
                    "UPDATE work_items SET parent_id=? WHERE id=?",
                    (whole.to_string(), task.to_string()),
                )
                .unwrap();
                // Its parts wait for the same approval.
                assert!(why(run(&pool, &request(task, "two", None))).contains("not ready"));
                change(&pool, "yes", whole, Approve).unwrap();
                let goals = || -> Vec<Option<String>> {
                    db.prepare(
                        "SELECT goal_id FROM work_items WHERE id IN (?1,?2) UNION ALL SELECT goal_id FROM agents WHERE id=?3",
                    )
                    .unwrap()
                    .query_map(
                        (whole.to_string(), task.to_string(), first.session.session_id.agent().to_string()),
                        |r| r.get(0),
                    )
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
                };
                says(
                    change(&pool, "part", task, towards(one)),
                    "a part has the Goal",
                );
                let filler = of(&pool, "filler", one, false, &[]).unwrap();
                says(
                    change(&pool, "full", whole, towards(one)),
                    "as many open Tasks",
                );
                change(&pool, "gone", filler, Cancel).unwrap();
                // A Session that also works on something else keeps the whole tree where it is.
                let elsewhere = create(&pool, draft(&pool, "elsewhere")).unwrap();
                db.execute(
                    "UPDATE work_items SET bound_agent_id=? WHERE id=?",
                    (
                        first.session.session_id.agent().to_string(),
                        elsewhere.to_string(),
                    ),
                )
                .unwrap();
                says(
                    change(&pool, "shared", whole, towards(one)),
                    "also works on something else",
                );
                assert_eq!(goals(), [None, None, None]);
            }

            mod duties {
                use super::*;
                use sei_store::DutyStore;
                use sei_types::{
                    id::AgentId,
                    schema::QueueItemStatus,
                    store::{BotChange, BotStore, DutyWake},
                };

                fn conn(dir: &tempfile::TempDir) -> Connection {
                    let db = db(dir);
                    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
                    db
                }

                /// A Space with a Task that its Bot split up into `n` parts, and the batch of them.
                fn split(
                    n: usize,
                ) -> (
                    tempfile::TempDir,
                    StorePool,
                    WorkItemId,
                    Vec<WorkItemId>,
                    String,
                ) {
                    let (dir, pool) = alone();
                    let whole = create(&pool, draft(&pool, "whole")).unwrap();
                    let parts: Vec<_> = (0..n)
                        .map(|i| part(&pool, &format!("part {i}"), whole, &[]).unwrap())
                        .collect();
                    let batch = watch(&pool, "batch", whole, &parts).unwrap();
                    (dir, pool, whole, parts, batch)
                }

                fn watch(
                    pool: &StorePool,
                    key: &str,
                    item: WorkItemId,
                    parts: &[WorkItemId],
                ) -> Answer<String> {
                    for bot in block_on(pool.bots(None)).unwrap() {
                        let to = BotChange::Choose(Choice {
                            provider: "codex".into(),
                            model: None,
                            effort: None,
                        });
                        let key = format!("choose-{}", bot.id);
                        block_on(pool.change_bot(&StoreCaller::Host, &key, bot.id, &to)).unwrap();
                    }
                    block_on(pool.watch_batch(&format!("watch-{key}"), item, parts))
                }

                fn send(
                    dir: &tempfile::TempDir,
                    pool: &StorePool,
                    task: WorkItemId,
                    key: &str,
                    batch: &str,
                ) -> Answer<RunStarted> {
                    let workspace: String = db(dir)
                        .query_row("SELECT id FROM workspaces", [], |r| r.get(0))
                        .unwrap();
                    let to = RunRequest {
                        workspace_id: Some(workspace.parse().unwrap()),
                        batch: Some(batch.into()),
                        ..request(task, key, Some("codex"))
                    };
                    run(pool, &to)
                }

                fn wakes(pool: &StorePool) -> Vec<DutyWake> {
                    block_on(pool.wake_leads()).unwrap()
                }

                /// The next time the lead is to be woken has come.
                fn later(db: &Connection) {
                    db.execute(
                        "UPDATE coordination_duties SET next_delivery_at='2020-01-01T00:00:00.000Z'",
                        [],
                    )
                    .unwrap();
                }

                fn state(db: &Connection, duty: &str) -> (String, bool, bool) {
                    db.query_row(
                        "SELECT status,deadline_at IS NOT NULL,left_ms IS NOT NULL FROM coordination_duties WHERE id=?",
                        [duty],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .unwrap()
                }

                fn state_of(db: &Connection, duty: &str, what: &str) -> bool {
                    let sql = format!("SELECT {what} FROM coordination_duties WHERE id=?");
                    db.query_row(&sql, [duty], |r| r.get(0)).unwrap()
                }

                fn cards(pool: &StorePool) -> Vec<sei_types::store::GateView> {
                    let all = block_on(pool.gates(None, true)).unwrap();
                    all.into_iter().filter(|g| g.duty_id.is_some()).collect()
                }

                #[test]
                fn ordinary_child_completions_wake_lead_bot_once_when_batch_settles() {
                    let (dir, pool, whole, parts, batch) = split(10);
                    let db = conn(&dir);
                    assert_eq!(watch(&pool, "batch", whole, &parts).unwrap(), batch);
                    let runs: Vec<_> = (parts.iter())
                        .map(|&t| send(&dir, &pool, t, &t.to_string(), &batch).unwrap())
                        .collect();
                    for run in &runs[..9] {
                        end(&pool, &run.session, Outcome::Succeeded, "t");
                        assert!(wakes(&pool).is_empty());
                    }
                    end(&pool, &runs[9].session, Outcome::Succeeded, "t");
                    let woken = wakes(&pool);
                    assert_eq!(woken.len(), 1);
                    assert_eq!((&woken[0].batch_id, &woken[0].run_id), (&batch, &None));
                    assert_eq!(woken[0].work_item_id, whole.to_string());
                    let lead: String = db
                        .query_row(
                            "SELECT owner_agent_id FROM work_items WHERE id=?",
                            [whole.to_string()],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert_eq!(woken[0].lead.to_string(), lead);
                    assert!(wakes(&pool).is_empty());

                    // One that fails is worth a look at once; the others still count as one.
                    let more: Vec<_> = (0..3)
                        .map(|i| part(&pool, &format!("more {i}"), whole, &[]).unwrap())
                        .collect();
                    let batch = watch(&pool, "more", whole, &more).unwrap();
                    let runs: Vec<_> = (more.iter())
                        .map(|&t| send(&dir, &pool, t, &t.to_string(), &batch).unwrap())
                        .collect();
                    end(&pool, &runs[0].session, Outcome::Succeeded, "t");
                    end(&pool, &runs[1].session, Outcome::Failed, "t");
                    let woken = wakes(&pool);
                    assert_eq!(woken.len(), 1);
                    assert_eq!(woken[0].run_id.as_ref(), Some(&runs[1].run_id));
                    end(&pool, &runs[2].session, Outcome::Succeeded, "t");
                    let woken = wakes(&pool);
                    assert_eq!((woken.len(), &woken[0].run_id), (1, &None));

                    // One that is given up does not keep the others waiting.
                    let rest: Vec<_> = (0..2)
                        .map(|i| part(&pool, &format!("rest {i}"), whole, &[]).unwrap())
                        .collect();
                    let batch = watch(&pool, "rest", whole, &rest).unwrap();
                    let run = send(&dir, &pool, rest[0], "rest", &batch).unwrap();
                    end(&pool, &run.session, Outcome::Succeeded, "t");
                    assert!(wakes(&pool).is_empty());
                    change(&pool, "rest", rest[1], Cancel).unwrap();
                    assert_eq!(wakes(&pool).len(), 1);
                }

                #[test]
                fn what_a_bot_started_comes_back_to_it() {
                    // The split only gives each Bot a harness.
                    let (dir, pool, ..) = split(1);
                    let whole = create(&pool, draft(&pool, "of the Bot")).unwrap();
                    let parts: Vec<_> = (0..4)
                        .map(|i| part(&pool, &format!("its {i}"), whole, &[]).unwrap())
                        .collect();
                    let start = |task: WorkItemId, key: &str, for_lead| {
                        let workspace: String = db(&dir)
                            .query_row("SELECT id FROM workspaces", [], |r| r.get(0))
                            .unwrap();
                        let to = RunRequest {
                            workspace_id: Some(workspace.parse().unwrap()),
                            for_lead,
                            ..request(task, key, Some("codex"))
                        };
                        run(&pool, &to).unwrap()
                    };
                    let first = start(parts[0], "b0", true);
                    let second = start(parts[1], "b1", true);
                    end(&pool, &first.session, Outcome::Succeeded, "t");
                    assert!(wakes(&pool).is_empty(), "one is still at work");
                    // One that starts meanwhile is of the same batch, and a failure cannot wait.
                    let third = start(parts[2], "b2", true);
                    end(&pool, &third.session, Outcome::Failed, "t");
                    let woken = wakes(&pool);
                    assert_eq!(woken.len(), 1);
                    assert_eq!(woken[0].run_id.as_ref(), Some(&third.run_id));
                    assert_eq!(woken[0].work_item_id, whole.to_string());
                    end(&pool, &second.session, Outcome::Succeeded, "t");
                    let woken = wakes(&pool);
                    assert_eq!((woken.len(), &woken[0].run_id), (1, &None));
                    assert!(wakes(&pool).is_empty());

                    // What a person starts is theirs.
                    let own = start(parts[3], "b3", false);
                    end(&pool, &own.session, Outcome::Failed, "t");
                    assert!(wakes(&pool).is_empty());

                    // Nobody waits for a Task that is part of nothing, but a failure is told.
                    let alone = create(&pool, draft(&pool, "alone")).unwrap();
                    let run = start(alone, "b4", true);
                    end(&pool, &run.session, Outcome::Succeeded, "t");
                    assert!(wakes(&pool).is_empty());
                    let run = start(alone, "b5", true);
                    end(&pool, &run.session, Outcome::Failed, "t");
                    let woken = wakes(&pool);
                    assert_eq!(woken.len(), 1);
                    assert_eq!(woken[0].work_item_id, alone.to_string());
                    assert_eq!(woken[0].run_id.as_ref(), Some(&run.run_id));
                }

                #[test]
                fn a_batch_is_of_parts_only_and_knows_them_before_they_run() {
                    let (dir, pool, whole, parts, batch) = split(2);
                    let stranger = create(&pool, draft(&pool, "stranger")).unwrap();
                    says(watch(&pool, "s", whole, &[stranger]), "parts of the Task");
                    says(watch(&pool, "s", parts[0], &[whole]), "parts of the Task");
                    says(send(&dir, &pool, stranger, "s", &batch), "does not wait");
                    says(
                        send(&dir, &pool, parts[0], "s", "bat_none"),
                        "does not wait",
                    );
                    let same = watch(&pool, "batch", whole, &parts[..1]).unwrap_err();
                    assert_eq!(same.code, ErrorCode::ConflictIdempotency);
                    let goal = goal(&pool, "goal", 5);
                    let task = of(&pool, "task", goal, false, &[]).unwrap();
                    watch(&pool, "g", goal, &[task]).unwrap();
                }

                #[test]
                fn child_result_settlement_is_idempotent_across_restarts() {
                    let (dir, pool, _, parts, batch) = split(1);
                    let space = dir.path().join("space");
                    let db = conn(&dir);
                    let run = send(&dir, &pool, parts[0], "r", &batch).unwrap();
                    // The result and the wake are stored together, or neither is.
                    db.execute_batch("CREATE TRIGGER dies BEFORE UPDATE ON coordination_duties BEGIN SELECT RAISE(ABORT,'died'); END").unwrap();
                    let ended = |pool: &StorePool| {
                        block_on(pool.finish_session(&run.session, settled(Outcome::Succeeded, 1)))
                    };
                    ended(&pool).unwrap_err();
                    assert_eq!(closed(&pool, &run), None);
                    db.execute_batch("DROP TRIGGER dies").unwrap();
                    ended(&pool).unwrap();
                    assert_eq!(closed(&pool, &run).as_deref(), Some("completed"));

                    // It waits in the lead's queue, so that a restart neither loses nor repeats it.
                    let first = wakes(&pool).remove(0);
                    let lead = first.lead;
                    drop(pool);
                    let (pool, _) = starts(&space, "e", &[]);
                    later(&db);
                    assert!(wakes(&pool).is_empty());
                    let taken = || state_of(&db, &first.duty_id, "admitted_ref IS NOT NULL");
                    // Each turn that ends without a follow-up is told again, five times in all.
                    for told in 1..=5 {
                        let waits = block_on(pool.queue(lead)).unwrap();
                        assert_eq!(waits.len(), 1, "{told}");
                        let turn = block_on(pool.dispatch(waits[0].queue_item_id));
                        let turn = turn.unwrap().unwrap().0;
                        // While a turn has it, nobody is woken for it.
                        later(&db);
                        assert!(wakes(&pool).is_empty());
                        assert!(taken());
                        end(&pool, &turn, Outcome::Succeeded, "t");
                        assert!(!taken());
                        if told < 5 {
                            assert_eq!(wakes(&pool), std::slice::from_ref(&first));
                        }
                    }
                    assert!(wakes(&pool).is_empty());
                    assert!(cards(&pool).is_empty());
                    block_on(pool.due_steps(false)).unwrap();
                    block_on(pool.due_steps(false)).unwrap();
                    assert_eq!(cards(&pool).len(), 1);
                }

                #[test]
                fn a_run_tried_again_after_the_batch_settled_does_not_settle_it_twice() {
                    let (dir, pool, _, parts, batch) = split(1);
                    let run_ = send(&dir, &pool, parts[0], "r", &batch).unwrap();
                    end(&pool, &run_.session, Outcome::Failed, "t");
                    assert_eq!(wakes(&pool).len(), 2);
                    let again = RunRequest {
                        retry: Some(run_.run_id.clone()),
                        ..request(parts[0], "again", None)
                    };
                    let again = run(&pool, &again).unwrap();
                    end(&pool, &again.session, Outcome::Succeeded, "t");
                    assert_eq!(closed(&pool, &again).as_deref(), Some("completed"));
                    assert!(wakes(&pool).is_empty());
                }

                #[test]
                fn coordination_duty_deadline_sends_owner_a_recovery_card() {
                    let (dir, pool, whole, parts, batch) = split(1);
                    let space = dir.path().join("space");
                    let db = conn(&dir);
                    let set = |sql: &str, id: &str| db.execute(sql, [id]).unwrap();
                    let run_ = send(&dir, &pool, parts[0], "r", &batch).unwrap();
                    end(&pool, &run_.session, Outcome::Succeeded, "t");
                    let woken = wakes(&pool).remove(0);
                    let (duty, item) = (woken.duty_id.as_str(), whole.to_string());
                    let runs = ("awaiting_fulfillment".to_string(), true, false);
                    let still = ("awaiting_fulfillment".to_string(), false, true);
                    assert_eq!(state(&db, duty), runs);

                    // The clock stands still while nobody could follow up, and then goes on.
                    set("UPDATE work_items SET lifecycle='parked' WHERE id=?", &item);
                    assert_eq!(state(&db, duty), still);
                    set("UPDATE work_items SET estop_at='now' WHERE id=?", &item);
                    set("UPDATE work_items SET lifecycle='open' WHERE id=?", &item);
                    assert_eq!(state(&db, duty), still);
                    set("UPDATE work_items SET estop_at=NULL WHERE id=?", &item);
                    assert_eq!(state(&db, duty), runs);
                    db.execute("UPDATE space_state SET estop_at='now'", [])
                        .unwrap();
                    assert_eq!(state(&db, duty), still);
                    db.execute("UPDATE space_state SET estop_at=NULL", [])
                        .unwrap();
                    let gate = format!("gat_{}", ulid::Ulid::generate());
                    db.execute(
                        "INSERT INTO gates(id,work_item_id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
                         VALUES(?,?,?,'question','owner','which?','{}','now')",
                        (&gate, &item, woken.lead.to_string()),
                    )
                    .unwrap();
                    assert_eq!(state(&db, duty), still);
                    set("UPDATE gates SET status='denied' WHERE id=?", &gate);
                    assert_eq!(state(&db, duty), runs);
                    db.execute(
                        "INSERT INTO budget_ledgers(scope_kind,scope_id,window_key,limit_microusd,spent_microusd,updated_at) VALUES('work_item',?,'all',5,5,'now')",
                        [&item],
                    )
                    .unwrap();
                    assert_eq!(state(&db, duty), still);
                    db.execute("UPDATE budget_ledgers SET limit_microusd=9", [])
                        .unwrap();
                    assert_eq!(state(&db, duty), runs);
                    // What is left is kept: ten minutes stay ten minutes.
                    set(
                        "UPDATE coordination_duties SET deadline_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+600 seconds') WHERE id=?",
                        duty,
                    );
                    set("UPDATE work_items SET lifecycle='parked' WHERE id=?", &item);
                    let left: i64 = db
                        .query_row(
                            "SELECT left_ms FROM coordination_duties WHERE id=?",
                            [duty],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert!((590_000..=600_000).contains(&left), "{left}");
                    set("UPDATE work_items SET lifecycle='open' WHERE id=?", &item);

                    // A restart keeps the time, and the alarm knows it.
                    let at = || -> String {
                        db.query_row(
                            "SELECT deadline_at FROM coordination_duties WHERE id=?",
                            [duty],
                            |r| r.get(0),
                        )
                        .unwrap()
                    };
                    let before = at();
                    drop(pool);
                    let (pool, _) = starts(&space, "e", &[]);
                    assert_eq!(at(), before);
                    assert!(block_on(pool.next_wake()).unwrap().is_some());

                    // Another lead has it now.
                    let bot = "SELECT id FROM agents WHERE bot_role='space_coordinator'";
                    let bot: String = db.query_row(bot, [], |r| r.get(0)).unwrap();
                    db.execute(
                        "UPDATE work_items SET owner_agent_id=? WHERE id=?",
                        (&bot, &item),
                    )
                    .unwrap();
                    let bot: AgentId = bot.parse().unwrap();
                    assert_eq!(wakes(&pool)[0].lead, bot);

                    // Nobody followed up: a person is asked, once.
                    block_on(pool.due_steps(false)).unwrap();
                    assert!(cards(&pool).is_empty());
                    set(
                        "UPDATE coordination_duties SET deadline_at='2020-01-01T00:00:00.000Z' WHERE id=?",
                        duty,
                    );
                    block_on(pool.due_steps(false)).unwrap();
                    block_on(pool.due_steps(false)).unwrap();
                    let card = cards(&pool).remove(0);
                    assert_eq!(cards(&pool).len(), 1);
                    assert_eq!(card.duty_id.as_deref(), Some(duty));
                    assert_eq!(state(&db, duty), ("escalated".into(), false, false));
                    assert!(wakes(&pool).is_empty());
                    // The card keeps no run of the Task back.
                    assert!(!held_back(&pool, whole).contains("answer"));

                    // Yes wakes the lead once more, with all of its time. No lets it be.
                    let gate: GateId = card.gate_id;
                    let done = answer(&pool, &StoreCaller::Host, gate, "yes", true).unwrap();
                    assert!(done.run.is_none());
                    assert_eq!(state(&db, duty), runs);
                    assert_eq!(wakes(&pool)[0].lead, bot);
                    set(
                        "UPDATE coordination_duties SET deadline_at='2020-01-01T00:00:00.000Z' WHERE id=?",
                        duty,
                    );
                    block_on(pool.due_steps(false)).unwrap();
                    let gate: GateId = cards(&pool).remove(0).gate_id;
                    answer(&pool, &StoreCaller::Host, gate, "no", false).unwrap();
                    assert_eq!(state(&db, duty).0, "cancelled");
                }

                #[test]
                fn a_recovery_card_of_a_goal_does_not_hold_up_its_tasks() {
                    let (dir, pool) = alone();
                    let goal = goal(&pool, "goal", 5);
                    let one = of(&pool, "one", goal, false, &[]).unwrap();
                    let two = of(&pool, "two", goal, false, &[]).unwrap();
                    let batch = watch(&pool, "g", goal, &[one]).unwrap();
                    let first = send(&dir, &pool, one, "one", &batch).unwrap();
                    end(&pool, &first.session, Outcome::Succeeded, "t");
                    assert_eq!(wakes(&pool).len(), 1);
                    let past =
                        "UPDATE coordination_duties SET deadline_at='2020-01-01T00:00:00.000Z'";
                    conn(&dir).execute(past, []).unwrap();
                    block_on(pool.due_steps(false)).unwrap();
                    assert_eq!(cards(&pool).len(), 1);
                    let next = watch(&pool, "n", goal, &[two]).unwrap();
                    send(&dir, &pool, two, "two", &next).unwrap();
                }

                #[test]
                fn closing_the_task_drops_what_its_lead_had_to_do() {
                    let (dir, pool, whole, parts, batch) = split(1);
                    let db = conn(&dir);
                    let run_ = send(&dir, &pool, parts[0], "r", &batch).unwrap();
                    end(&pool, &run_.session, Outcome::Failed, "t");
                    let woken = wakes(&pool);
                    let two = &woken[1];
                    // Nobody has to look after what is closed.
                    change(&pool, "x", whole, Cancel).unwrap();
                    assert_eq!(block_on(pool.cancel_task(whole)).unwrap().left, 0);
                    assert_eq!(state(&db, &two.duty_id).0, "cancelled");
                    let waits = block_on(pool.queue(two.lead)).unwrap();
                    let sent = block_on(pool.dispatch(waits[0].queue_item_id));
                    assert!(sent.unwrap().is_none());
                    assert!(block_on(pool.queue(two.lead)).unwrap().is_empty());
                }

                #[test]
                fn a_patrol_keeps_its_place_until_somebody_closes_it() {
                    let (dir, pool, whole, _, _) = split(1);
                    let db = conn(&dir);
                    let patrol = |id: &str| {
                        db.execute(
                            "INSERT INTO coordination_duties(id,work_item_id,batch_id,duty_kind,lead_agent_id,status,created_at,updated_at)
                             SELECT ?1,id,?1,'patrol',owner_agent_id,'watching_batch','now','now' FROM work_items WHERE id=?2",
                            (id, whole.to_string()),
                        )
                    };
                    let now = |id: &str, status: &str| {
                        db.execute(
                            "UPDATE coordination_duties SET status=? WHERE id=?",
                            (status, id),
                        )
                        .unwrap()
                    };
                    patrol("dty_1").unwrap();
                    now("dty_1", "escalated");
                    patrol("dty_2").unwrap_err();
                    now("dty_1", "fulfilled");
                    patrol("dty_2").unwrap();
                    now("dty_2", "escalated");
                    // Nor does it end with its Task: what it started may still run.
                    change(&pool, "x", whole, Cancel).unwrap();
                    assert_eq!(block_on(pool.cancel_task(whole)).unwrap().left, 0);
                    assert_eq!(state(&db, "dty_2").0, "escalated");
                }

                #[test]
                fn subtree_cancel_yields_every_16_and_reports_unconfirmed_children_as_failed() {
                    let (dir, pool) = alone();
                    let whole = create(&pool, draft(&pool, "whole")).unwrap();
                    let middle = part(&pool, "middle", whole, &[]).unwrap();
                    let parts: Vec<_> = (0..40)
                        .map(|i| part(&pool, &format!("part {i}"), middle, &[]).unwrap())
                        .collect();
                    let batch = watch(&pool, "b", middle, &parts).unwrap();
                    let start =
                        |n: usize| send(&dir, &pool, parts[n], &n.to_string(), &batch).unwrap();
                    let (runs, rests, begins) = (start(0), start(1), start(2));
                    take(&pool, &runs.session).unwrap();
                    take(&pool, &rests.session).unwrap();
                    let end_ = settled(Outcome::Failed, 1);
                    finish(
                        &pool,
                        &rests.session,
                        end_,
                        Some(next("go on", Some("2999-01-01T00:00:00Z"))),
                    )
                    .unwrap();
                    let open = || -> i64 {
                        conn(&dir)
                            .query_row(
                                "SELECT count(*) FROM work_items WHERE lifecycle='open'",
                                [],
                                |r| r.get(0),
                            )
                            .unwrap()
                    };
                    assert_eq!(open(), 42);
                    // Something waits behind the turn that runs.
                    let waits = QueueInput {
                        attach: Vec::new(),
                        idempotency_key: "waits".into(),
                        session_id: runs.session.session_id,
                        content: "and then this".into(),
                        pass_env: Vec::new(),
                        origin: InputOrigin::LocalUser(sei_store::sqlite::local_user()),
                        attended: false,
                        steer: false,
                        turn: None,
                    };
                    block_on(pool.enqueue(&waits)).unwrap();
                    let queued = || block_on(pool.queue(runs.session.session_id.agent())).unwrap();
                    assert_eq!(queued()[0].status, QueueItemStatus::Pending);
                    change(&pool, "x", whole, Cancel).unwrap();
                    assert_eq!(open(), 26);
                    // Another write gets its turn, and nothing new starts in what is left.
                    create(&pool, draft(&pool, "meanwhile")).unwrap();
                    says(part(&pool, "new", middle, &[]), "being cancelled");
                    let last = why(send(&dir, &pool, parts[39], "39", &batch));
                    assert!(last.contains("being cancelled"), "{last}");
                    let go_on = || block_on(pool.cancel_task(whole)).unwrap();
                    assert_eq!(go_on().left, 10);
                    // What is still at work is not said to have stopped, nor is what it is a part of.
                    let left = go_on();
                    let its = (parts[0].to_string(), runs.session.session_id.agent());
                    assert_eq!((left.left, &left.running), (3, &vec![its]));
                    assert_eq!(go_on(), left);
                    assert_eq!(queued()[0].status, QueueItemStatus::Paused);
                    assert_eq!(closed(&pool, &runs), None);
                    assert_eq!(closed(&pool, &rests).as_deref(), Some("cancelled"));
                    assert_eq!(closed(&pool, &begins).as_deref(), Some("cancelled"));
                    // Its next step does not begin either.
                    let state =
                        finish(&pool, &runs.session, settled(Outcome::Cancelled, 1), None).unwrap();
                    assert_eq!(state.unwrap().outcome.as_deref(), Some("cancelled"));
                    // One level at a time, from the inside out.
                    assert_eq!([go_on().left, go_on().left, go_on().left], [2, 1, 0]);
                    assert_eq!(status(&pool, whole).1, "archived");
                    // Nobody is woken for what was given up.
                    assert!(wakes(&pool).is_empty());
                    change(&pool, "x", whole, Cancel).unwrap();
                    says(change(&pool, "y", whole, Cancel), "closed");
                }
            }

            fn budget(usd: Option<f64>, tokens: Option<u64>) -> Budget {
                Budget {
                    max_usd_per_task_estimated: usd.map(|usd| usd.try_into().unwrap()),
                    max_tokens_per_task: tokens,
                    ..Budget::default()
                }
            }

            fn limits(usd: Option<f64>, tokens: Option<u64>) -> WorkItemChange {
                Update {
                    uses: vec![],
                    not_uses: vec![],
                    share_results: None,
                    depends_on: Vec::new(),
                    not_depends_on: Vec::new(),
                    goal_id: None,
                    max_open: None,
                    max_drafts: None,
                    budget: Some(budget(usd, tokens)),
                }
            }

            /// End a turn that cost so much, if anybody said so.
            fn costs(pool: &StorePool, turn: &DelegatedSession, usd: Option<f64>) {
                let mut end = settled(Outcome::Succeeded, 100);
                end.usage = usd.map(|usd| Usage {
                    cost_microusd: Some((usd * 1e6) as u64),
                    ..end.usage.unwrap()
                });
                block_on(pool.finish_session(turn, end)).unwrap();
            }

            fn may(
                pool: &StorePool,
                turn: &DelegatedSession,
                plan: bool,
                day: f64,
            ) -> Option<Limit> {
                let day = Some(day.try_into().unwrap());
                block_on(pool.may_send(turn, plan, day))
                    .unwrap()
                    .map(|no| no.why)
            }

            fn seen(pool: &StorePool, id: WorkItemId) -> Option<BudgetView> {
                block_on(pool.work_items(Some(id)))
                    .unwrap()
                    .remove(0)
                    .budget
            }

            #[test]
            fn a_budget_counts_each_turn_once_for_its_task_and_its_goal_and_refuses_the_next() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                assert_eq!(seen(&pool, task), None);
                costs(&pool, &first.session, Some(1.0));
                // What was used before there was a limit counts too, but not for a Goal it comes to later.
                change(&pool, "a", task, limits(Some(1.5), None)).unwrap();
                let new = WorkItemDraft {
                    kind: WorkItemKind::Goal,
                    from_task: Some(task),
                    budget: Some(budget(Some(0.6), None)),
                    ..draft(&pool, "goal")
                };
                let whole = create(&pool, new).unwrap();
                let spent = |id| seen(&pool, id).unwrap().spent_microusd;
                assert_eq!((spent(task), spent(whole)), (Some(1_000_000), Some(0)));
                let second = run(&pool, &request(task, "two", None)).unwrap();
                assert_eq!(may(&pool, &second.session, false, 9.0), None);
                costs(&pool, &second.session, Some(0.5));
                let again = settled(Outcome::Succeeded, 100);
                assert!(block_on(pool.finish_session(&second.session, again)).is_err());
                assert_eq!(
                    (spent(task), spent(whole)),
                    (Some(1_500_000), Some(500_000))
                );
                let refused = |key: &str| run(&pool, &request(task, key, None)).unwrap_err();
                let no = refused("three");
                assert_eq!(no.code, ErrorCode::BudgetExceeded);
                assert!(
                    no.message
                        .contains("of the Task is used up: about $1.50 of $1.50")
                );
                // Nothing was written, so the same request goes through with a higher limit.
                change(&pool, "b", task, limits(Some(9.0), None)).unwrap();
                let third = run(&pool, &request(task, "three", None)).unwrap();
                costs(&pool, &third.session, Some(0.1));
                assert!(refused("four").message.contains("of the Goal"));
                change(&pool, "c", whole, limits(None, None)).unwrap();
                assert_eq!(seen(&pool, whole), None);
                // A turn that does not say what it cost used something: it is no zero.
                let fourth = run(&pool, &request(task, "four", None)).unwrap();
                costs(&pool, &fourth.session, None);
                let view = seen(&pool, task).unwrap();
                assert_eq!(
                    (view.spent_microusd, view.without_cost),
                    (Some(1_600_000), true)
                );
                assert!(view.without_tokens);
                assert_eq!(view.tokens, 300);
                // Tokens are counted for harnesses that report no cost. The other limit stays.
                change(&pool, "d", task, limits(None, Some(300))).unwrap();
                assert!(refused("five").message.contains("300 of 300 tokens"));
                assert_eq!(seen(&pool, task).unwrap().limit_microusd, Some(9_000_000));
                // Another host that takes over gets neither the use back, nor an answer to what
                // nobody saw the end of.
                let db = db(&dir);
                db.execute(
                    "INSERT INTO effect_receipts(id,operation_id,work_item_id,action,destination,request_sha256,payload_json,state,created_at,updated_at)
                     VALUES('eff_a','op',?,'email.send','a@example.com',?,'{}','unknown','now','now')",
                    (task.to_string(), "0".repeat(64)),
                )
                .unwrap();
                pool.take_over().unwrap();
                let settle = "UPDATE effect_receipts SET state='sent' WHERE state='unknown'";
                assert_eq!(db.execute(settle, []).unwrap(), 1);
                assert!(refused("six").message.contains("300 of 300 tokens"));
                assert_eq!(spent(task), Some(1_600_000));
            }

            #[test]
            fn what_a_task_used_before_it_joins_a_goal_stays_where_it_was() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                costs(&pool, &first.session, Some(1.0));
                let new = WorkItemDraft {
                    kind: WorkItemKind::Goal,
                    budget: Some(budget(Some(1.0), None)),
                    ..draft(&pool, "goal")
                };
                let goal = create(&pool, new).unwrap();
                let spent = |pool: &StorePool| seen(pool, goal).unwrap().spent_microusd;
                assert_eq!(spent(&pool), Some(0));
                let join = Update {
                    uses: vec![],
                    not_uses: vec![],
                    share_results: None,
                    depends_on: Vec::new(),
                    not_depends_on: Vec::new(),
                    goal_id: Some(goal),
                    max_open: None,
                    max_drafts: None,
                    budget: None,
                };
                change(&pool, "join", task, join).unwrap();
                assert_eq!(spent(&pool), Some(0));
                let two = run(&pool, &request(task, "two", None)).unwrap();
                costs(&pool, &two.session, Some(1.0));
                assert_eq!(spent(&pool), Some(1_000_000));
                let no = run(&pool, &request(task, "three", None)).unwrap_err();
                assert!(
                    no.message.contains("of the Goal is used up"),
                    "{}",
                    no.message
                );
            }

            #[test]
            fn a_limit_nobody_could_enforce_is_refused() {
                let (_dir, pool) = alone();
                let whole = create(&pool, draft(&pool, "whole")).unwrap();
                part(&pool, "part", whole, &[]).unwrap();
                says(
                    change(&pool, "a", whole, limits(Some(1.0), None)),
                    "split up",
                );
                let alone = create(&pool, draft(&pool, "alone")).unwrap();
                says(
                    change(&pool, "b", alone, limits(None, Some(u64::MAX))),
                    "no such limit",
                );
                let mut day = limits(None, None);
                if let Update {
                    share_results: None,
                    budget: Some(b),
                    ..
                } = &mut day
                {
                    b.max_usd_per_day = Some(1.0.try_into().unwrap());
                }
                says(change(&pool, "c", alone, day), "no such limit");
                // No budget at all is a budget of zero: nothing runs.
                change(&pool, "d", alone, limits(Some(0.0), None)).unwrap();
                let no = run(&pool, &request(alone, "r", Some("codex"))).unwrap_err();
                assert_eq!(no.code, ErrorCode::BudgetExceeded);
            }

            #[test]
            fn a_budget_that_was_used_up_meanwhile_holds_the_prompt_of_a_turn_that_waits() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                change(&pool, "a", task, limits(Some(0.0), None)).unwrap();
                assert_eq!(
                    may(&pool, &first.session, true, 9.0),
                    Some(Limit::OverBudget)
                );
                // Whoever lost the turn is told nothing about it.
                costs(&pool, &first.session, None);
                assert!(block_on(pool.may_send(&first.session, true, None)).is_err());
            }

            #[test]
            fn a_daily_limit_counts_what_is_paid_by_use_and_no_plan() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                assert_eq!(may(&pool, &first.session, true, 1.0), None);
                costs(&pool, &first.session, Some(5.0));
                let turn = |key| run(&pool, &request(task, key, None)).unwrap().session;
                let second = turn("two");
                assert_eq!(may(&pool, &second, false, 1.0), None);
                costs(&pool, &second, Some(1.0));
                let third = turn("three");
                assert_eq!(may(&pool, &third, false, 1.0), Some(Limit::OverBudget));
                assert_eq!(may(&pool, &third, false, 1.1), None);
                assert_eq!(may(&pool, &third, true, 1.0), None);
                // Yesterday's use is not today's.
                let db = db(&dir);
                db.execute_batch(
                    "UPDATE usage_attempts SET occurred_at='2020-01-01T00:00:00.000Z'",
                )
                .unwrap();
                assert_eq!(may(&pool, &third, false, 1.0), None);
            }

            #[test]
            fn two_silent_turns_in_a_row_hold_the_session_until_somebody_looked() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                let session = first.session.session_id;
                let held = || block_on(pool.circuit_open(session.agent())).unwrap();
                let ends = |turn: &DelegatedSession, cause| {
                    let mut end = settled(Outcome::Failed, 1);
                    end.cause = cause;
                    block_on(pool.finish_session(turn, end)).unwrap();
                };
                let turn = |key| run(&pool, &request(task, key, None)).unwrap().session;
                ends(&first.session, Some(Cause::TimedOut));
                assert!(!held());
                // Another end in between starts the count again.
                ends(&turn("two"), Some(Cause::RateLimited));
                ends(&turn("three"), Some(Cause::TimedOut));
                assert!(!held());
                let fourth = turn("four");
                assert_eq!(may(&pool, &fourth, false, 9.0), None);
                ends(&fourth, Some(Cause::TimedOut));
                assert!(held());
                let fifth = turn("five");
                assert_eq!(may(&pool, &fifth, false, 9.0), Some(Limit::CircuitOpen));
                // A prompt that was not sent tells nothing about the model.
                block_on(pool.finish_session(&fifth, settled(Outcome::NotRun, 0))).unwrap();
                assert!(held());
                block_on(pool.close_circuit(session.agent())).unwrap();
                assert!(!held());
                assert_eq!(may(&pool, &turn("six"), false, 9.0), None);
            }

            #[test]
            fn a_new_goal_takes_over_a_task_with_its_session() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                end(&pool, &first.session, Outcome::Succeeded, "t1");
                let new = WorkItemDraft {
                    kind: WorkItemKind::Goal,
                    from_task: Some(task),
                    ..draft(&pool, "from")
                };
                let one = create(&pool, new).unwrap();
                let next = run(&pool, &request(task, "two", None)).unwrap();
                assert_eq!(next.session.session_id, first.session.session_id);
                let view = block_on(pool.work_items(Some(task))).unwrap();
                assert_eq!(view[0].goal_id, Some(one.to_string()));
                end(&pool, &next.session, Outcome::Succeeded, "t1");
                let two = goal(&pool, "two", 5);
                // It goes to another one, where what its Session knows of the first does not belong.
                change(&pool, "again", task, towards(two)).unwrap();
                let view = block_on(pool.work_items(Some(task))).unwrap();
                assert_eq!(view[0].goal_id, Some(two.to_string()));
                let last = run(&pool, &request(task, "three", None)).unwrap();
                assert_ne!(last.session.session_id, first.session.session_id);
            }
        }

        /// Finished runs whose history leaves the database.
        mod archives {
            use super::*;
            use sei_store::{BranchStore, SearchIndex, TimelineStore};
            use sei_types::{
                id::AgentId,
                store::{
                    CutPoint, DiaryQuery, Forked, SearchHit, SessionFork, SessionRewind,
                    SliceReader,
                },
            };
            use std::{fs, path::PathBuf, time::Duration};

            /// Archive whatever may be, a stretch at a time.
            fn archive(pool: &StorePool) -> usize {
                let mut stretches = 0;
                while block_on(pool.archive_next(Duration::ZERO, Vec::new()))
                    .unwrap()
                    .is_some()
                {
                    stretches += 1;
                }
                stretches
            }

            fn texts_of(
                pool: &StorePool,
                reader: SliceReader,
                source: AgentId,
            ) -> Answer<Vec<String>> {
                let mut query = DiaryQuery {
                    source,
                    task: None,
                    subagent_key: None,
                    after_seq: None,
                    before_seq: None,
                    from_unix_seconds: None,
                    until_unix_seconds: None,
                    words: Vec::new(),
                };
                let mut all = Vec::new();
                loop {
                    let page = block_on(pool.diary_slice(reader, &query, 100.try_into().unwrap()))?;
                    query.before_seq = page.entries.last().map(|e| e.seq);
                    all.extend(page.entries.into_iter().map(|e| e.text));
                    if !page.more {
                        all.reverse();
                        return Ok(all);
                    }
                }
            }

            fn all(pool: &StorePool, source: AgentId) -> Vec<String> {
                texts_of(pool, SliceReader::Owner, source).unwrap()
            }

            fn count(db: &Connection, sql: &str) -> i64 {
                db.query_row(sql, [], |r| r.get(0)).unwrap()
            }

            fn status(db: &Connection, id: AgentId) -> String {
                db.query_row(
                    "SELECT status FROM agents WHERE id=?",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap()
            }

            /// The archives on disk, whether or not the database names them.
            fn files(space: &Path) -> Vec<PathBuf> {
                fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
                    for entry in fs::read_dir(dir).into_iter().flatten() {
                        let path = entry.unwrap().path();
                        if path.is_dir() {
                            walk(&path, found);
                        } else {
                            found.push(path);
                        }
                    }
                }
                let mut found = Vec::new();
                walk(&space.join("blobs/seals"), &mut found);
                found
            }

            /// Where the Session can be cut, by the words the kept part ends with.
            fn after(db: &Connection, session: AgentId, id: &str) -> i64 {
                db.query_row(
                    "SELECT seq FROM timeline_events WHERE id=? AND EXISTS(SELECT 1 FROM agents WHERE id=?)",
                    (id, session.to_string()),
                    |r| r.get(0),
                )
                .unwrap()
            }

            fn fork(
                pool: &StorePool,
                session_id: AgentId,
                key: &str,
                at_seq: i64,
            ) -> Answer<Forked> {
                let request = SessionFork {
                    idempotency_key: key.into(),
                    session_id: session_id.into(),
                    at_seq,
                    workspace_id: None,
                    code: None,
                    with_code: false,
                    running: Vec::new(),
                };
                block_on(pool.fork_session(&StoreCaller::Host, &request))
            }

            /// One finished run that said "one" and "two".
            fn finished(space: &Path) -> (StorePool, WorkItemId, RunStarted) {
                let (pool, task, first) = started(space);
                given(&pool, &first.session, true);
                say(
                    &pool,
                    &first.session,
                    vec![message(&first.session, E1, "one")],
                );
                say(
                    &pool,
                    &first.session,
                    vec![message(&first.session, E2, "two")],
                );
                end(&pool, &first.session, Outcome::Succeeded, "t1");
                (pool, task, first)
            }

            #[test]
            fn seal_moves_closed_delegated_session_out_of_hot_db() {
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, _, first) = finished(&space);
                let id = first.session.session_id.agent();
                let db = db(&dir);
                let mine = format!(
                    "SELECT count(*) FROM timeline_events e JOIN agents a ON a.head_segment_id=e.segment_id WHERE a.id='{id}'"
                );
                let digests = |db: &Connection, filter: &str| -> Vec<(String, String)> {
                    let sql = format!(
                        "SELECT id,content_sha256 FROM timeline_events {filter} ORDER BY stream_seq"
                    );
                    let mut query = db.prepare(&sql).unwrap();
                    let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?)));
                    rows.unwrap().map(Result::unwrap).collect()
                };
                let before = (
                    all(&pool, id),
                    digests(
                        &db,
                        &format!(
                            "WHERE segment_id=(SELECT head_segment_id FROM agents WHERE id='{id}')"
                        ),
                    ),
                );
                assert_eq!(before.0.last().unwrap(), "two");
                // Not before its time, nor while a harness still has it loaded.
                let next = |age, skip| block_on(pool.archive_next(age, skip)).unwrap();
                assert_eq!(next(Duration::from_secs(3600), Vec::new()), None);
                assert_eq!(next(Duration::ZERO, vec![id]), None);
                assert_eq!(status(&db, id), "idle");
                assert_eq!(next(Duration::ZERO, Vec::new()), Some(id));
                // The other Session belongs to no Task, so it stays where it is.
                assert_eq!(next(Duration::ZERO, Vec::new()), None);
                assert!(count(&db, "SELECT count(*) FROM timeline_events") > 0);
                assert_eq!(count(&db, &mine), 0);
                assert_eq!(count(&db, "SELECT count(*) FROM run_steps"), 0);
                assert_eq!(count(&db, "SELECT count(*) FROM runs"), 1);
                assert_eq!(status(&db, id), "archived");
                let threads = format!(
                    "SELECT count(*) FROM physical_sessions WHERE agent_id='{id}' AND status<>'expired'"
                );
                assert_eq!(count(&db, &threads), 0);
                let report: String = db
                    .query_row("SELECT final_report_md FROM session_seals", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert_eq!(report, "two");
                // It reads as it did, and the file alone holds the same events.
                assert_eq!(all(&pool, id), before.0);
                let [file] = &files(&space)[..] else {
                    panic!("one file");
                };
                let plain = dir.path().join("plain.db");
                fs::write(
                    &plain,
                    zstd::decode_all(fs::File::open(file).unwrap()).unwrap(),
                )
                .unwrap();
                assert_eq!(digests(&Connection::open(plain).unwrap(), ""), before.1);
                // What nobody archived cannot be deleted.
                let gone = db.execute("DELETE FROM timeline_events", []).unwrap_err();
                assert!(gone.to_string().contains("sealed"), "{gone}");
            }

            #[test]
            fn a_replay_is_the_same_once_archived_and_notices_what_was_changed_or_purged() {
                use sei_store::ReplayStore;
                use sei_types::trace::Verdict::*;
                let dir = tempfile::tempdir().unwrap();
                let (pool, _, first) = finished(&dir.path().join("space"));
                let id = first.session.session_id.agent();
                let replay = || block_on(pool.replay(id)).unwrap();
                let hot = replay();
                assert_eq!((hot.verdict, &hot.faults), (Same, &vec![]));
                let [turn] = &hot.turns[..] else {
                    panic!("one turn: {:?}", hot.turns);
                };
                assert_eq!(turn.outcome, Some(Outcome::Succeeded));
                let ran = Some(["completed".to_owned(), "completed".to_owned()]);
                assert_eq!(turn.run, ran);
                // The record of the run says something else than its history.
                let db = db(&dir);
                let record = |outcome: &str| {
                    db.execute("UPDATE runs SET outcome=?", [outcome]).unwrap();
                };
                record("failed");
                assert_eq!(replay().verdict, Different);
                record("completed");
                // Somebody wrote into the history, or took an event out.
                let guard = "SELECT group_concat(sql,';') FROM sqlite_schema WHERE type='trigger' AND tbl_name='timeline_events'";
                let guard: String = db.query_row(guard, [], |r| r.get(0)).unwrap();
                db.execute_batch("DROP TRIGGER trg_timeline_events_no_update")
                    .unwrap();
                let edit = |from: &str, to: &str| {
                    let sql = "UPDATE timeline_events SET payload_json=replace(payload_json,?,?) WHERE id=?";
                    assert_eq!(db.execute(sql, [from, to, E1]).unwrap(), 1);
                };
                edit("one", "uno");
                let seen = replay();
                assert_eq!((seen.verdict, seen.faults.len()), (Different, 1));
                edit("uno", "one");
                let moved = |by: &str| {
                    let sql = format!(
                        "UPDATE timeline_events SET stream_seq=stream_seq{by},batch_end_stream_seq=batch_end_stream_seq{by} WHERE id=?"
                    );
                    assert_eq!(db.execute(&sql, [E2]).unwrap(), 1);
                };
                moved("+100");
                let seen = replay();
                assert!(seen.gaps.iter().any(|gap| gap.why == "missing"), "{seen:?}");
                moved("-100");
                let guard = guard.split_inclusive("END;").next().unwrap();
                assert!(guard.contains("trg_timeline_events_no_update"), "{guard}");
                db.execute_batch(guard).unwrap();
                assert_eq!(replay(), hot);
                // What was purged is named, and everything around it still holds.
                let event = E1.parse().unwrap();
                erase_target(&pool, &dir, &[id], PurgeTarget::Event { agent: id, event });
                let left = replay();
                // The purge is an event of its own.
                assert_eq!((left.verdict, left.events), (Incomplete, hot.events + 1));
                let [gap] = &left.gaps[..] else {
                    panic!("one gap: {left:?}");
                };
                assert_eq!((gap.why.as_str(), gap.from), ("purged", gap.to));
                assert_eq!(archive(&pool), 1);
                assert_eq!(replay(), left);
            }

            fn input(turn: &DelegatedSession) -> QueueInput {
                QueueInput {
                    attach: Vec::new(),
                    idempotency_key: "q".into(),
                    session_id: turn.session_id,
                    content: "go on".into(),
                    pass_env: Vec::new(),
                    origin: InputOrigin::LocalUser(sei_store::sqlite::local_user()),
                    attended: false,
                    steer: false,
                    turn: None,
                }
            }

            #[test]
            fn an_archived_session_takes_no_prompt_and_no_late_answer() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, _, first) = finished(&dir.path().join("space"));
                let turn = &first.session;
                archive(&pool);
                let archived = |answer: Result<(), sei_types::error::SeiError>| {
                    let e = answer.unwrap_err();
                    assert_eq!(e.code, ErrorCode::Conflict, "{}", e.message);
                    assert!(e.message.contains("archived"), "{}", e.message);
                };
                archived(resume(&pool, turn, "codex", "go on").map(drop));
                archived(block_on(pool.enqueue(&input(turn))).map(drop));
                archived(
                    block_on(pool.choose(
                        &StoreCaller::Host,
                        "c",
                        turn.session_id.agent(),
                        &on("claude"),
                    ))
                    .map(drop),
                );
                // A process that comes back late can neither write nor end anything.
                let head = block_on(pool.stream_head(turn.session_id.agent())).unwrap();
                let late = vec![message(turn, E3, "late")];
                let late = block_on(pool.append_turn(turn.physical_session_id, head, late));
                late.unwrap_err();
                assert_eq!(status(&db(&dir), turn.session_id.agent()), "archived");
                assert_eq!(all(&pool, turn.session_id.agent()).last().unwrap(), "two");
            }

            #[test]
            fn what_may_still_go_on_is_not_archived() {
                // What stands in the way of the last four is settled again at the end.
                let blocks = [
                    ("asks", "INSERT INTO gates(id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
                       VALUES('gat_1',?,'question','owner','which?','{}','now')",
                     "UPDATE gates SET status='denied'"),
                    ("outside", "INSERT INTO effect_receipts(id,operation_id,request_sha256,action,destination,payload_json,state,agent_id,created_at,updated_at)
                       VALUES('eff_1','op',printf('%064d',0),'mail','x','{}','unknown',?,'now','now')",
                     "UPDATE effect_receipts SET state='sent'"),
                    ("purged", "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
                       VALUES('purge_outbox','x',?,'m','s','pending')",
                     "UPDATE rpc_idempotency_receipts SET state='completed' WHERE kind='purge_outbox'"),
                    ("copied", "UPDATE space_state SET transfer_state='frozen' WHERE ? IS NOT NULL",
                     "UPDATE space_state SET transfer_state='normal'"),
                ];
                let others = [
                    "runs", "rests", "unknown", "held", "forked", "waits", "note",
                ];
                for why in others.into_iter().chain(blocks.map(|(why, ..)| why)) {
                    let dir = tempfile::tempdir().unwrap();
                    let space = dir.path().join("space");
                    let (pool, task, first) = started(&space);
                    let turn = &first.session;
                    given(&pool, turn, true);
                    let mut said = message(turn, E1, "one");
                    if why == "note" {
                        said = context(E1, "rule", "live", "keep the API");
                    }
                    say(&pool, turn, vec![said]);
                    let outcome = match why {
                        "unknown" => Outcome::Unknown,
                        _ => Outcome::Succeeded,
                    };
                    if why == "rests" {
                        let later = Some(next("go on", Some("2999-01-01T00:00:00Z")));
                        finish(&pool, turn, settled(Outcome::Failed, 1), later).unwrap();
                    } else if why != "runs" {
                        end(&pool, turn, outcome, "t1");
                    }
                    let db = db(&dir);
                    match why {
                        "held" => {
                            db.execute(
                                "UPDATE work_items SET held_by_member_id='owner' WHERE id=?",
                                [task.to_string()],
                            )
                            .unwrap();
                        }
                        "forked" => {
                            let at = after(&db, turn.session_id.agent(), E1);
                            fork(&pool, turn.session_id.agent(), "f", at).unwrap();
                        }
                        "waits" => {
                            block_on(pool.enqueue(&input(turn))).unwrap();
                        }
                        _ => {}
                    }
                    let block = blocks.iter().find(|block| block.0 == why);
                    if let Some((_, block, _)) = block {
                        let made = db.execute(block, [turn.session_id.agent().to_string()]);
                        assert_eq!(made.unwrap(), 1, "{why}");
                    }
                    assert_eq!(archive(&pool), 0, "{why}");
                    if let Some((_, _, settle)) = block {
                        db.execute(settle, []).unwrap();
                        assert_eq!(archive(&pool), 1, "{why}");
                    }
                }
            }

            /// Do something else while `work` waits to write, after it has read what it needs.
            fn meanwhile<T: Send>(
                db: &Connection,
                ready: impl Fn() -> bool,
                change: &str,
                work: impl FnOnce() -> T + Send,
            ) -> T {
                db.execute_batch("BEGIN IMMEDIATE").unwrap();
                std::thread::scope(|scope| {
                    let working = scope.spawn(work);
                    while !ready() && !working.is_finished() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    db.execute_batch(change).unwrap();
                    db.execute_batch("COMMIT").unwrap();
                    working.join().unwrap()
                })
            }

            #[test]
            fn what_changes_while_it_is_packed_stays_in_the_database() {
                let purged = format!(
                    "UPDATE timeline_events SET codec=254,payload_json='{{}}' WHERE id='{E1}'"
                );
                for change in ["UPDATE work_items SET held_by_member_id='owner'", &purged] {
                    let dir = tempfile::tempdir().unwrap();
                    let space = dir.path().join("space");
                    let (pool, _, first) = finished(&space);
                    let db = db(&dir);
                    let rows = count(&db, "SELECT count(*) FROM timeline_events");
                    // Its file is there, so what goes into it was read before the change.
                    let answer = meanwhile(
                        &db,
                        || !files(&space).is_empty(),
                        change,
                        || block_on(pool.archive_next(Duration::ZERO, Vec::new())),
                    );
                    assert_eq!(answer.unwrap_err().code, ErrorCode::Conflict, "{change}");
                    assert_eq!(status(&db, first.session.session_id.agent()), "idle");
                    assert_eq!(count(&db, "SELECT count(*) FROM timeline_events"), rows);
                    assert!(files(&space).is_empty(), "{change}");
                }
            }

            #[test]
            fn one_that_cannot_be_archived_does_not_keep_the_others() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, _, first) = finished(&dir.path().join("space"));
                let task = create(&pool, draft(&pool, "other")).unwrap();
                let second = RunRequest {
                    workspace_id: first.session.workspace_id,
                    ..request(task, "other", Some("codex"))
                };
                let second = run(&pool, &second).unwrap();
                given(&pool, &second.session, true);
                end(&pool, &second.session, Outcome::Succeeded, "t2");
                let first = first.session.session_id.agent();
                let db = db(&dir);
                db.execute_batch(&format!(
                    "CREATE TRIGGER bad AFTER INSERT ON session_seals WHEN NEW.agent_id='{first}' BEGIN
                       UPDATE timeline_events SET codec=254,payload_json='{{}}' WHERE id='{E1}'; END;
                     UPDATE agents SET updated_at='2000-01-01T00:00:00Z' WHERE id='{first}';"
                ))
                .unwrap();
                let next = || block_on(pool.archive_next(Duration::ZERO, Vec::new()));
                assert_eq!(
                    next().unwrap(),
                    Some(second.session.session_id).map(|s| s.agent())
                );
                next().unwrap_err();
                assert_eq!(status(&db, first), "idle");
                assert_eq!(all(&pool, first).last().unwrap(), "two");
            }

            #[test]
            fn what_could_not_be_read_back_stays_in_the_database() {
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, _, first) = finished(&space);
                let db = db(&dir);
                // A step whose end is not there.
                let id = first.session.session_id.agent();
                db.execute_batch(&format!(
                    "DROP TRIGGER trg_timeline_events_no_update;
                     UPDATE timeline_events SET batch_end_stream_seq=99 WHERE stream_seq=
                       (SELECT max(stream_seq) FROM timeline_events WHERE agent_id='{id}') AND agent_id='{id}';"
                ))
                .unwrap();
                block_on(pool.archive_next(Duration::ZERO, Vec::new())).unwrap_err();
                assert_eq!(status(&db, id), "idle");
                assert!(files(&space).is_empty());
            }

            #[test]
            fn an_input_that_was_archived_with_its_answer_holds_nothing_up() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = finished(&dir.path().join("space"));
                let item = block_on(pool.enqueue(&input(&first.session))).unwrap();
                let (turn, _) = block_on(pool.dispatch(item.queue_item_id))
                    .unwrap()
                    .unwrap();
                given(&pool, &turn, true);
                say(&pool, &turn, vec![message(&turn, E3, "three")]);
                end(&pool, &turn, Outcome::Succeeded, "t1");
                assert_eq!(archive(&pool), 1);
                let again = run(&pool, &request(task, "again", None)).unwrap();
                given(&pool, &again.session, true);
                end(&pool, &again.session, Outcome::Succeeded, "t2");
                assert_eq!(archive(&pool), 1);
            }

            #[test]
            fn nothing_is_added_after_history_a_newer_sei_wrote() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, _) = finished(&dir.path().join("space"));
                archive(&pool);
                let turn = run(&pool, &request(task, "again", None)).unwrap().session;
                given(&pool, &turn, true);
                db(&dir)
                    .execute_batch(
                        "DROP TRIGGER trg_session_seals_no_update;
                         UPDATE session_seals SET max_schema_version=99;",
                    )
                    .unwrap();
                let head = block_on(pool.stream_head(turn.session_id.agent())).unwrap();
                let more = vec![message(&turn, E3, "three")];
                let more = block_on(pool.append_turn(turn.physical_session_id, head, more));
                assert_eq!(more.unwrap_err().code, ErrorCode::SchemaReadOnly);
            }

            #[test]
            fn an_older_sei_gets_the_space_back_only_if_it_can_read_all_that_was_written() {
                use sei_store::sqlite::DATABASE_VERSION as FORMAT;
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, task, _) = finished(&space);
                archive(&pool);
                let again = run(&pool, &request(task, "again", None)).unwrap();
                given(&pool, &again.session, true);
                let events = sei_types::schema::SUPPORTED_MAX_SCHEMA_VERSION;
                let fits = |database| StorePool::fits(&space, database, events).unwrap();
                assert!(fits(FORMAT));
                assert!(!fits(FORMAT - 1));
                // Written, but still beside the database.
                let writes = db(&dir);
                writes
                    .execute_batch(
                        "PRAGMA wal_autocheckpoint=0; DROP TRIGGER trg_timeline_events_no_update;
                         DROP TRIGGER trg_session_seals_no_update;",
                    )
                    .unwrap();
                for (table, column) in [
                    ("timeline_events", "schema_version"),
                    ("session_seals", "max_schema_version"),
                ] {
                    let set = |to| {
                        let sql = format!("UPDATE {table} SET {column}={to}");
                        assert!(writes.execute(&sql, []).unwrap() > 0);
                    };
                    set(events + 1);
                    assert!(!fits(FORMAT), "{table}");
                    set(events);
                    assert!(fits(FORMAT), "{table}");
                }
                // An older one would make an empty one in its place.
                drop((writes, pool));
                std::fs::write(space.join("sei.db"), "").unwrap();
                assert!(!fits(FORMAT));
                std::fs::remove_file(space.join("sei.db")).unwrap();
                assert!(!fits(FORMAT));
            }

            #[test]
            fn a_failed_run_is_not_retried_once_its_history_is_archived() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = started(&dir.path().join("space"));
                given(&pool, &first.session, true);
                end(&pool, &first.session, Outcome::Failed, "t1");
                assert_eq!(archive(&pool), 1);
                let retry = RunRequest {
                    retry: Some(first.run_id.clone()),
                    ..request(task, "retry", None)
                };
                let refused = run(&pool, &retry).unwrap_err();
                assert!(refused.message.contains("archived"), "{}", refused.message);
                assert_eq!(
                    status(&db(&dir), first.session.session_id.agent()),
                    "archived"
                );
            }

            #[test]
            fn a_fork_does_not_outrun_a_purge_of_what_it_would_read() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, first) = finished(&dir.path().join("space"));
                archive(&pool);
                let turn = run(&pool, &request(task, "again", None)).unwrap().session;
                given(&pool, &turn, true);
                say(&pool, &turn, vec![message(&turn, E3, "three")]);
                end(&pool, &turn, Outcome::Succeeded, "t2");
                let (db, id) = (db(&dir), first.session.session_id.agent());
                let three = after(&db, id, E3);
                let before = count(&db, "SELECT count(*) FROM segments");
                let begun = std::time::Instant::now();
                let answer = meanwhile(
                    &db,
                    || begun.elapsed() > Duration::from_millis(300),
                    "UPDATE session_seals SET purged_at='now',title='',final_report_md=NULL",
                    || fork(&pool, id, "f", three),
                );
                answer.unwrap_err();
                assert_eq!(count(&db, "SELECT count(*) FROM segments"), before);
            }

            #[test]
            fn a_new_thread_is_not_told_of_archived_history_from_before_a_reset() {
                let dir = tempfile::tempdir().unwrap();
                let (pool, task, _) = finished(&dir.path().join("space"));
                archive(&pool);
                db(&dir)
                    .execute(
                        "UPDATE work_items SET context_reset_seq=(SELECT last_seq FROM session_seals)",
                        [],
                    )
                    .unwrap();
                let again = run(&pool, &request(task, "again", None)).unwrap();
                let told = texts(&given(&pool, &again.session, true)).join("\n");
                assert!(!told.contains("archived"), "{told}");
            }

            #[test]
            fn a_new_run_goes_on_after_archived_history_and_can_be_archived_again() {
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, task, first) = finished(&space);
                let id = first.session.session_id.agent();
                assert_eq!(archive(&pool), 1);
                let again = run(&pool, &request(task, "again", None)).unwrap();
                let turn = &again.session;
                assert_eq!(
                    (turn.session_id, &turn.resume_native_session_id),
                    (id.into(), &None)
                );
                // The new thread gets the last report and where to look, not the old text.
                let told = given(&pool, turn, true);
                let told = texts(&told).join("\n");
                assert!(told.contains("archived") && told.contains("two"), "{told}");
                assert!(!told.contains("one"), "{told}");
                let me = SliceReader::Turn(turn.physical_session_id);
                assert!(texts_of(&pool, me, id).unwrap().contains(&"one".into()));
                say(&pool, turn, vec![message(turn, E3, "three")]);
                end(&pool, turn, Outcome::Succeeded, "t2");
                let before = all(&pool, id);
                assert_eq!(before.last().unwrap(), "three");
                // A daemon that starts in between finds nothing to repair.
                drop(pool);
                let pool = StorePool::open(&space).unwrap();
                assert_eq!(archive(&pool), 1);
                assert_eq!(all(&pool, id), before);
                assert_eq!(files(&space).len(), 2);
            }

            #[test]
            fn a_long_history_is_archived_in_stretches_that_read_as_one() {
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, _, first) = started(&space);
                given(&pool, &first.session, true);
                long(&pool, &first.session, 4500);
                end(&pool, &first.session, Outcome::Succeeded, "t1");
                let id = first.session.session_id.agent();
                let before = all(&pool, id);
                assert_eq!(archive(&pool), 3);
                assert_eq!(all(&pool, id), before);
            }

            /// Many short messages, 250 in one write.
            fn long(pool: &StorePool, turn: &DelegatedSession, events: u32) {
                for start in (0..events).step_by(250) {
                    let batch = (start..start + 250)
                        .map(|n| {
                            let id = format!("evt_01KD0000000000000001{n:06}");
                            message(turn, &id, &format!("line {n}"))
                        })
                        .collect();
                    say(pool, turn, batch);
                }
            }

            #[test]
            fn a_fork_spans_archived_and_live_history_only_while_all_of_it_can_be_read() {
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, task, first) = finished(&space);
                let id = first.session.session_id.agent();
                let db = db(&dir);
                let (one, two) = (after(&db, id, E1), after(&db, id, E2));
                archive(&pool);
                let again = run(&pool, &request(task, "again", None)).unwrap();
                given(&pool, &again.session, true);
                say(
                    &pool,
                    &again.session,
                    vec![message(&again.session, E3, "three")],
                );
                end(&pool, &again.session, Outcome::Succeeded, "t2");
                let three = after(&db, id, E3);
                let ends = |fork: Forked, with: &str| {
                    let told = all(&pool, fork.session_id.agent());
                    assert_eq!(told.last().unwrap(), with, "{told:?}");
                    assert!(told.contains(&"one".into()));
                    fork.session_id
                };
                let short = ends(fork(&pool, id, "old", one).unwrap(), "one");
                let whole = ends(fork(&pool, id, "new", three).unwrap(), "three");
                // A fork of the fork still reads through to the archive.
                let nested = ends(fork(&pool, whole.agent(), "nested", two).unwrap(), "two");
                assert_eq!(all(&pool, nested.agent()).last().unwrap(), "two");
                // The Session itself cannot go back: its history is no longer all here.
                let cut = block_on(pool.preview_cut(id, CutPoint::At(three))).unwrap();
                for point in [one, three] {
                    let back = SessionRewind {
                        idempotency_key: format!("back {point}"),
                        session_id: id.into(),
                        point: CutPoint::At(point),
                        path_version: cut.path_version,
                        last_seq: cut.last_seq,
                        chat: true,
                        code: None,
                        with_code: false,
                    };
                    let e = block_on(pool.rewind_session(&StoreCaller::Host, &back)).unwrap_err();
                    assert!(e.message.contains("archived"), "{}", e.message);
                }
                // Damaged, then missing, then purged: a cut in the live part is refused as well.
                let file = files(&space).remove(0);
                let good = fs::read(&file).unwrap();
                let mut bad = good.clone();
                bad[good.len() / 2] ^= 1;
                fs::write(&file, bad).unwrap();
                fork(&pool, id, "damaged", three).unwrap_err();
                fs::remove_file(&file).unwrap();
                fork(&pool, id, "missing", three).unwrap_err();
                crate::put_file(&file, good);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
                }
                let last = fork(&pool, id, "whole", three).unwrap().session_id;
                // Everybody who can read the archive is part of the purge.
                let readers =
                    [id.into(), short, whole, nested, last].map(sei_types::id::SessionId::agent);
                let seal_id: String = db
                    .query_row("SELECT seal_id FROM session_seals", [], |r| r.get(0))
                    .unwrap();
                erase_target(&pool, &dir, &readers, PurgeTarget::Seal { seal_id });
                fork(&pool, id, "purged", three).unwrap_err();
                assert!(!files(&space).contains(&file));
                // The same request still names the Session it made.
                fork(&pool, id, "whole", three).unwrap();
            }

            #[test]
            fn sealed_session_reads_and_purges() {
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, task, first) = finished(&space);
                let id = first.session.session_id.agent();
                let index = sei_store::sqlite::SearchDb::open(&pool, "UTC").unwrap();
                let hits = |index: &sei_store::sqlite::SearchDb, word: &str| {
                    block_on(index.flush()).unwrap();
                    block_on(index.search(id, word, 9.try_into().unwrap())).unwrap()
                };
                assert!(matches!(hits(&index, "two")[..], [SearchHit::Event(_)]));
                let one = after(&db(&dir), id, E1);
                archive(&pool);
                // Its last report and title are still found, and lead to the archive.
                assert!(matches!(hits(&index, "two")[..], [SearchHit::Seal(_)]));
                assert!(hits(&index, "one").is_empty());
                let words = Connection::open(space.join("search.db")).unwrap();
                let left =
                    format!("SELECT count(*) FROM diary_fts WHERE rowid>0 AND agent_id='{id}'");
                assert_eq!(count(&words, &left), 0);
                drop(words);
                let anywhere = |agent: Option<AgentId>, word: &str| {
                    let search = sei_types::store::DiarySearch {
                        query: word.into(),
                        agent,
                        from: None,
                        to: None,
                        limit: 9,
                    };
                    block_on(index.search_all(&search)).unwrap()
                };
                assert_eq!(
                    anywhere(None, "two")[0].session_id,
                    sei_types::id::SessionId::from(id)
                );
                assert_eq!(anywhere(Some(id), "two"), anywhere(None, "two"));
                // The report is younger than the point where this fork left.
                let early = fork(&pool, id, "early", one).unwrap().session_id;
                let by_early = index.search(early.agent(), "two", 9.try_into().unwrap());
                assert!(block_on(by_early).unwrap().is_empty());
                assert!(anywhere(Some(early.agent()), "two").is_empty());
                drop(index);
                for name in ["search.db", "search.db-wal", "search.db-shm"] {
                    let _ = fs::remove_file(space.join(name));
                }
                let index = sei_store::sqlite::SearchDb::open(&pool, "UTC").unwrap();
                let [SearchHit::Seal(seal_id)] = &hits(&index, "two")[..] else {
                    panic!("built again from what is left");
                };
                let target = PurgeTarget::Seal {
                    seal_id: seal_id.clone(),
                };
                erase_target(&pool, &dir, &[id, early.agent()], target);
                assert!(files(&space).is_empty());
                assert!(hits(&index, "two").is_empty());
                assert!(all(&pool, id).is_empty());
                let e = block_on(pool.diary_event(SliceReader::Owner, id, E2.parse().unwrap()));
                assert!(e.unwrap_err().message.contains("purged"));
                // The Task goes on in the same Session, and is not told what was purged.
                let again = run(&pool, &request(task, "again", None)).unwrap();
                assert_eq!(again.session.session_id, id.into());
                let turn = &again.session;
                let told = given(&pool, turn, true);
                let told = texts(&told).join("\n");
                assert!(
                    !told.contains("two") && !told.contains("archived"),
                    "{told}"
                );
                // What came after the purge reads on its own, and says that it is not all.
                say(&pool, turn, vec![message(turn, E3, "three")]);
                for reader in [
                    SliceReader::Owner,
                    SliceReader::Turn(turn.physical_session_id),
                ] {
                    let query = DiaryQuery {
                        source: id,
                        task: None,
                        subagent_key: None,
                        after_seq: None,
                        before_seq: None,
                        from_unix_seconds: None,
                        until_unix_seconds: None,
                        words: Vec::new(),
                    };
                    let page = block_on(pool.diary_slice(reader, &query, 100.try_into().unwrap()));
                    let page = page.unwrap();
                    assert!(page.purged && !page.more);
                    assert_eq!(page.entries[0].text, "three");
                }
                let path = block_on(pool.segments(id)).unwrap();
                let [rest] = &path[..] else {
                    panic!("one stretch after the gap: {path:?}");
                };
                assert!(rest.bounds.after_stream_seq > 0);
                let read = block_on(pool.read_page(id, rest, 0, 256.try_into().unwrap()));
                let first = u64::try_from(read.unwrap().len()).unwrap();
                assert_eq!(
                    first,
                    rest.bounds.through_stream_seq - rest.bounds.after_stream_seq
                );
            }

            /// Copy a Space nobody has open.
            fn copy(from: &Path, to: &Path) {
                sei_os::fs::home(to).unwrap();
                for entry in fs::read_dir(from).unwrap() {
                    let entry = entry.unwrap();
                    let to = to.join(entry.file_name());
                    if entry.path().is_dir() {
                        copy(&entry.path(), &to);
                    } else {
                        crate::put_file(&to, fs::read(entry.path()).unwrap());
                    }
                }
            }

            #[test]
            fn seal_crash_never_loses_rows() {
                let dir = tempfile::tempdir().unwrap();
                let (hot, cold) = (dir.path().join("space"), dir.path().join("cold"));
                let (pool, _, first) = finished(&hot);
                let id = first.session.session_id.agent();
                let before = all(&pool, id);
                drop(pool);
                copy(&hot, &cold);
                let pool = StorePool::open(&cold).unwrap();
                assert_eq!(archive(&pool), 1);
                drop(pool);
                let file = files(&cold).remove(0);
                let named = |space: &Path| space.join(file.strip_prefix(&cold).unwrap());
                let bytes = fs::read(&file).unwrap();
                // What a crash can leave: a torn file, a whole one, one with its name, and one
                // the database already names.
                for at in ["torn", "written", "named", "committed"] {
                    let space = dir.path().join(at);
                    copy(if at == "committed" { &cold } else { &hot }, &space);
                    let staged = space.join("blobs/seals/next");
                    sei_os::fs::folder(&space.join("blobs")).unwrap();
                    copy(&cold.join("blobs/seals"), &space.join("blobs/seals"));
                    if !matches!(at, "named" | "committed") {
                        fs::remove_file(named(&space)).unwrap();
                    }
                    let left = if at == "torn" {
                        bytes.len() / 2
                    } else {
                        bytes.len()
                    };
                    crate::put_file(&staged, &bytes[..left]);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    let pool = StorePool::open(&space).unwrap();
                    assert!(!staged.exists(), "{at}");
                    let kept = usize::from(at == "committed");
                    assert_eq!(files(&space).len(), kept, "{at}");
                    assert_eq!(all(&pool, id), before, "{at}");
                    assert_eq!(archive(&pool), 1 - kept, "{at}");
                    assert_eq!(all(&pool, id), before, "{at}");
                }
            }

            /// Every event's ID and digest, page by page.
            #[cfg(unix)]
            fn pages(pool: &StorePool, id: AgentId) -> Vec<(String, String)> {
                let mut all = Vec::new();
                for part in block_on(pool.segments(id)).unwrap() {
                    let mut from = 0;
                    loop {
                        let limit = 256.try_into().unwrap();
                        let page = block_on(pool.read_page(id, &part, from, limit)).unwrap();
                        let Some(last) = page.last() else { break };
                        from = json!(last)["stream_seq"].as_u64().unwrap();
                        all.extend(page.iter().map(|event| {
                            let event = json!(event);
                            let of = |name: &str| event[name].to_string();
                            (of("id"), of("content_sha256"))
                        }));
                    }
                }
                all
            }

            /// Kill a process again and again while it archives.
            #[test]
            #[cfg(unix)]
            fn killed_while_it_archives_a_space_keeps_every_event() {
                const SPACE: &str = "SEI_TEST_ARCHIVE";
                const NAME: &str =
                    "handover::runs::archives::killed_while_it_archives_a_space_keeps_every_event";
                if let Some(space) = std::env::var_os(SPACE) {
                    archive(&StorePool::open(Path::new(&space)).unwrap());
                    return;
                }
                let dir = tempfile::tempdir().unwrap();
                let space = dir.path().join("space");
                let (pool, _, first) = started(&space);
                given(&pool, &first.session, true);
                long(&pool, &first.session, 9000);
                end(&pool, &first.session, Outcome::Succeeded, "t1");
                let id = first.session.session_id.agent();
                let before = pages(&pool, id);
                drop(pool);
                let mut partly = 0;
                for wait in 0.. {
                    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                        .args(["--exact", NAME])
                        .env(SPACE, &space)
                        .stdout(std::process::Stdio::null())
                        .spawn()
                        .unwrap();
                    std::thread::sleep(Duration::from_millis(20 + 7 * wait));
                    let done = child.try_wait().unwrap();
                    child.kill().unwrap();
                    child.wait().unwrap();
                    let pool = StorePool::open(&space).unwrap();
                    let seals = count(&db(&dir), "SELECT count(*) FROM session_seals");
                    assert_eq!(files(&space).len() as i64, seals);
                    if seals > 0 && done.is_none() {
                        partly += 1;
                        assert_eq!(pages(&pool, id), before);
                    }
                    if done.is_some_and(|status| status.success()) {
                        break;
                    }
                    assert!(wait < 400, "never finished");
                }
                let pool = StorePool::open(&space).unwrap();
                assert_eq!(archive(&pool), 0);
                assert_eq!(pages(&pool, id), before);
                assert!(partly > 0, "every kill came too early");
            }

            mod whole {
                use super::*;
                use sei_store::PurgeStore;
                use sei_types::store::{PurgeReceipt, PurgeRequest, PurgeReview, PurgeScope};

                fn me() -> StoreCaller {
                    StoreCaller::Local {
                        uid: sei_store::sqlite::local_user(),
                    }
                }

                fn look(pool: &StorePool, session: AgentId, shared: bool) -> Answer<PurgeReview> {
                    let target = PurgeTarget::Session { session, shared };
                    block_on(pool.purge_preview(&me(), &target))
                }

                /// Purge what was looked at, with a permission for just that.
                fn purge(
                    pool: &StorePool,
                    session: AgentId,
                    shared: bool,
                    review: &PurgeReview,
                ) -> Answer<PurgeReceipt> {
                    let target = PurgeTarget::Session { session, shared };
                    let digest = &review.scope_sha256;
                    let grant = block_on(pool.allow_purge(&me(), &target, digest, false))?;
                    let request = PurgeRequest {
                        target,
                        idempotency_key: grant.id.clone(),
                        confirmed_scope_sha256: digest.clone(),
                        grant: Some(grant.id),
                        vendor_copies: false,
                    };
                    let done = block_on(pool.purge(&me(), &request))?;
                    while !block_on(pool.collect_purges()).unwrap() {}
                    // An answer that got lost is found again.
                    assert_eq!(block_on(pool.purge(&me(), &request))?, done);
                    Ok(done)
                }

                /// Whether any file of the Space has this text in it.
                fn holds(dir: &Path, word: &str) -> bool {
                    fs::read_dir(dir).unwrap().any(|entry| {
                        let path = entry.unwrap().path();
                        if path.is_dir() {
                            return holds(&path, word);
                        }
                        // One holds numbers of pages and the other nothing, and Windows lets nobody
                        // read what is locked.
                        if path
                            .extension()
                            .is_some_and(|e| e == "db-shm" || e == "lock")
                        {
                            return false;
                        }
                        let bytes = fs::read(&path).unwrap();
                        let bytes = match path.extension().is_some_and(|e| e == "zst") {
                            true => zstd::decode_all(&bytes[..]).unwrap(),
                            false => bytes,
                        };
                        bytes.windows(word.len()).any(|at| at == word.as_bytes())
                    })
                }

                fn last(db: &Connection, id: AgentId) -> String {
                    let sql = "SELECT payload_json->>'$.text' FROM agent_events WHERE agent_id=? ORDER BY seq DESC LIMIT 1";
                    db.query_row(sql, [id.to_string()], |r| r.get(0)).unwrap()
                }

                /// "SHARED" up to E1, and "SECRET" after it.
                fn spoken(space: &Path) -> (StorePool, WorkItemId, RunStarted) {
                    let (pool, task, first) = started(space);
                    let turn = &first.session;
                    given(&pool, turn, true);
                    say(&pool, turn, vec![message(turn, E1, "SHARED one")]);
                    say(&pool, turn, vec![message(turn, E2, "SECRET two")]);
                    end(&pool, turn, Outcome::Succeeded, "t1");
                    (pool, task, first)
                }

                #[test]
                fn its_code_snapshots_go_with_it_but_no_file_that_something_still_needs() {
                    use sei_store::{BlobStore, CheckpointStore};
                    use std::time::{Duration, SystemTime};
                    const DAY: Duration = Duration::from_secs(24 * 3600);
                    let dir = tempfile::tempdir().unwrap();
                    let space = dir.path().join("space");
                    let (pool, _, first) = started(&space);
                    let (turn, db, id) =
                        (&first.session, db(&dir), first.session.session_id.agent());
                    let object = |name: &str| {
                        space.join(format!("blobs/{}/{}/{name}", &name[..2], &name[2..4]))
                    };
                    let put = |text: &str| -> String {
                        let digest = block_on(pool.put(text.as_bytes())).unwrap();
                        digest.iter().map(|b| format!("{b:02x}")).collect()
                    };
                    let snap = |refs: serde_json::Value| {
                        let new = sei_types::store::NewCheckpoint {
                            id: format!("cpk_{}", ulid::Ulid::generate()).parse().unwrap(),
                            workspace_id: turn.workspace_id.unwrap(),
                            agent_id: id,
                            turn_id: None,
                            kind: sei_types::schema::CheckpointKind::TurnEnd,
                            refs_json: refs,
                        };
                        block_on(pool.record_checkpoint(new)).unwrap().id
                    };
                    let folder = |files: &[&String]| {
                        let list = put(&json!(files).to_string());
                        (
                            snap(json!({ "kind": "fs_cas", "manifest_blob": &list })),
                            list,
                        )
                    };
                    let (early, both, late) = (put("early"), put("both"), put("late"));
                    given(&pool, turn, true);
                    say(&pool, turn, vec![message(turn, E1, "SHARED one")]);
                    let (kept, kept_list) = folder(&[&early, &both]);
                    say(&pool, turn, vec![message(turn, E2, "SECRET two")]);
                    let (gone, gone_list) = folder(&[&both, &late]);
                    let git = snap(json!({ "kind": "git", "repos": [] }));
                    end(&pool, turn, Outcome::Succeeded, "t1");
                    let reader = fork(&pool, id, "early", after(&db, id, E1)).unwrap();

                    // A package takes along the files that only a snapshot's list names.
                    let lost = put("never recorded");
                    let packed = pool.objects().unwrap();
                    for (name, there) in [(&early, true), (&late, true), (&lost, false)] {
                        assert_eq!(packed.iter().any(|path| path.ends_with(name)), there);
                    }
                    // Only what nothing names is swept, and not before its time.
                    let named = [&early, &both, &late, &kept_list, &gone_list];
                    assert_eq!(pool.sweep_objects(DAY).unwrap(), 0);
                    let half = object(&lost).with_file_name(".tmpAbC");
                    fs::write(&half, "half").unwrap();
                    assert_eq!(pool.sweep_objects(DAY).unwrap(), 0);
                    assert!(half.exists(), "somebody may still be writing it");
                    let archive = space.join("blobs/seals").join(&lost[..2]).join(&lost);
                    fs::create_dir_all(archive.parent().unwrap()).unwrap();
                    fs::write(&archive, "archive").unwrap();
                    let age = |path: &Path| {
                        let file = fs::File::options().write(true).open(path).unwrap();
                        file.set_modified(SystemTime::now() - 2 * DAY).unwrap();
                    };
                    for name in named {
                        age(&object(name));
                    }
                    for path in [&object(&lost), &half, &archive] {
                        age(path);
                    }
                    pool.freeze(true).unwrap();
                    assert_eq!(pool.sweep_objects(DAY).unwrap(), 0);
                    pool.freeze(false).unwrap();
                    // Whoever stores it again claims it.
                    put("never recorded");
                    assert_eq!(pool.sweep_objects(DAY).unwrap(), 0);
                    age(&object(&lost));
                    assert_eq!(pool.sweep_objects(DAY).unwrap(), 1);
                    assert!(!object(&lost).exists() && !half.exists() && archive.exists());
                    assert!(named.iter().all(|name| object(name).exists()));
                    // Whatever text names it keeps it, wherever that is.
                    let other = put("named elsewhere");
                    age(&object(&other));
                    let titled = "UPDATE agents SET title=? WHERE id=?";
                    db.execute(titled, [&other, &id.to_string()]).unwrap();
                    assert_eq!(pool.sweep_objects(DAY).unwrap(), 0);

                    let review = look(&pool, id, false).unwrap();
                    assert_eq!(review.snapshots, 2);
                    let target = PurgeTarget::Session {
                        session: id,
                        shared: false,
                    };
                    let digest = &review.scope_sha256;
                    let grant = block_on(pool.allow_purge(&me(), &target, digest, false)).unwrap();
                    let request = PurgeRequest {
                        target,
                        idempotency_key: grant.id.clone(),
                        confirmed_scope_sha256: digest.clone(),
                        grant: Some(grant.id),
                        vendor_copies: false,
                    };
                    block_on(pool.purge(&me(), &request)).unwrap();
                    let listed = || -> Vec<_> {
                        let all = block_on(pool.checkpoints(turn.workspace_id.unwrap())).unwrap();
                        all.into_iter().map(|c| c.id).collect()
                    };
                    assert_eq!(listed(), [kept]);
                    // The list of a folder's files stays until all of them are gone.
                    put("late");
                    assert!(!block_on(pool.collect_purges()).unwrap());
                    assert!(object(&late).exists() && object(&gone_list).exists());
                    age(&object(&late));
                    // It is not finished as long as a repository may still hold one.
                    assert!(!block_on(pool.collect_purges()).unwrap());
                    let left = block_on(pool.discarded_checkpoints()).unwrap();
                    assert_eq!(left.iter().map(|c| c.id).collect::<Vec<_>>(), [git]);
                    assert!(!object(&late).exists() && !object(&gone_list).exists());
                    for name in [&early, &both, &kept_list] {
                        assert!(object(name).exists());
                    }
                    block_on(pool.checkpoint_removed(git)).unwrap();
                    assert!(block_on(pool.collect_purges()).unwrap());
                    let gone = block_on(pool.find_checkpoint(gone)).unwrap();
                    assert_eq!(gone.refs_json, json!({}));

                    // The rest goes once the fork that reads it is to lose it too.
                    let review = look(&pool, id, true).unwrap();
                    assert!(review.scope.readers().contains(&reader.session_id.agent()));
                    assert_eq!(review.snapshots, 1);
                    purge(&pool, id, true, &review).unwrap();
                    assert!(
                        [&early, &both, &kept_list]
                            .iter()
                            .all(|n| !object(n).exists())
                    );
                }

                #[test]
                fn a_session_goes_as_a_whole_but_not_what_a_fork_still_reads() {
                    let dir = tempfile::tempdir().unwrap();
                    let space = dir.path().join("space");
                    let (pool, task, first) = spoken(&space);
                    let (db, id) = (db(&dir), first.session.session_id.agent());
                    let one = after(&db, id, E1);
                    let early = fork(&pool, id, "early", one).unwrap().session_id;
                    let waits = QueueInput {
                        attach: Vec::new(),
                        content: "SECRET three".into(),
                        ..input(&first.session)
                    };
                    let waits = block_on(pool.enqueue(&waits)).unwrap().queue_item_id;
                    for (n, state) in [(0, "pending"), (1, "sent")] {
                        db.execute(
                            "INSERT INTO effect_receipts(id,operation_id,request_sha256,action,destination,payload_json,state,agent_id,created_at,updated_at)
                             VALUES('eff_'||?1,'op_'||?1,printf('%064d',?1),'mail','x','{\"say\":\"SECRET four\"}',?2,?3,'now','now')",
                            (n, state, id.to_string()),
                        )
                        .unwrap();
                    }
                    let titled = |of: AgentId, title: &str| {
                        db.execute(
                            "UPDATE agents SET title=? WHERE id=?",
                            (title, of.to_string()),
                        )
                        .unwrap()
                    };
                    titled(id, "SECRET title");
                    let reported = db.execute(
                        "UPDATE work_items SET result_report_md='SECRET five',result_summary='SECRET six' WHERE bound_agent_id=?",
                        [id.to_string()],
                    );
                    assert_eq!(reported.unwrap(), 1);
                    titled(early.agent(), "SHARED title (fork)");
                    let review = look(&pool, id, false).unwrap();
                    let PurgeScope::Session {
                        kept_for, readers, ..
                    } = &review.scope
                    else {
                        panic!("{review:?}");
                    };
                    assert_eq!(
                        (&kept_for[..], &readers[..]),
                        (&[early.agent()][..], &[id][..])
                    );
                    assert!(review.events > 0);
                    let theirs: Vec<_> =
                        review.copies.iter().map(|c| c.native_id.as_str()).collect();
                    assert_eq!(theirs, ["t1"]);
                    // Another fork that reads on needs a new look.
                    let late = fork(&pool, id, "late", after(&db, id, E2))
                        .unwrap()
                        .session_id;
                    assert_eq!(
                        purge(&pool, id, false, &review).unwrap_err().code,
                        ErrorCode::Conflict
                    );
                    db.execute(
                        "UPDATE agents SET deleted_at='now' WHERE id=?",
                        [late.agent().to_string()],
                    )
                    .unwrap();
                    titled(late.agent(), "");
                    purge(&pool, id, false, &review).unwrap();
                    assert!(!holds(&space, "SECRET"));
                    assert_eq!(all(&pool, early.agent()).last().unwrap(), "SHARED one");
                    assert_eq!(last(&db, id), "session_purged");
                    let item = block_on(pool.queue_item(waits)).unwrap();
                    assert_eq!(json!(item)["status"], "cancelled");
                    let states = "SELECT group_concat(state) FROM (SELECT state FROM effect_receipts ORDER BY id)";
                    let states: String = db.query_row(states, [], |r| r.get(0)).unwrap();
                    assert_eq!(states, "withdrawn,sent");
                    let told = "SELECT count(*) FROM runs WHERE definition_snapshot_json<>'{\"purged\":true}'";
                    assert_eq!(count(&db, told), 0);
                    // The next turn starts from nothing, and it works.
                    let again = run(&pool, &request(task, "again", None)).unwrap();
                    assert_eq!(again.session.resume_native_session_id, None);
                    let told = texts(&given(&pool, &again.session, true)).join("\n");
                    assert!(!told.contains("SECRET"), "{told}");
                    say(
                        &pool,
                        &again.session,
                        vec![message(&again.session, E3, "three")],
                    );
                    end(&pool, &again.session, Outcome::Succeeded, "t2");
                    // And what they share goes only when that is asked for.
                    let review = look(&pool, id, true).unwrap();
                    let mut both = vec![id, early.agent()];
                    both.sort_by_key(ToString::to_string);
                    assert_eq!(review.scope.readers(), both);
                    purge(&pool, id, true, &review).unwrap();
                    assert!(!holds(&space, "SHARED"));
                    assert!(!all(&pool, early.agent()).contains(&"SHARED one".to_owned()));
                }

                #[test]
                fn archived_and_live_history_go_together_but_an_archive_goes_whole() {
                    let dir = tempfile::tempdir().unwrap();
                    let space = dir.path().join("space");
                    let (pool, task, first) = spoken(&space);
                    let (db, id) = (db(&dir), first.session.session_id.agent());
                    let one = after(&db, id, E1);
                    archive(&pool);
                    let again = run(&pool, &request(task, "again", None)).unwrap();
                    let turn = &again.session;
                    given(&pool, turn, true);
                    say(&pool, turn, vec![message(turn, E3, "LATER three")]);
                    end(&pool, turn, Outcome::Succeeded, "t2");
                    let early = fork(&pool, id, "early", one).unwrap().session_id;
                    let review = look(&pool, id, false).unwrap();
                    assert!(review.scope.seals().is_empty());
                    purge(&pool, id, false, &review).unwrap();
                    assert!(!holds(&space, "LATER"));
                    assert_eq!(all(&pool, early.agent()).last().unwrap(), "SHARED one");
                    assert_eq!(files(&space).len(), 1);
                    let review = look(&pool, id, true).unwrap();
                    assert_eq!(review.scope.seals().len(), 1);
                    purge(&pool, id, true, &review).unwrap();
                    assert!(!holds(&space, "SECRET") && !holds(&space, "SHARED"));
                    assert!(files(&space).is_empty());
                    assert!(all(&pool, early.agent()).is_empty());
                    // One that is wholly archived, purged at rest, still takes a new run.
                    let turn = run(&pool, &request(task, "third", None)).unwrap().session;
                    given(&pool, &turn, true);
                    end(&pool, &turn, Outcome::Succeeded, "t3");
                    archive(&pool);
                    let review = look(&pool, id, false).unwrap();
                    purge(&pool, id, false, &review).unwrap();
                    assert_eq!(last(&db, id), "session_purged");
                    let turn = run(&pool, &request(task, "fourth", None)).unwrap().session;
                    given(&pool, &turn, true);
                    say(
                        &pool,
                        &turn,
                        vec![message(&turn, &super::super::super::id(7), "four")],
                    );
                    end(&pool, &turn, Outcome::Succeeded, "t4");
                    assert_eq!(all(&pool, id).last().unwrap(), "four");
                }

                #[test]
                fn what_a_session_went_back_past_goes_with_it() {
                    let dir = tempfile::tempdir().unwrap();
                    let space = dir.path().join("space");
                    let (pool, turn) = open(&space);
                    given(&pool, &turn, true);
                    say(&pool, &turn, vec![message(&turn, E1, "SHARED one")]);
                    end(&pool, &turn, Outcome::Succeeded, "t1");
                    let id = turn.session_id.agent();
                    let one = block_on(pool.preview_cut(id, CutPoint::Latest)).unwrap();
                    let turn = resume(&pool, &turn, "codex", "more").unwrap();
                    given(&pool, &turn, true);
                    say(&pool, &turn, vec![message(&turn, E2, "SECRET two")]);
                    end(&pool, &turn, Outcome::Succeeded, "t1");
                    let point = CutPoint::At(one.at_seq);
                    let back = |id: AgentId| {
                        let cut = block_on(pool.preview_cut(id, point)).unwrap();
                        let back = SessionRewind {
                            idempotency_key: format!("back {id}").replace(' ', "-"),
                            session_id: id.into(),
                            point,
                            path_version: cut.path_version,
                            last_seq: cut.last_seq,
                            chat: true,
                            code: None,
                            with_code: false,
                        };
                        block_on(pool.rewind_session(&StoreCaller::Host, &back)).unwrap();
                    };
                    // A fork that went back can return, so it still counts as reading all of it.
                    let db = db(&dir);
                    let reader = fork(&pool, id, "fork", after(&db, id, E2)).unwrap();
                    let before = look(&pool, id, false).unwrap().scope_sha256;
                    back(reader.session_id.agent());
                    assert_eq!(look(&pool, id, false).unwrap().scope_sha256, before);
                    db.execute(
                        "UPDATE agents SET deleted_at='now' WHERE id=?",
                        [reader.session_id.agent().to_string()],
                    )
                    .unwrap();
                    back(id);
                    assert!(!all(&pool, id).contains(&"SECRET two".to_owned()));
                    assert!(holds(&space, "SECRET"));
                    let review = look(&pool, id, false).unwrap();
                    purge(&pool, id, false, &review).unwrap();
                    assert!(!holds(&space, "SECRET") && !holds(&space, "SHARED"));
                }

                #[test]
                fn nothing_is_purged_while_someone_who_reads_it_is_at_work() {
                    let dir = tempfile::tempdir().unwrap();
                    let space = dir.path().join("space");
                    let (pool, task, first) = spoken(&space);
                    let (db, id) = (db(&dir), first.session.session_id.agent());
                    let turn = run(&pool, &request(task, "again", None)).unwrap().session;
                    let review = look(&pool, id, false).unwrap();
                    let refused = purge(&pool, id, false, &review).unwrap_err();
                    assert_eq!(refused.code, ErrorCode::Conflict);
                    assert!(refused.message.contains("sei stop"), "{}", refused.message);
                    assert!(holds(&space, "SECRET"));
                    given(&pool, &turn, true);
                    end(&pool, &turn, Outcome::Succeeded, "t2");
                    // Nor does anyone start while a confirmed purge is not in the database yet.
                    db.execute(
                        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
                         VALUES('purge_outbox','purge/00000000000000000001','k','history.purge','x','pending')",
                        [],
                    )
                    .unwrap();
                    run(&pool, &request(task, "third", None)).unwrap_err();
                    fork(&pool, id, "f", after(&db, id, E1)).unwrap_err();
                    // A Bot has no end, so it is never purged as a whole.
                    let bot: String = db
                        .query_row("SELECT id FROM agents WHERE kind='bot' LIMIT 1", [], |r| {
                            r.get(0)
                        })
                        .unwrap();
                    let refused = look(&pool, bot.parse().unwrap(), false).unwrap_err();
                    assert!(refused.message.contains("Bot"), "{}", refused.message);
                }

                #[test]
                fn an_older_copy_put_back_loses_a_long_session_again() {
                    let dir = tempfile::tempdir().unwrap();
                    let (space, old) = (dir.path().join("space"), dir.path().join("old"));
                    let (pool, _, first) = started(&space);
                    let turn = &first.session;
                    given(&pool, turn, true);
                    long(&pool, turn, 4500);
                    say(&pool, turn, vec![message(turn, E1, "SECRET end")]);
                    end(&pool, turn, Outcome::Succeeded, "t1");
                    drop(pool);
                    copy(&space, &old);
                    let pool = StorePool::open(&space).unwrap();
                    let id = turn.session_id.agent();
                    let review = look(&pool, id, false).unwrap();
                    assert!(review.events > 4500, "{}", review.events);
                    purge(&pool, id, false, &review).unwrap();
                    let left = format!(
                        "SELECT count(*) FROM timeline_events WHERE codec<>254 AND agent_id='{id}'"
                    );
                    assert_eq!(count(&db(&dir), &left), 1);
                    drop(pool);
                    copy(&space.join("purge"), &old.join("purge"));
                    let pool = StorePool::open(&old).unwrap();
                    texts_of(&pool, SliceReader::Owner, id).unwrap_err();
                    while !block_on(pool.collect_purges()).unwrap() {}
                    assert!(!all(&pool, id).iter().any(|text| text.contains("line")));
                    drop(pool);
                    for space in [&space, &old] {
                        assert!(!holds(space, "SECRET") && !holds(space, "line 44"));
                    }
                }
            }
        }
    }
}

/// What turns used, and what a model's failure means for the thread.
mod recovery {
    use super::*;
    use sei_types::store::{Cause, HandoverState::*, Opened, SessionResumption, Usage, UsageQuery};

    fn settle(
        pool: &StorePool,
        turn: &DelegatedSession,
        thread: &str,
        usage: Option<Usage>,
        cause: Option<Cause>,
    ) {
        let outcome = cause.map_or(Outcome::Succeeded, |_| Outcome::Failed);
        let end = TurnSettlement {
            outcome,
            reason: "test".into(),
            native_session_id: Some(thread.into()),
            turn_id: Some(format!("u-{}", turn.physical_session_id)),
            model: None,
            verification: None,
            usage,
            cause,
        };
        block_on(pool.finish_session(turn, end)).unwrap();
    }

    fn resume(
        pool: &StorePool,
        turn: &DelegatedSession,
        provider: &str,
        text: &str,
        rebuild: bool,
    ) -> Result<DelegatedSession, ErrorCode> {
        block_on(pool.resume_session(
            &StoreCaller::Host,
            &SessionResumption {
                attach: Vec::new(),
                idempotency_key: text.into(),
                session_id: turn.session_id,
                provider: provider.into(),
                model: None,
                effort: None,
                switch: true,
                prompt: Some(text.into()),
                author: ActorKind::User,
                rebuild,
            },
        ))
        .map_err(|e| e.code)
    }

    fn opened(turn: &DelegatedSession, rollover: bool) -> Opened {
        Opened {
            endpoint: None,
            who: None,
            resumed: turn.resume_native_session_id.is_some() && !rollover,
            account_ref: Some("me".into()),
            model: Some("m".into()),
            injects: true,
            subscription: false,
            rollover,
        }
    }

    fn context(tokens: u64, window: u64) -> Option<Usage> {
        Some(Usage {
            context_tokens: Some(tokens),
            context_window: Some(window),
            ..Usage::default()
        })
    }

    #[test]
    fn usage_tracker_computes_context_ratio_cost_and_tok_per_sec() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        let session = first.session_id;
        let totals = |provider: Option<&str>| {
            block_on(pool.usage(UsageQuery {
                agent: Some(session.agent()),
                provider: provider.map(str::to_owned),
                ..UsageQuery::default()
            }))
            .unwrap()
        };
        assert!(totals(None).is_empty());
        assert_eq!(block_on(pool.context_use(session.agent())).unwrap(), None);
        block_on(pool.hand_over(&first, &opened(&first, false))).unwrap();
        let used = Usage {
            input_tokens: Some(1000),
            cached_tokens: Some(800),
            output_tokens: Some(50),
            cost_microusd: Some(1500),
            context_tokens: Some(620),
            context_window: Some(200_000),
            model_ms: Some(2000),
            calls: None,
        };
        settle(&pool, &first, "t1", Some(used.clone()), None);
        let context = block_on(pool.context_use(session.agent()))
            .unwrap()
            .unwrap();
        assert_eq!((context.tokens, context.ratio), (620, Some(0.0031)));
        // A turn that took no time, one nobody reported on, and one with a figure that cannot be.
        let odd = [
            Some(Usage {
                output_tokens: Some(10),
                model_ms: Some(0),
                ..Usage::default()
            }),
            None,
            Some(Usage {
                input_tokens: Some(u64::MAX),
                context_tokens: Some(1),
                context_window: Some(0),
                ..Usage::default()
            }),
        ];
        for (n, usage) in odd.into_iter().enumerate() {
            let turn = resume(&pool, &first, "codex", &n.to_string(), false).unwrap();
            block_on(pool.hand_over(&turn, &opened(&turn, false))).unwrap();
            settle(&pool, &turn, "t1", usage, None);
        }
        let all = totals(None);
        assert_eq!(all.len(), 1);
        let all = &all[0];
        assert_eq!((all.provider.as_str(), all.model.as_str()), ("codex", "m"));
        assert_eq!((all.turns, all.without_tokens, all.without_cost), (4, 1, 3));
        assert_eq!(
            (all.input_tokens, all.cached_tokens, all.output_tokens),
            (1000, 800, 60)
        );
        assert_eq!(all.cost_microusd, Some(1500));
        assert_eq!(all.output_tokens_per_second, Some(25.0));
        // Unknown is not zero, and no window means no ratio.
        let context = block_on(pool.context_use(session.agent()))
            .unwrap()
            .unwrap();
        assert_eq!(
            (context.tokens, context.window, context.ratio),
            (1, None, None)
        );
        assert!(totals(Some("claude")).is_empty());
        // A turn that never reached its harness used nothing.
        let turn = resume(&pool, &first, "claude", "unsent", false).unwrap();
        let end = TurnSettlement {
            outcome: Outcome::NotRun,
            reason: "test".into(),
            native_session_id: None,
            turn_id: None,
            model: None,
            verification: None,
            usage: Some(used),
            cause: None,
        };
        block_on(pool.finish_session(&turn, end)).unwrap();
        assert!(totals(Some("claude")).is_empty());
    }

    #[test]
    fn only_a_failure_that_is_in_the_thread_costs_the_thread() {
        use Cause::*;
        for (cause, kept) in [
            (OutputCut, true),
            (RateLimited, true),
            (QuotaUsedUp, true),
            (NotSignedIn, true),
            (ServiceDown, true),
            (ContextFull, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            block_on(pool.hand_over(&first, &opened(&first, false))).unwrap();
            settle(&pool, &first, "t1", None, None);
            let second = resume(&pool, &first, "codex", "two", false).unwrap();
            block_on(pool.hand_over(&second, &opened(&second, false))).unwrap();
            settle(&pool, &second, "t1", None, Some(cause));
            let next = resume(&pool, &first, "codex", "three", false);
            if kept {
                let thread = next.unwrap().resume_native_session_id;
                assert_eq!(thread.as_deref(), Some("t1"), "{cause:?}");
                continue;
            }
            // Its earlier turns are no reason to try the same thread again.
            assert!(next.is_err(), "{cause:?}");
            let rebuilt = resume(&pool, &first, "codex", "four", true).unwrap();
            assert_eq!(rebuilt.resume_native_session_id, None);
            assert_eq!(rebuilt.session_id, first.session_id);
            let given = block_on(pool.hand_over(&rebuilt, &opened(&rebuilt, false))).unwrap();
            let texts: Vec<_> = given.items.iter().map(|i| i.text.as_str()).collect();
            assert!(texts.contains(&"two"), "{texts:?}");
        }
    }

    #[test]
    fn a_thread_over_the_limit_is_left_once_and_a_task_of_a_bot_is_not_moved() {
        let dir = tempfile::tempdir().unwrap();
        let (pool, first) = open(&dir.path().join("space"));
        let db = Connection::open(dir.path().join("space/sei.db")).unwrap();
        block_on(pool.hand_over(&first, &opened(&first, false))).unwrap();
        settle(&pool, &first, "t1", context(90_000, 200_000), None);
        let turn = resume(&pool, &first, "codex", "two", false).unwrap();
        let over = |limit| block_on(pool.over_context(&turn, limit)).unwrap();
        assert_eq!(over(None), Some(false));
        assert_eq!(over(Some(90_001)), Some(false));
        assert_eq!(over(Some(90_000)), Some(true));
        // It was opened, found to be full, and left. The new one is told all of it, once.
        block_on(pool.hand_over(&turn, &opened(&turn, false))).unwrap();
        for _ in 0..2 {
            let given = block_on(pool.hand_over(&turn, &opened(&turn, true))).unwrap();
            assert_eq!(given.items.len(), 2, "{:?}", given.items);
            assert!(given.items[0].text.starts_with("Part of this conversation"));
        }
        block_on(pool.note_handover(&turn, Delivered, "t2")).unwrap();
        settle(&pool, &turn, "t2", context(10, 200_000), None);
        let rows: Vec<(String, String, Option<String>)> = db
            .prepare("SELECT native_session_id,status,handoff_strategy FROM physical_sessions WHERE provider='codex' ORDER BY ordinal")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("t1", "expired"));
        assert_eq!((rows[1].0.as_str(), rows[1].1.as_str()), ("t2", "closed"));
        assert_eq!(rows[1].2.as_deref(), Some("daily_rollover"));
        // What the first try was given is recorded as never taken in.
        let phases: String = db
            .query_row(
                "SELECT group_concat(json_extract(payload_json,'$.handoff.phase')) FROM (SELECT * FROM timeline_events WHERE kind='handoff' ORDER BY seq)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phases, "intent,unsent,intent,delivered");
        let next = resume(&pool, &first, "codex", "three", false).unwrap();
        assert_eq!(next.resume_native_session_id.as_deref(), Some("t2"));

        // Somebody else's Task: only a reset or a new run may give it a new thread.
        db.execute(
            "INSERT INTO work_items(id,kind,origin_role,title,active_agent_id,created_at,updated_at)
             VALUES('wrk_01KD0000000000000000000001','task','owner','T',?,'now','now')",
            [first.session_id.agent().to_string()],
        )
        .unwrap();
        assert_eq!(block_on(pool.over_context(&next, Some(1))).unwrap(), None);
        let refused = block_on(pool.hand_over(&next, &opened(&next, true))).unwrap_err();
        assert_eq!(refused.code, ErrorCode::ScopeForbidden);
    }

    #[test]
    fn starting_over_also_retires_the_threads_on_other_harnesses() {
        for rollover in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            block_on(pool.hand_over(&first, &opened(&first, false))).unwrap();
            settle(&pool, &first, "t1", None, None);
            let away = resume(&pool, &first, "claude", "two", false).unwrap();
            block_on(pool.hand_over(&away, &opened(&away, false))).unwrap();
            block_on(pool.note_handover(&away, Delivered, "c1")).unwrap();
            settle(&pool, &away, "c1", None, None);
            let turn = resume(&pool, &first, "claude", "three", false).unwrap();
            block_on(pool.hand_over(&turn, &opened(&turn, rollover))).unwrap();
            let thread = if rollover { "c2" } else { "c1" };
            if rollover {
                block_on(pool.note_handover(&turn, Delivered, thread)).unwrap();
            }
            settle(&pool, &turn, thread, None, None);
            let back = resume(&pool, &first, "codex", "four", false).unwrap();
            assert_eq!(back.resume_native_session_id.is_none(), rollover);
        }
    }

    #[test]
    fn a_handover_fits_the_window_it_goes_into_and_a_nearly_full_thread_gets_none() {
        let long = "x".repeat(20_000);
        // The window of the model it goes to, if known, and whether the long message fits.
        for (window, fits) in [(None, true), (Some(40_000), false), (Some(200_000), true)] {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            block_on(pool.hand_over(&first, &opened(&first, false))).unwrap();
            settle(&pool, &first, "t1", None, None);
            let other = resume(&pool, &first, "claude", &long, false).unwrap();
            block_on(pool.hand_over(&other, &opened(&other, false))).unwrap();
            block_on(pool.note_handover(&other, Delivered, "c1")).unwrap();
            settle(
                &pool,
                &other,
                "c1",
                window.and_then(|w| context(10, w)),
                None,
            );
            // The newest message always goes, so something short comes after the long one.
            let short = resume(&pool, &first, "claude", "short", false).unwrap();
            block_on(pool.hand_over(&short, &opened(&short, false))).unwrap();
            settle(&pool, &short, "c1", None, None);
            // A new thread for the same model.
            let turn = resume(&pool, &first, "claude", "next", false).unwrap();
            block_on(pool.hand_over(&turn, &opened(&turn, false))).unwrap();
            let given = block_on(pool.hand_over(&turn, &opened(&turn, true))).unwrap();
            let told = given.items.iter().any(|i| i.text == long);
            assert_eq!(told, fits, "{window:?}");
        }
        // Coming back to a thread that has no room for what it missed.
        for (tokens, kept) in [(150_000, true), (150_001, false)] {
            let dir = tempfile::tempdir().unwrap();
            let (pool, first) = open(&dir.path().join("space"));
            block_on(pool.hand_over(&first, &opened(&first, false))).unwrap();
            settle(&pool, &first, "t1", context(tokens, 200_000), None);
            let away = resume(&pool, &first, "claude", "two", false).unwrap();
            block_on(pool.hand_over(&away, &opened(&away, false))).unwrap();
            block_on(pool.note_handover(&away, Delivered, "c1")).unwrap();
            settle(&pool, &away, "c1", None, None);
            let back = resume(&pool, &first, "codex", "three", false).unwrap();
            assert_eq!(back.resume_native_session_id.is_some(), kept, "{tokens}");
        }
    }
}
