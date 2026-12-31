//! What this Space may tell the makers of Sei about how it is used, until they have it. It is in a file
//! of its own beside the database: in no backup, copy or package, and read by nothing else.
use super::{Result, StoreError, StorePool};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    io,
    path::Path,
    sync::LazyLock,
};

const FILE: &str = "telemetry.db";
const FORMAT: i64 = 1;
const SCHEMA: &str = "
    CREATE TABLE state (one INTEGER PRIMARY KEY CHECK (one=1), json TEXT NOT NULL) STRICT;
    -- What was counted, so that it is not again when it comes a second time.
    CREATE TABLE done (key TEXT PRIMARY KEY, at_ms INTEGER NOT NULL) STRICT, WITHOUT ROWID;
    CREATE TABLE queue (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, at_ms INTEGER NOT NULL,
        rank INTEGER NOT NULL, later_ms INTEGER NOT NULL DEFAULT 0, json TEXT NOT NULL) STRICT;
    CREATE INDEX queue_order ON queue(rank, seq);";
pub const DAY_MS: i64 = 86_400_000;
/// What nobody took for so long is not sent any more.
pub const KEPT_DAYS: i64 = 90;
/// How large the file may get. That is some 65,000 events of the size that was measured.
const LARGEST: i64 = 32 << 20;

/// Every event there is, each field of it, and each value that a field can have. Whoever receives them
/// checks them against the same file.
pub const CONTRACT: &str = include_str!("telemetry.json");
static KNOWN: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(CONTRACT).expect("the contract"));

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryState {
    pub on: bool,
    /// Random, and another one each time that this is turned on.
    pub space: String,
    /// What happened before this is never counted.
    pub since_ms: i64,
    /// Turned on by hand, and not only because nobody turned it off.
    pub asked: bool,
    /// The first day, since 1970 in UTC, that no totals were made of. One on which anything forbade
    /// counting is left out as a whole.
    pub next_day: i64,
    /// Until when it was looked for what else happened.
    pub looked_ms: i64,
    /// The Space was recovered, and nothing was counted since.
    #[serde(default)]
    pub recovered: bool,
    /// Which version ran on a day, or `mixed`.
    pub versions: BTreeMap<i64, String>,
    /// The version that ran last.
    pub version: String,
    /// What the names of work are made with. Without it, nobody finds out what one stands for.
    pub secret: String,
    /// The private key that signs what is sent. It is used for nothing else.
    pub key: String,
    /// Whether the service knows that key.
    #[serde(default)]
    pub registered: bool,
    /// The service takes no more from this key.
    #[serde(default)]
    pub revoked: bool,
    /// How often something was sent. Each time has a higher number, so none can be sent again by another.
    #[serde(default)]
    pub batch: u64,
    /// How this key came to go on for the ones before it, oldest first, until the service knows.
    #[serde(default)]
    pub after: Vec<Value>,
}

/// Something that happened. A field that names work has its ID of this Space, until it is kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Happened {
    pub name: &'static str,
    pub at_ms: i64,
    pub props: Value,
}

/// How much one counts when there is no room for all: a run, what a person did, a day of the Space.
fn rank(name: &str) -> i64 {
    match name {
        "run_daily" => 0,
        "space_daily" => 2,
        _ => 1,
    }
}

fn is_uuid(value: &str) -> bool {
    let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    value.len() == 36
        && (value.bytes().enumerate()).all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            14 => b == b'4',
            _ => hex(b),
        })
}

fn is_version(value: &str) -> bool {
    let number = |part: &str| part.len() <= 5 && part.parse::<u32>().is_ok();
    value == "mixed" || value.split('.').count() == 3 && value.split('.').all(number)
}

fn fits(kind: &Value, value: &Value) -> bool {
    let text = value.as_str();
    let one_of = |all: &Value, text: &str| {
        all.as_array()
            .is_some_and(|all| all.iter().any(|v| v == text))
    };
    let up_to =
        |max: &Value, value: &Value| value.as_u64().is_some_and(|n| Some(n) <= max.as_u64());
    match kind {
        Value::Array(_) => text.is_some_and(|text| one_of(kind, text)),
        Value::String(kind) => text.is_some_and(|text| match kind.as_str() {
            "id" => is_uuid(text),
            "version" => is_version(text),
            // Always this long, so nothing else fits in.
            "time" => text.len() == 24 && text.parse::<jiff::Timestamp>().is_ok(),
            _ => false,
        }),
        Value::Object(rule) => match rule.get("by").and_then(Value::as_array) {
            None => up_to(&rule["max"], value),
            Some(by) => value.as_object().is_some_and(|counts| {
                counts.iter().all(|(of, n)| {
                    let of: Vec<_> = of.split('.').collect();
                    of.len() == by.len()
                        && by.iter().zip(of).all(|(all, one)| one_of(all, one))
                        && up_to(&rule["max"], n)
                })
            }),
        },
        _ => false,
    }
}

