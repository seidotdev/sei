//! Optional daily Markdown mirror of a Bot's diary, rebuilt from the hot database.
//! Days follow the user's IANA time zone. The zone in use is recorded beside the files.
use super::{Result, StoreError, StorePool};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use sei_types::{
    id::AgentId,
    store::{MirrorStore, StoreResult},
};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

const ZONE_FILE: &str = ".zone";

fn parse_day(day: &str) -> Option<Date> {
    day.parse::<Date>()
        .ok()
        .filter(|d| d.to_string() == day && (1..=9999).contains(&d.year()))
}

fn zone(name: &str) -> Result<TimeZone> {
    TimeZone::get(name).map_err(|_| StoreError::InvalidEvent)
}

/// Return the managed diary directory. Reject symlinks anywhere in the configured path.
fn diary_dir(home: &str, create: bool) -> Result<Option<PathBuf>> {
    let home = Path::new(home);
    let unsafe_home = || StoreError::UnsupportedDirectory("unsafe mirror directory".into());
    if !home.is_absolute() || home.canonicalize().map_err(|_| unsafe_home())? != home {
        return Err(unsafe_home());
    }
    let dir = home.join("diary");
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(unsafe_home()),
        Err(e) if e.kind() == ErrorKind::NotFound && !create => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&dir)?;
        }
        Err(e) => return Err(e.into()),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::symlink_metadata(&dir)?.permissions().mode() & 0o077 != 0 {
            return Err(unsafe_home());
        }
    }
    Ok(Some(dir))
}

/// The purge watermark changes whenever a confirmed purge is reserved.
fn watermark(db: &rusqlite::Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM rpc_idempotency_receipts WHERE kind='purge_outbox'",
        [],
        |r| r.get(0),
    )?)
}

/// The Bot's mirror directory and whether the mirror is on. None when it has no home.
fn settings(pool: &StorePool, agent: AgentId) -> Result<Option<(String, bool)>> {
    pool.read(|db| {
        Ok(rusqlite::OptionalExtension::optional(db.query_row(
            "SELECT home_path,diary_mirror_enabled FROM agents WHERE id=? AND kind='bot'",
            [agent.to_string()],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get(1)?)),
        ))?
        .and_then(|(home, on)| home.map(|h| (h, on))))
    })
}

/// Render one local day and the watermark it observed, in one read snapshot.
fn render(pool: &StorePool, agent: AgentId, day: Date, tz: &TimeZone) -> Result<(String, i64)> {
    let bound = |d: Date| -> Result<i64> {
        Ok(d.to_zoned_datetime(tz.clone())
            .map_err(|_| StoreError::InvalidEvent)?
            .timestamp()
            .as_second())
    };
    let (start, end) = (
        bound(day)?,
        bound(day.tomorrow().map_err(|_| StoreError::InvalidEvent)?)?,
    );
    pool.read(|db| {
        let tx = db.unchecked_transaction()?;
        let mut text = String::new();
        let mut query = tx.prepare_cached(
            "SELECT occurred_at,kind,json_extract(payload_json,'$.text') FROM agent_events
             WHERE agent_id=? AND subagent_key IS NULL AND codec=0
               AND kind IN ('message.user','message.assistant')
               AND unixepoch(occurred_at)>=? AND unixepoch(occurred_at)<? ORDER BY seq",
        )?;
        let mut rows = query.query((agent.to_string(), start, end))?;
        while let Some(row) = rows.next()? {
            let at: String = row.get(0)?;
            let time = at
                .parse::<Timestamp>()
                .map_err(|_| StoreError::InvalidEvent)?
                .to_zoned_datetime(tz.clone())
                .strftime("%H:%M:%S")
                .to_string();
            let who = if row.get::<_, String>(1)? == "message.user" {
                "user"
            } else {
                "assistant"
            };
            let body = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            text.push_str(&format!("- {time} {who}: {}\n", body.replace('\n', "\n  ")));
        }
        drop(rows);
        drop(query);
        let mark = watermark(&tx)?;
        Ok((text, mark))
    })
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn private_temp(path: &Path) -> Result<File> {
    let _ = fs::remove_file(path);
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    Ok(options.open(path)?)
}

/// Replace one day's file. The caller holds the mirror lock.
fn publish(
    pool: &StorePool,
    agent: AgentId,
    dir: &Path,
    day: Date,
    tz: Option<&TimeZone>,
    before_publish: impl FnOnce(),
) -> Result<()> {
    let target = dir.join(format!("{day}.md"));
    let rendered = tz.map(|tz| render(pool, agent, day, tz)).transpose()?;
    let Some((text, mark)) = rendered.filter(|(text, _)| !text.is_empty()) else {
        // An empty day, a disabled mirror or an unverifiable date leaves no copy behind.
        return match fs::remove_file(&target) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => sync_dir(dir),
        };
    };
    let tmp = dir.join(format!(".{day}.{}.tmp", std::process::id()));
    let mut file = private_temp(&tmp)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    before_publish();
    // A purge reserved after rendering makes this copy stale. Never publish it.
    let current = pool.read(watermark);
    if written.is_err() || current.as_ref().ok() != Some(&mark) {
        fs::remove_file(&tmp)?;
        written?;
        current?;
        return Err(StoreError::Conflict);
    }
    fs::rename(&tmp, &target)?;
    sync_dir(dir)
}

