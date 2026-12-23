//! Driven by scripts/check-write-budget.py with SQLite's Unix write trace enabled.
use futures_lite::future::block_on;
use rusqlite::Connection;
use sei_store::{ControlStore, sqlite::StorePool};
use sei_types::{
    event::{EventContent, Message},
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{ExpectedHead, NewEvent, StorageWrite},
    transcript::Sourced,
};
use std::io::Write;

const SAMPLES: usize = 64;

fn marker(phase: &str, size: usize) {
    println!("SEI_MEASURE {phase} {size}");
    std::io::stdout().flush().unwrap();
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for size in [64, 1024, 16384, 65536] {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("space");
        let pool = StorePool::open(&home)?;
        let db = Connection::open(home.join("sei.db"))?;
        db.execute_batch(
            "PRAGMA synchronous=FULL; PRAGMA checkpoint_fullfsync=ON; PRAGMA wal_autocheckpoint=0;",
        )?;
        #[cfg(target_os = "macos")]
        db.execute_batch("PRAGMA fullfsync=ON")?;
        assert_eq!(
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
            sei_store::sqlite::DATABASE_VERSION
        );
        db.execute_batch("INSERT INTO segments(segment_uuid,created_at) VALUES('bench','now');
            INSERT INTO segment_paths VALUES(1,1,NULL);
            INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
            VALUES('agt_01ARZ3NDEKTSV4RRFFQ69G5FAV','bot',1,'writer','{}','now','now');")?;
        let page_size: i64 = db.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        assert_eq!(page_size, 4096);
        let truncate = || -> rusqlite::Result<()> {
            let (busy, log, remaining): (i64, i64, i64) =
                db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            assert_eq!((busy, log, remaining), (0, 0, 0));
            Ok(())
        };
        truncate()?;
        let agent = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse()?;
        let empty = Message {
            text: String::new(),
            content_blocks: vec![],
        };
        let message = Message {
            text: "a".repeat(size - serde_json::to_vec(&empty)?.len()),
            ..empty
        };
        assert_eq!(serde_json::to_vec(&message)?.len(), size);
        marker("begin", size);
        for n in 0..SAMPLES {
            let id = format!("evt_{n:026}").parse()?;
            let event = NewEvent {
                id,
                channel: DiaryChannel::Cli,
                subagent_key: None,
                acts_for_role: TrustRole::Member,
                turn_id: None,
                causation_event_id: None,
                trace_id: None,
                physical_session_id: None,
                raw_event_id: None,
                actor_kind: ActorKind::User,
                is_state_block: false,
                content: EventContent::User(Sourced {
                    provenance: None,
                    content: message.clone(),
                }),
                occurred_at: "2026-12-21T00:00:00Z".into(),
            };
            let op = StorageWrite::Append {
                expected: ExpectedHead {
                    agent_id: agent,
                    head_segment_id: 1,
                    path_version: 0,
                    stream_seq: n as i64,
                },
                events: vec![event],
            };
            let mut confirmed = false;
            block_on(pool.commit(vec![vec![op]], |_, result| {
                assert_eq!(result.unwrap().appended, [id]);
                confirmed = true;
            }))?;
            assert!(confirmed);
        }
        let stored: i64 = db.query_row("SELECT count(*) FROM timeline_events", [], |r| r.get(0))?;
        assert_eq!(stored, 64);
        marker("checkpoint", size);
        truncate()?;
        println!("SEI_MEASURE end {size} {stored}");
        std::io::stdout().flush()?;
    }
    Ok(())
}