/// Whether an event has nothing in it but what the contract names, with the values that it names.
pub fn allowed(event: &Value) -> bool {
    let all = |has: Option<&Map<String, Value>>, rules: &Value, needed: bool| {
        let (Some(has), Some(rules)) = (has, rules.as_object()) else {
            return false;
        };
        (has.iter()).all(|(name, value)| rules.get(name).is_some_and(|rule| fits(rule, value)))
            && (!needed || rules.keys().all(|name| has.contains_key(name)))
    };
    let Some(mut has) = event.as_object().cloned() else {
        return false;
    };
    let (name, props, v) = (has.remove("name"), has.remove("props"), has.remove("v"));
    let rules = name
        .as_ref()
        .and_then(Value::as_str)
        .map(|name| &KNOWN["props"][name]);
    v.as_ref() == Some(&KNOWN["v"])
        && all(Some(&has), &KNOWN["event"], true)
        && rules.is_some_and(|rules| all(props.as_ref().and_then(Value::as_object), rules, false))
}

pub struct Telemetry {
    db: Connection,
}

/// A UUID of version 4, from the random numbers of SQLite, which begin with those of the system.
fn random_id(db: &Connection) -> Result<String> {
    let sql = "SELECT lower(format('%s-%s-4%s-%s%s-%s',hex(randomblob(4)),hex(randomblob(2)),
        substr(hex(randomblob(2)),2),substr('89AB',1+(abs(random())%4),1),substr(hex(randomblob(2)),2),hex(randomblob(6))))";
    Ok(db.query_row(sql, [], |r| r.get(0))?)
}

impl Telemetry {
    /// `None` if nobody was told of it here yet.
    pub fn open(home: &Path) -> Result<Option<Self>> {
        let path = home.join(FILE);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(file) if !file.is_file() => return Err(StoreError::Reconcile),
            Ok(_) => {}
        }
        let db = Connection::open(&path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        // What is taken out is gone from the file too.
        db.execute_batch("PRAGMA secure_delete=ON; PRAGMA foreign_keys=ON;")?;
        let format: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        match format {
            FORMAT => {}
            // It ended before the first of it was written.
            0 => return Ok(None),
            _ => return Err(StoreError::Reconcile),
        }
        let kept = Self { db };
        kept.state()?;
        Ok(Some(kept))
    }