/// Every managed day file. Stale temporary files are removed.
fn managed_days(dir: &Path) -> Result<Vec<Date>> {
    let mut days = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if let Some(day) = name.strip_suffix(".md").and_then(parse_day) {
            days.push(day);
        } else if name.starts_with('.') && name.ends_with(".tmp") {
            fs::remove_file(dir.join(&*name))?;
        }
    }
    Ok(days)
}

fn recorded_zone(dir: &Path) -> Option<(String, TimeZone)> {
    let name = fs::read_to_string(dir.join(ZONE_FILE)).ok()?;
    let name = name.trim_end().to_owned();
    TimeZone::get(&name).ok().map(|tz| (name, tz))
}

fn record_zone(dir: &Path, name: &str) -> Result<()> {
    let tmp = dir.join(format!(".zone.{}.tmp", std::process::id()));
    let mut file = private_temp(&tmp)?;
    file.write_all(format!("{name}\n").as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join(ZONE_FILE))?;
    sync_dir(dir)
}

fn write_day(
    pool: &StorePool,
    agent: AgentId,
    day: &str,
    zone_name: &str,
    before_publish: impl FnOnce(),
) -> Result<()> {
    let day = parse_day(day).ok_or(StoreError::InvalidEvent)?;
    let tz = zone(zone_name)?;
    let _serial = pool.mirror.lock().unwrap();
    let Some((home, enabled)) = settings(pool, agent)? else {
        return Ok(());
    };
    let Some(dir) = diary_dir(&home, enabled)? else {
        return Ok(());
    };
    if !enabled {
        return publish(pool, agent, &dir, day, None, before_publish);
    }
    if recorded_zone(&dir).is_none_or(|(name, _)| name != zone_name) {
        // A zone change moves day boundaries. Rebuild every managed day, then record the zone.
        for old in managed_days(&dir)? {
            publish(pool, agent, &dir, old, Some(&tz), || {})?;
        }
        record_zone(&dir, zone_name)?;
    }
    publish(pool, agent, &dir, day, Some(&tz), before_publish)
}

/// Rebuild every managed day of these Bots from the purged hot database.
pub(super) fn rebuild(pool: &StorePool, agents: &[AgentId]) -> Result<()> {
    for agent in agents {
        let _serial = pool.mirror.lock().unwrap();
        let Some((home, enabled)) = settings(pool, *agent)? else {
            continue;
        };
        let Some(dir) = diary_dir(&home, false)? else {
            continue;
        };
        // Without a verifiable zone or with the mirror off, every copy is removed.
        let tz = recorded_zone(&dir).filter(|_| enabled).map(|(_, tz)| tz);
        for day in managed_days(&dir)? {
            publish(pool, *agent, &dir, day, tz.as_ref(), || {})?;
        }
    }
    Ok(())
}

