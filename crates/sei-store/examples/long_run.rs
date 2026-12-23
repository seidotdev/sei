//! How Sei's database behaves when it has become large: `long_run <directory> <events>`.
//! Fills a new Space with generated history and prints what each thing costs.
use futures_lite::future::block_on;
use rusqlite::Connection;
use sei_store::{ControlStore, FeedStore, TaskStore, sqlite::StorePool};
use sei_types::{
    event::{EventContent, Message},
    schema::{ActorKind, DiaryChannel, TrustRole},
    store::{ExpectedHead, NewEvent, StorageWrite},
    transcript::Sourced,
};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

const SESSIONS: usize = 1000;
const TASKS: usize = 5000;
const WRITER: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV";

type Done<T> = Result<T, Box<dyn std::error::Error>>;

fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let done = f();
    println!(
        "{what:<44} {:>10.2} ms",
        start.elapsed().as_secs_f64() * 1e3
    );
    done
}

/// Straight into the tables, as going through the writer would take hours.
fn fill(home: &Path, events: usize) -> Done<()> {
    let db = Connection::open(home.join("sei.db"))?;
    db.execute_batch(&format!(
        "PRAGMA synchronous=OFF; PRAGMA foreign_keys=OFF; BEGIN;
         CREATE TEMP TABLE n(i INTEGER PRIMARY KEY);
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<{events}) INSERT INTO n SELECT i FROM c;
         INSERT INTO segments(segment_id,segment_uuid,created_at) SELECT i,'seg'||i,'2026-01-01T00:00:00Z' FROM n WHERE i<={SESSIONS};
         INSERT INTO segment_paths SELECT i,i,NULL FROM n WHERE i<={SESSIONS};
         INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,active_physical_session_id,created_at,updated_at)
           SELECT CASE i WHEN 1 THEN '{WRITER}' ELSE printf('agt_%026d',i) END,'bot',i,'t','{{}}',printf('phy_%026d',i),
             '2026-01-01T00:00:00Z','2026-01-01T00:00:00Z' FROM n WHERE i<={SESSIONS};
         INSERT INTO work_items(id,kind,origin_role,title,created_at,updated_at)
           SELECT printf('wrk_%026d',i),'task','member','task','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z' FROM n WHERE i<={TASKS};
         INSERT INTO timeline_events(id,agent_id,segment_id,stream_seq,batch_end_stream_seq,channel,acts_for_role,actor_kind,
             physical_session_id,kind,payload_json,content_sha256,occurred_at)
           SELECT printf('evt_%026d',i),printf('agt_%026d',s+1),s+1,q,q,'cli','member','agent',printf('phy_%026d',s+1),
             CASE q%10 WHEN 0 THEN 'execution.observed' ELSE 'message.assistant' END,
             CASE q%10 WHEN 0 THEN '{{\"scope\":\"turn\",\"phase\":\"progress\"}}' ELSE json_object('text',hex(randomblob(700)),'content_blocks',json_array()) END,
             'x','2026-01-01T00:00:00Z'
           FROM (SELECT i,i%{SESSIONS} s,i/{SESSIONS}+1 q FROM n) WHERE s>0;
         COMMIT; PRAGMA optimize=0x10002;"
    ))?;
    Ok(())
}

fn write(pool: &StorePool, n: i64) -> Done<Duration> {
    let event = NewEvent {
        id: format!("evt_7{n:025}").parse()?,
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
            content: Message {
                text: "a".repeat(1000),
                content_blocks: vec![],
            },
        }),
        occurred_at: "2026-12-21T00:00:00Z".into(),
    };
    let op = StorageWrite::Append {
        expected: ExpectedHead {
            agent_id: WRITER.parse()?,
            head_segment_id: 1,
            path_version: 0,
            stream_seq: n,
        },
        events: vec![event],
    };
    let start = Instant::now();
    let mut kept = Ok(());
    block_on(pool.commit(vec![vec![op]], |_, result| kept = result.map(drop)))?;
    kept?;
    Ok(start.elapsed())
}

/// Write until `over`, and say how long each write took.
fn writes(pool: &StorePool, next: &mut i64, over: impl Fn(usize) -> bool) -> Done<Vec<Duration>> {
    let mut took = Vec::new();
    while !over(took.len()) {
        took.push(write(pool, *next)?);
        *next += 1;
    }
    took.sort();
    Ok(took)
}

fn say(what: &str, took: &[Duration]) {
    let at = |share: f64| took[((took.len() - 1) as f64 * share) as usize].as_secs_f64() * 1e3;
    println!(
        "{what:<44} {} writes, P50 {:.2}, P95 {:.2}, P99 {:.2}, longest {:.2} ms",
        took.len(),
        at(0.5),
        at(0.95),
        at(0.99),
        at(1.0)
    );
}

fn main() -> Done<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().ok_or("name an empty directory")?;
    let events = args.next().unwrap_or("100000".into()).parse()?;
    let home = Path::new(&dir).join("space");
    drop(StorePool::open(&home)?);
    timed("fill", || fill(&home, events))?;
    let pool = timed("open", || StorePool::open(&home))?;
    let size = std::fs::metadata(home.join("sei.db"))?.len();
    println!("{events} events, {} MB", size >> 20);

    let mut next = 0;
    say("writes alone", &writes(&pool, &mut next, |n| n == 300)?);
    for _ in 0..2 {
        timed("feed", || block_on(pool.cards(None)))?;
    }
    timed("board", || block_on(pool.work_items(None)))?;
    timed("next wake", || block_on(pool.next_wake()))?;
    timed("due steps", || block_on(pool.due_steps(false)))?;

    let (over, wal) = (AtomicBool::new(false), AtomicU64::new(0));
    let during = std::thread::scope(|scope| {
        let backup = scope.spawn(|| {
            let made = timed("backup, with its check", || {
                pool.back_up_if_due(Duration::ZERO)
            });
            over.store(true, Ordering::Release);
            made
        });
        let took = writes(&pool, &mut next, |_| {
            let bytes = pool.wal_status().map_or(0, |s| s.wal_bytes);
            wal.fetch_max(bytes, Ordering::Relaxed);
            over.load(Ordering::Acquire)
        });
        assert!(backup.join().unwrap().unwrap());
        took
    })?;
    say("writes during the backup", &during);
    println!(
        "log at its largest: {} MB",
        wal.load(Ordering::Relaxed) >> 20
    );
    let status = timed("checkpoint", || pool.checkpoint())?;
    println!("pages left in the log: {}", status.pending_pages);
    timed("check of the whole database", || pool.verify()).ok();
    timed("close", || drop(pool));
    Ok(())
}