    /// Leave nothing of it in this directory.
    pub fn erase(home: &Path) -> Result<()> {
        for file in [FILE.to_owned(), format!("{FILE}-journal")] {
            match std::fs::remove_file(home.join(file)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Somebody was told, or asked for it, at `now_ms`, or against it if there is no `key`.
    pub fn begin(
        home: &Path,
        key: Option<String>,
        asked: bool,
        now_ms: i64,
        version: &str,
    ) -> Result<Self> {
        let path = home.join(FILE);
        // One that is damaged, or was only begun, proves nothing.
        Self::erase(home)?;
        drop(sei_os::fs::create(&path)?);
        let mut db = Connection::open(&path)?;
        let tx = db.transaction()?;
        tx.execute_batch(SCHEMA)?;
        let on = key.is_some();
        let state = TelemetryState {
            on,
            space: random_id(&tx)?,
            since_ms: now_ms,
            asked,
            next_day: now_ms / DAY_MS,
            looked_ms: now_ms,
            recovered: false,
            versions: BTreeMap::new(),
            version: version.into(),
            secret: if on {
                random_secret(&tx)?
            } else {
                String::new()
            },
            key: key.unwrap_or_default(),
            registered: false,
            revoked: false,
            batch: 0,
            after: vec![],
        };
        let json = serde_json::to_string(&state)?;
        tx.execute("INSERT INTO state(one,json) VALUES(1,?)", [json])?;
        tx.pragma_update(None, "user_version", FORMAT)?;
        tx.commit()?;
        drop(db);
        Self::open(home)?.ok_or(StoreError::Reconcile)
    }

    pub fn state(&self) -> Result<TelemetryState> {
        read(&self.db)
    }

    pub fn change(&mut self, change: impl FnOnce(&mut TelemetryState)) -> Result<TelemetryState> {
        let tx = self.db.transaction()?;
        let mut state = read(&tx)?;
        change(&mut state);
        write(&tx, &state)?;
        tx.commit()?;
        Ok(state)
    }

    /// Keep what happened until it is sent. `key` names it for good: whatever has the same one was this
    /// already. One that has more in it than the contract allows is not kept, and `false` is said of both.
    pub fn keep(&mut self, key: &str, event: Happened) -> Result<bool> {
        let tx = self.db.transaction()?;
        let state = read(&tx)?;
        // It was turned off since, and maybe on again. This is of before.
        if !state.on || event.at_ms <= state.since_ms {
            return Ok(false);
        }
        let new = tx.execute(
            "INSERT OR IGNORE INTO done(key,at_ms) VALUES(?,?)",
            (key, event.at_ms),
        )?;
        let version = env!("CARGO_PKG_VERSION");
        let kept = new == 1 && put(&tx, &state, event, version)?;
        tx.commit()?;
        Ok(kept)
    }

    /// Whether anything of a person was counted between these times.
    pub fn used(&self, from_ms: i64, to_ms: i64) -> Result<bool> {
        let sql = "SELECT EXISTS(SELECT 1 FROM done WHERE at_ms>=? AND at_ms<?)";
        Ok(self.db.query_row(sql, [from_ms, to_ms], |r| r.get(0))?)
    }

    /// Keep the totals of `day`, and make no others of it.
    pub fn close_day(&mut self, day: i64, totals: Vec<Happened>) -> Result<()> {
        let tx = self.db.transaction()?;
        let mut state = read(&tx)?;
        let version = state.versions.get(&day).cloned();
        let version = version.unwrap_or_else(|| "mixed".into());
        for one in totals {
            put(&tx, &state, one, &version)?;
        }
        state.next_day = day + 1;
        state.versions = state.versions.split_off(&state.next_day);
        write(&tx, &state)?;
        tx.commit()?;
        Ok(())
    }

    /// What waits to be sent, exactly as it will be.
    pub fn waiting(&self) -> Result<Vec<Value>> {
        let mut all = self.db.prepare("SELECT json FROM queue ORDER BY seq")?;
        let all = all.query_map([], |r| r.get::<_, String>(0))?;
        all.map(|json| Ok(serde_json::from_str(&json?)?)).collect()
    }

    /// How many wait, how many of them until a later time and until when the first of those, and when the
    /// oldest of all happened.
    pub fn queued(&self, now_ms: i64) -> Result<Queued> {
        let sql = "SELECT count(*),ifnull(sum(later_ms>?1),0),min(iif(later_ms>?1,later_ms,NULL)),min(at_ms) FROM queue";
        Ok(self.db.query_row(sql, [now_ms], |r| {
            Ok(Queued {
                waiting: r.get(0)?,
                later: r.get(1)?,
                until_ms: r.get(2)?,
                oldest_ms: r.get(3)?,
            })
        })?)
    }

    /// What to send next: the totals of the Space before what a person did, and the runs last.
    pub fn next(&mut self, now_ms: i64, most: u32) -> Result<Vec<Value>> {
        let tx = self.db.transaction()?;
        tx.execute(
            "DELETE FROM queue WHERE at_ms<?",
            [now_ms - KEPT_DAYS * DAY_MS],
        )?;
        let mut next = Vec::new();
        {
            let mut all = tx.prepare(
                "SELECT seq,json FROM queue WHERE later_ms<=? ORDER BY rank DESC,seq LIMIT ?",
            )?;
            let mut rows = all.query((now_ms, most))?;
            while let Some(r) = rows.next()? {
                let event: Value = serde_json::from_str(&r.get::<_, String>(1)?)?;
                if allowed(&event) {
                    next.push(event);
                } else {
                    tx.execute("DELETE FROM queue WHERE seq=?", [r.get::<_, i64>(0)?])?;
                }
            }
        }
        tx.commit()?;
        Ok(next)
    }

    /// The service has these for good, or never will. The others wait for `until_ms`.
    pub fn answered(&mut self, over: &[&str], later: &[&str], until_ms: i64) -> Result<()> {
        let tx = self.db.transaction()?;
        for id in over {
            tx.execute("DELETE FROM queue WHERE id=?", [id])?;
        }
        for id in later {
            tx.execute("UPDATE queue SET later_ms=? WHERE id=?", (until_ms, id))?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Send nothing about this work of the Space any more.
    pub fn forget(&mut self, work: &[(String, String)]) -> Result<()> {
        let tx = self.db.transaction()?;
        let secret = read(&tx)?.secret;
        let gone: HashSet<_> = work
            .iter()
            .map(|(kind, id)| name(&secret, kind, id))
            .collect();
        {
            let mut all = tx.prepare("SELECT seq,json FROM queue")?;
            let mut rows = all.query([])?;
            while let Some(r) = rows.next()? {
                let event: Value = serde_json::from_str(&r.get::<_, String>(1)?)?;
                let of = event["props"].as_object().into_iter().flat_map(Map::values);
                if of.filter_map(Value::as_str).any(|of| gone.contains(of)) {
                    tx.execute("DELETE FROM queue WHERE seq=?", [r.get::<_, i64>(0)?])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }
}

pub struct Queued {
    pub waiting: i64,
    pub later: i64,
    pub until_ms: Option<i64>,
    pub oldest_ms: Option<i64>,
}

fn random_secret(db: &Connection) -> Result<String> {
    Ok(db.query_row("SELECT lower(hex(randomblob(32)))", [], |r| r.get(0))?)
}

/// What stands for this work in all that is sent, in the form of a random UUID.
fn name(secret: &str, kind: &str, id: &str) -> String {
    let hash = Sha256::digest(format!("{secret} {kind} {id}"));
    let mut hex: String = hash[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    hex.replace_range(12..13, "4");
    hex.replace_range(16..17, ["8", "9", "a", "b"][usize::from(hash[8] >> 6)]);
    [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ]
    .join("-")
}

fn put(
    tx: &Transaction<'_>,
    state: &TelemetryState,
    event: Happened,
    version: &str,
) -> Result<bool> {
    let Happened {
        name: called,
        at_ms,
        props,
    } = event;
    let mut props = props.as_object().cloned().unwrap_or_default();
    props.retain(|_, value| !value.is_null());
    for (field, value) in &mut props {
        let kind = match field.as_str() {
            "from" | "to" if called == "work_relationship_changed" => "goal",
            kind @ ("goal" | "task" | "session" | "run") => kind,
            _ => continue,
        };
        let id = value.as_str().ok_or(StoreError::Reconcile)?;
        *value = name(&state.secret, kind, id).into();
    }
    let at = jiff::Timestamp::from_millisecond(at_ms).map_err(|_| StoreError::Reconcile)?;
    let id = random_id(tx)?;
    let one_of =
        |field: &str, value: &'static str| match fits(&KNOWN["event"][field], &json!(value)) {
            true => value,
            false => "other",
        };
    let event = json!({ "v": KNOWN["v"], "id": id, "at": format!("{at:.3}"), "space": state.space,
        "version": version, "os": one_of("os", std::env::consts::OS),
        "arch": one_of("arch", std::env::consts::ARCH), "name": called, "props": props });
    if !allowed(&event) {
        return Ok(false);
    }
    let sql = "INSERT INTO queue(id,at_ms,rank,json) VALUES(?,?,?,?)";
    tx.execute(sql, (id, at_ms, rank(called), event.to_string()))?;
    make_room(tx, LARGEST)?;
    Ok(true)
}

/// Without room for all, the oldest runs go first, then what people did, and the days of the Space last.
fn make_room(tx: &Transaction<'_>, most: i64) -> Result<()> {
    let used = "SELECT (p.page_count-f.freelist_count)*s.page_size
         FROM pragma_page_count p, pragma_freelist_count f, pragma_page_size s";
    while tx.query_row(used, [], |r| r.get::<_, i64>(0))? > most {
        let sql =
            "DELETE FROM queue WHERE seq IN (SELECT seq FROM queue ORDER BY rank,seq LIMIT 100)";
        if tx.execute(sql, [])? == 0 {
            break;
        }
    }
    Ok(())
}

fn read(db: &Connection) -> Result<TelemetryState> {
    let json: Option<String> = db
        .query_row("SELECT json FROM state", [], |r| r.get(0))
        .optional()?;
    Ok(serde_json::from_str(&json.ok_or(StoreError::Reconcile)?)?)
}

fn write(tx: &Transaction<'_>, state: &TelemetryState) -> Result<()> {
    tx.execute("UPDATE state SET json=?", [serde_json::to_string(state)?])?;
    Ok(())
}

impl StorePool {
    /// Whether the Owner turned telemetry off, in this Space or before it came here.
    pub fn telemetry_off(&self) -> Result<bool> {
        self.read(|db| {
            let sql = "SELECT EXISTS(SELECT 1 FROM space_state WHERE telemetry_off=1)";
            Ok(db.query_row(sql, [], |r| r.get(0))?)
        })
    }

    /// What an event says about this project, Session, Bot, Task or Goal, if it is there.
    /// Nothing of what was purged.
    pub fn telemetry_about(&self, id: &str) -> Result<Option<About>> {
        self.read(|db| {
            let sql = format!(
                "SELECT * FROM (SELECT {at},NULL,NULL,NULL,0 FROM projects WHERE id=?1
                 UNION ALL SELECT {at},kind,NULL,model_config_json->>'$.provider',0 FROM agents WHERE id=?1
                 UNION ALL SELECT {at},kind,goal_id,NULL,plan_status='draft' FROM work_items WHERE id=?1)
                 WHERE NOT EXISTS(SELECT 1 FROM runs WHERE (task_id=?1 OR agent_id=?1) AND definition_snapshot_json->>'$.purged'=1)",
                at = ms("created_at")
            );
            let about = db.query_row(&sql, [id], |r| {
                let harness: Option<String> = r.get(3)?;
                Ok(About {
                    created_ms: r.get(0)?,
                    kind: r.get(1)?,
                    goal: r.get(2)?,
                    harness: harness.map(|name| known_harness(Some(&name))),
                    draft: r.get(4)?,
                })
            });
            Ok(about.optional()?)
        })
    }

    /// A Session with its runs, and the Tasks that it works on.
    pub fn telemetry_work(&self, session: &str) -> Result<Vec<(String, String)>> {
        self.read(|db| {
            let mut all = db.prepare(
                "SELECT 'session',?1 UNION ALL SELECT 'run',id FROM runs WHERE agent_id=?1
                 UNION ALL SELECT 'task',id FROM work_items WHERE bound_agent_id=?1",
            )?;
            let all = all.query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(all.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Whether the disk has room for what is not needed to end work.
    pub fn has_disk(&self) -> bool {
        self.writer.maintenance.check_space().is_ok()
    }

    /// When this Space was made.
    pub fn telemetry_born(&self) -> Result<Option<i64>> {
        self.read(|db| {
            let sql = format!(
                "SELECT {} FROM hosts WHERE id=(SELECT primary_host_id FROM space_state)",
                ms("created_at")
            );
            Ok(db.query_row(&sql, [], |r| r.get(0)).optional()?)
        })
    }

    /// What was new or ended between these times: one for each run that did anything, and one for the
    /// Space, which has all of them in it. Nothing, if nothing happened and nobody `used` it.
    pub fn telemetry_day(&self, from_ms: i64, to_ms: i64, used: bool) -> Result<Vec<Happened>> {
        self.read(|db| day(db, from_ms, to_ms, used))
    }

    /// What else happened since `since_ms` that is counted once each: a key for it, and what it is.
    pub fn telemetry_since(&self, since_ms: i64) -> Result<Vec<(String, Happened)>> {
        self.read(|db| {
            let sql = format!(
                "SELECT * FROM (
                 SELECT 'device:'||id,'device_paired',{} at_ms,json_object('device',device_kind) FROM paired_devices
                  WHERE device_kind<>'worker'
                 UNION ALL SELECT 'worker:'||id,'worker_connected',{},json_object('os',platform_json->>'$.os') FROM hosts
                  WHERE kind<>'local' AND last_seen_at IS NOT NULL
                 UNION ALL SELECT 'delivery:'||e.operation_id,'delivery_completed',{},json_object('task',w.id,'goal',w.goal_id)
                  FROM effect_receipts e JOIN work_items w ON w.id=e.work_item_id WHERE e.action='{}' AND e.state='sent'
                    -- One that was purged since is not told of any more.
                    AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.definition_snapshot_json->>'$.purged'=1))
                 WHERE at_ms>=?",
                ms("created_at"), ms("created_at"), ms("e.updated_at"), super::deliveries::ACTION
            );
            let mut all = db.prepare(&sql)?;
            let all = all.query_map([since_ms], |r| {
                let name = match r.get_ref(1)?.as_str()? {
                    "device_paired" => "device_paired",
                    "worker_connected" => "worker_connected",
                    _ => "delivery_completed",
                };
                let props: String = r.get(3)?;
                let props = serde_json::from_str(&props).unwrap_or_default();
                Ok((r.get(0)?, Happened { name, at_ms: r.get(2)?, props }))
            })?;
            Ok(all.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn set_telemetry_off(&self, off: bool) -> Result<()> {
        self.writer.transaction(None, move |tx: &Transaction<'_>| {
            tx.execute("UPDATE space_state SET telemetry_off=?", [off])?;
            Ok(())
        })
    }
}

/// When a column says that something was, in milliseconds since 1970.
fn ms(column: &str) -> String {
    format!("CAST(round(unixepoch({column},'subsec')*1000) AS INTEGER)")
}

/// A piece of work, as far as an event says something about it.
#[derive(Debug, Clone, PartialEq)]
pub struct About {
    pub created_ms: i64,
    pub kind: Option<String>,
    pub goal: Option<String>,
    pub harness: Option<&'static str>,
    pub draft: bool,
}

pub fn known_harness(name: Option<&str>) -> &'static str {
    let known = ["codex", "claude", "pi", "opencode"];
    (known.into_iter().find(|one| Some(*one) == name)).unwrap_or("other")
}

/// Which well-known models one belongs to. Its name can be somebody's own, so that is never said.
fn family(model: Option<&str>) -> &'static str {
    let Some(name) = model.filter(|name| !name.is_empty()) else {
        return "unknown";
    };
    let name = name.rsplit('/').next().unwrap_or(name);
    let known = KNOWN["props"]["run_daily"]["model"]
        .as_array()
        .into_iter()
        .flatten();
    (known
        .filter_map(Value::as_str)
        .find(|family| name.starts_with(family)))
    .unwrap_or("other")
}

fn day(db: &Connection, from_ms: i64, to_ms: i64, used: bool) -> Result<Vec<Happened>> {
    let within = |column: &str| format!("ifnull({} BETWEEN ?1 AND ?2-1,0)", ms(column));
    let usage = "CASE WHEN count(*)=0 OR min(usage_status='missing')=1 THEN 'missing'
        WHEN min(usage_status='reported')=1 THEN 'reported' ELSE 'partial' END";
    let runs = format!(
        "WITH u AS (SELECT run_id,provider,model,max(occurred_at),{usage} usage,sum(input_tokens) input,
            sum(output_tokens) output,sum(cached_tokens) cached,sum(calls) calls
            FROM usage_attempts WHERE run_id IS NOT NULL AND {used} GROUP BY run_id),
         a AS (SELECT run_id,sum({began}) attempts,sum({began} AND reason='retry') retries,
            sum(iif({over},{ended_ms}-{began_ms},0)) ms FROM run_attempts WHERE {began} OR {over} GROUP BY run_id)
         SELECT r.id,r.task_id,r.agent_id,w.goal_id,iif({ended},r.outcome,'open'),
            coalesce(u.provider,g.model_config_json->>'$.provider'),u.model,ifnull(a.attempts,0),ifnull(a.retries,0),
            ifnull(a.ms,0),ifnull(u.usage,'missing'),u.input,u.output,u.cached,u.calls,
            ifnull(r.definition_snapshot_json->>'$.purged',0)
         FROM runs r JOIN work_items w ON w.id=r.task_id LEFT JOIN agents g ON g.id=r.agent_id
         LEFT JOIN a ON a.run_id=r.id LEFT JOIN u ON u.run_id=r.id
         WHERE a.run_id IS NOT NULL OR u.run_id IS NOT NULL OR {ended} ORDER BY r.id",
        used = within("occurred_at"),
        began = within("started_at"),
        over = within("ended_at"),
        began_ms = ms("started_at"),
        ended_ms = ms("ended_at"),
        ended = within("r.ended_at"),
    );
    let harness = |name: Option<String>| known_harness(name.as_deref());
    // At noon, so that no zone moves it to another day.
    let at_ms = from_ms / DAY_MS * DAY_MS + DAY_MS / 2;
    let mut all = Vec::new();
    let mut by_run: BTreeMap<String, u64> = BTreeMap::new();
    let mut retries = 0;
    let mut found = db.prepare(&runs)?;
    let mut rows = found.query([from_ms, to_ms])?;
    while let Some(r) = rows.next()? {
        let text = |at: usize| r.get::<_, Option<String>>(at);
        let count = |at: usize| r.get::<_, Option<i64>>(at);
        let (with, outcome) = (harness(text(5)?), text(4)?.unwrap_or_default());
        let model = family(text(6)?.as_deref());
        *by_run.entry(format!("{with}.{outcome}")).or_default() += 1;
        retries += count(8)?.unwrap_or_default();
        // Of what was erased here, only that there was a run is still told.
        if r.get::<_, bool>(15)? {
            continue;
        }
        all.push(Happened {
            name: "run_daily",
            at_ms,
            props: json!({ "run": text(0)?, "task": text(1)?, "session": text(2)?, "goal": text(3)?,
                "outcome": outcome, "harness": with, "model": model, "attempts": count(7)?,
                "retries": count(8)?, "duration_ms": count(9)?.map(|ms| ms.max(0)), "usage": text(10)?,
                "input_tokens": count(11)?, "output_tokens": count(12)?, "cached_tokens": count(13)?,
                "model_calls": count(14)? }),
        });
    }
    let mut sessions: BTreeMap<&str, u64> = BTreeMap::new();
    let sql = format!(
        "SELECT DISTINCT agent_id,provider FROM usage_attempts WHERE {}",
        within("occurred_at")
    );
    let mut found = db.prepare(&sql)?;
    let mut rows = found.query([from_ms, to_ms])?;
    while let Some(r) = rows.next()? {
        *sessions.entry(harness(r.get(1)?)).or_default() += 1;
    }
    let counts = |sql: &str| -> Result<Map<String, Value>> {
        let mut found = db.prepare(sql)?;
        let found = found.query_map([from_ms, to_ms], |r| {
            Ok((r.get(0)?, json!(r.get::<_, i64>(1)?)))
        })?;
        Ok(found.collect::<std::result::Result<_, _>>()?)
    };
    // What a Bot suggested, or somebody outside, is no work that a person made.
    let made = |kind: &str| {
        counts(&format!(
            "SELECT iif(origin_role='owner' AND proposed_in IS NULL AND granted_by IS NULL,'person','automation') who,count(*)
             FROM work_items WHERE kind='{kind}' AND {} GROUP BY who",
            within("created_at")
        ))
    };
    let (goals, tasks) = (made("goal")?, made("task")?);
    let deliveries = counts(&format!(
        "SELECT state,count(*) FROM effect_receipts WHERE action='{}' AND state IN ('sent','failed','unknown') AND {}
         GROUP BY state",
        super::deliveries::ACTION,
        within("updated_at")
    ))?;
    let nothing = all.is_empty() && sessions.is_empty() && goals.is_empty() && tasks.is_empty();
    if nothing && deliveries.is_empty() && !used {
        return Ok(all);
    }
    let sql = format!(
        "SELECT {usage},sum(input_tokens),sum(output_tokens),sum(cached_tokens) FROM usage_attempts WHERE {}",
        within("occurred_at")
    );
    let spent = db.query_row(&sql, [from_ms, to_ms], |r| {
        let n = |at: usize| r.get::<_, Option<i64>>(at);
        Ok(
            json!({ "usage": r.get::<_, String>(0)?, "input_tokens": n(1)?, "output_tokens": n(2)?,
            "cached_tokens": n(3)? }),
        )
    })?;
    let mut props = json!({ "runs": by_run, "retries": retries, "sessions": sessions,
        "goals_created": goals, "tasks_created": tasks, "deliveries": deliveries });
    for (field, value) in spent.as_object().into_iter().flatten() {
        props[field] = value.clone();
    }
    all.push(Happened {
        name: "space_daily",
        at_ms,
        props,
    });
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(name: &'static str, props: Value) -> (bool, Vec<Value>) {
        let home = tempfile::tempdir().unwrap();
        let mut file =
            Telemetry::begin(home.path(), Some("key".into()), false, 0, "0.2.0").unwrap();
        let event = Happened {
            name,
            at_ms: 1_800_000_000_000,
            props,
        };
        let kept = file.keep("one", event.clone()).unwrap();
        // The same once more is not another one.
        assert!(!file.keep("one", event).unwrap());
        (kept, file.waiting().unwrap())
    }

    #[test]
    fn an_event_has_nothing_in_it_that_the_contract_does_not_name() {
        let (took, all) = kept(
            "task_created",
            json!({ "surface": "local", "task": "wrk_secret", "goal": null }),
        );
        assert!(took && all.len() == 1);
        let event = &all[0];
        // Work goes under a name of its own.
        assert!(!event.to_string().contains("secret"), "{event}");
        assert!(is_uuid(event["props"]["task"].as_str().unwrap()));
        assert_eq!(event["at"], "2027-01-15T08:00:00.000Z");
        for (name, props) in [
            ("task_created", json!({ "surface": "/Users/me/project" })),
            (
                "task_created",
                json!({ "surface": "local", "title": "Fix it" }),
            ),
            ("task_created", json!({ "surface": { "local": "x" } })),
            ("harness_configured", json!({ "harness": "my-own-cli" })),
            (
                "operation_failed",
                json!({ "error": "no such file /home/me" }),
            ),
            ("update_completed", json!({ "from": "1.2.3-of-acme" })),
            ("run_daily", json!({ "model": "acme/finetuned" })),
            ("run_daily", json!({ "attempts": -1 })),
            ("run_daily", json!({ "attempts": 1.5 })),
            ("run_daily", json!({ "attempts": 2_000_000_000_i64 })),
            ("space_daily", json!({ "runs": { "acme.completed": 1 } })),
            ("space_daily", json!({ "runs": { "codex": 1 } })),
            (
                "space_daily",
                json!({ "runs": { "codex.completed": "many" } }),
            ),
            ("screen_opened", json!({})),
        ] {
            assert_eq!(kept(name, props.clone()), (false, vec![]), "{name} {props}");
        }
        for (name, is) in [
            (Some("claude-opus-5-6"), "claude-opus"),
            (Some("vendor/gpt-5.4-codex"), "gpt"),
            (Some("acme-finetuned"), "other"),
            (None, "unknown"),
        ] {
            assert_eq!(family(name), is);
        }
        // Whoever changes what waits here gets no further with it.
        for (field, value) in [
            ("space", json!("someone@example.com")),
            ("at", json!("yesterday, in the kitchen")),
            ("version", json!("0.2")),
            ("host", json!("my-mac")),
            ("v", json!(2)),
        ] {
            let mut event = event.clone();
            assert!(allowed(&event));
            event[field] = value;
            assert!(!allowed(&event), "{event}");
        }
        let mut less = event.clone();
        less.as_object_mut().unwrap().remove("os");
        assert!(!allowed(&less));
    }

    #[test]
    fn what_was_before_it_was_turned_on_is_not_kept() {
        let home = tempfile::tempdir().unwrap();
        let mut n = 0;
        let mut keeps = |on: bool, at_ms: i64| {
            n += 1;
            let key = on.then(|| "key".into());
            let mut file = Telemetry::begin(home.path(), key, true, 100, "0.2.0").unwrap();
            let props = json!({ "task": "one" });
            let name = "task_created";
            file.keep(&n.to_string(), Happened { name, at_ms, props })
                .unwrap()
        };
        assert!(keeps(true, 101));
        assert!(!keeps(true, 100), "it is of before");
        assert!(!keeps(false, 200), "it is off");
    }

    #[test]
    fn what_matters_most_goes_first_and_is_kept_longest() {
        let home = tempfile::tempdir().unwrap();
        let begin = || Telemetry::begin(home.path(), Some("key".into()), false, 0, "0.2.0");
        let mut file = begin().unwrap();
        let day = |day: i64| day * DAY_MS;
        let mut n = 0;
        let mut keep = |file: &mut Telemetry, name, at_ms| {
            n += 1;
            let props = match name {
                "space_daily" => json!({}),
                "task_created" => json!({ "task": format!("task {n}") }),
                _ => json!({ "run": format!("run {n}"), "session": "one" }),
            };
            assert!(
                file.keep(&n.to_string(), Happened { name, at_ms, props })
                    .unwrap()
            );
        };
        let names = |all: Vec<Value>| -> Vec<String> {
            all.iter()
                .map(|one| one["name"].as_str().unwrap().into())
                .collect()
        };
        for name in ["run_daily", "task_created", "space_daily"] {
            keep(&mut file, name, day(1));
        }
        keep(&mut file, "run_daily", day(30));
        let is = ["space_daily", "task_created", "run_daily", "run_daily"];
        assert_eq!(names(file.next(day(30), 9).unwrap()), is);
        assert_eq!(names(file.next(day(30), 1).unwrap()), is[..1]);
        // What has to wait lets the others pass, and gets no younger by it.
        let first = file.next(day(30), 9).unwrap();
        let first: Vec<_> = first
            .iter()
            .map(|one| one["id"].as_str().unwrap())
            .collect();
        file.answered(&first[1..2], &first[2..], day(60)).unwrap();
        assert_eq!(names(file.next(day(59), 9).unwrap()), ["space_daily"]);
        let is = file.queued(day(59)).unwrap();
        assert_eq!((is.waiting, is.later, is.until_ms), (3, 2, Some(day(60))));
        assert_eq!(is.oldest_ms, Some(day(1)));
        assert_eq!(
            names(file.next(day(1 + KEPT_DAYS) + 1, 9).unwrap()),
            ["run_daily"]
        );

        // Nothing of what is erased is sent, and what is not about it stays.
        file.forget(&[("session".into(), "one".into())]).unwrap();
        assert_eq!(file.waiting().unwrap(), [] as [Value; 0]);

        for name in ["space_daily", "task_created"] {
            keep(&mut file, name, day(1));
        }
        for _ in 0..500 {
            keep(&mut file, "run_daily", day(1));
        }
        let left = |file: &mut Telemetry, most: i64| {
            let tx = file.db.transaction().unwrap();
            make_room(&tx, most).unwrap();
            tx.commit().unwrap();
            names(file.waiting().unwrap())
        };
        let some = left(&mut file, 128 << 10);
        assert!(some.len() > 3 && some.len() < 502, "{}", some.len());
        assert_eq!(some[..2], ["space_daily", "task_created"]);
        assert_eq!(left(&mut file, 0), [] as [String; 0]);
    }
}