impl MirrorStore for StorePool {
    /// Mirror failures never undo a commit. The host reports them as warnings.
    async fn write_mirror_day(
        &self,
        agent: AgentId,
        date: &str,
        time_zone: &str,
    ) -> StoreResult<()> {
        let (pool, date, zone) = (self.clone(), date.to_owned(), time_zone.to_owned());
        blocking::unblock(move || write_day(&pool, agent, &date, &zone, || {}))
            .await
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::future::block_on;
    use sei_types::error::ErrorCode;

    const BOT: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV";

    /// Events at 23:30 UTC on Dec 20 and 00:30 UTC on Dec 21. Paris is UTC+1 in December.
    fn setup(enabled: bool) -> (tempfile::TempDir, StorePool, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        let home = dir.path().canonicalize().unwrap().join("bot");
        fs::create_dir(&home).unwrap();
        let path = home.to_str().unwrap().to_owned();
        pool.writer
            .transaction(None, move |tx| {
                tx.execute_batch(
                    "INSERT INTO segments(segment_id,segment_uuid,created_at) VALUES(1,'one','now');
                     INSERT INTO segment_paths VALUES(1,1,NULL);",
                )?;
                tx.execute("INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,home_path,diary_mirror_enabled,created_at,updated_at)
                    VALUES(?,'bot',1,'a','{}',?,?,'now','now')", (BOT, path, enabled))?;
                for (n, (text, at)) in [("late evening", "2026-12-20T23:30:00Z"), ("SECRET-7f3c", "2026-12-21T00:30:00Z")].iter().enumerate() {
                    tx.execute("INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
                        VALUES(?,1,?,?,?,'cli','owner','user','message.user',json_object('text',?),'x',?)",
                        (format!("evt_{:026}", n + 1), n as i64 + 1, n as i64 + 1, BOT, text, at))?;
                }
                Ok(())
            })
            .unwrap();
        (dir, pool, home)
    }

    fn mirror(pool: &StorePool, day: &str, zone: &str) -> StoreResult<()> {
        block_on(pool.write_mirror_day(BOT.parse().unwrap(), day, zone))
    }

    fn read(home: &Path, day: &str) -> Option<String> {
        fs::read_to_string(home.join(format!("diary/{day}.md"))).ok()
    }

    #[test]
    fn days_follow_the_local_zone_across_midnight_and_zone_changes() {
        let (_dir, pool, home) = setup(true);
        mirror(&pool, "2026-12-21", "UTC").unwrap();
        assert_eq!(
            read(&home, "2026-12-21").unwrap(),
            "- 00:30:00 user: SECRET-7f3c\n"
        );
        mirror(&pool, "2026-12-20", "UTC").unwrap();
        assert_eq!(
            read(&home, "2026-12-20").unwrap(),
            "- 23:30:00 user: late evening\n"
        );

        // In Paris both events fall on Dec 21. The zone change rebuilds every managed day.
        mirror(&pool, "2026-12-21", "Europe/Paris").unwrap();
        assert_eq!(
            read(&home, "2026-12-21").unwrap(),
            "- 00:30:00 user: late evening\n- 01:30:00 user: SECRET-7f3c\n"
        );
        assert_eq!(read(&home, "2026-12-20"), None);
        assert_eq!(
            fs::read_to_string(home.join("diary/.zone")).unwrap(),
            "Europe/Paris\n"
        );

        // Los Angeles is UTC-8: both events fall on Dec 20.
        mirror(&pool, "2026-12-20", "America/Los_Angeles").unwrap();
        assert_eq!(read(&home, "2026-12-21"), None);
        assert_eq!(
            read(&home, "2026-12-20").unwrap(),
            "- 15:30:00 user: late evening\n- 16:30:00 user: SECRET-7f3c\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(home.join("diary/2026-12-20.md")), 0o600);
            assert_eq!(mode(home.join("diary/.zone")), 0o600);
            assert_eq!(mode(home.join("diary")), 0o700);
        }
        assert_eq!(
            mirror(&pool, "2026-12-20", "Mars/Olympus")
                .unwrap_err()
                .code,
            ErrorCode::InvalidParams
        );
    }

    #[test]
    fn a_late_writer_cannot_republish_erased_text() {
        let (_dir, pool, home) = setup(true);
        let bot: AgentId = BOT.parse().unwrap();
        mirror(&pool, "2026-12-21", "UTC").unwrap();
        // The purge commits after this writer rendered the old text.
        let late = write_day(&pool, bot, "2026-12-21", "UTC", || {
            pool.writer
                .transaction(None, |tx| {
                    tx.execute_batch("UPDATE timeline_events SET codec=254,payload_json='{}' WHERE stream_seq=2;
                        INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
                        VALUES('purge_outbox','purge/1','k','history.purge','d','pending')")?;
                    Ok(())
                })
                .unwrap();
        });
        assert!(matches!(late, Err(StoreError::Conflict)));
        assert!(
            fs::read_dir(home.join("diary")).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp"))
        );
        rebuild(&pool, &[bot]).unwrap();
        // The day now has no visible content, so its file is removed.
        assert_eq!(read(&home, "2026-12-21"), None);
    }

    #[test]
    fn cleanup_without_a_verifiable_zone_or_with_the_mirror_off_removes_every_copy() {
        let (dir, pool, home) = setup(true);
        let bot: AgentId = BOT.parse().unwrap();
        mirror(&pool, "2026-12-21", "UTC").unwrap();
        mirror(&pool, "2026-12-20", "UTC").unwrap();
        fs::write(home.join("diary/.zone"), "Not/AZone\n").unwrap();
        rebuild(&pool, &[bot]).unwrap();
        assert_eq!(
            (read(&home, "2026-12-20"), read(&home, "2026-12-21")),
            (None, None)
        );

        mirror(&pool, "2026-12-21", "UTC").unwrap();
        pool.writer
            .transaction(None, |tx| {
                tx.execute("UPDATE agents SET diary_mirror_enabled=0", [])?;
                Ok(())
            })
            .unwrap();
        rebuild(&pool, &[bot]).unwrap();
        assert_eq!(read(&home, "2026-12-21"), None);
        assert_eq!(
            mirror(&pool, "../escape", "UTC").unwrap_err().code,
            ErrorCode::InvalidParams
        );
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside");
            fs::create_dir(&outside).unwrap();
            fs::remove_dir_all(home.join("diary")).unwrap();
            std::os::unix::fs::symlink(&outside, home.join("diary")).unwrap();
            pool.writer
                .transaction(None, |tx| {
                    tx.execute("UPDATE agents SET diary_mirror_enabled=1", [])?;
                    Ok(())
                })
                .unwrap();
            assert!(mirror(&pool, "2026-12-21", "UTC").is_err());
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        }
    }
}
