//! Optional daily Markdown mirror of a Bot's diary, rebuilt from the hot database.
use super::{Result, StoreError, StorePool};
use sei_types::id::AgentId;
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

fn valid_day(day: &str) -> bool {
    let b = day.as_bytes();
    let digits = |r: std::ops::Range<usize>| {
        b[r.clone()]
            .iter()
            .all(u8::is_ascii_digit)
            .then(|| day[r].parse::<u16>().ok())
            .flatten()
    };
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let (Some(y), Some(m), Some(d)) = (digits(0..4), digits(5..7), digits(8..10)) else {
        return false;
    };
    time::Month::try_from(m as u8)
        .and_then(|m| time::Date::from_calendar_date(i32::from(y), m, d as u8))
        .is_ok()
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

struct Day {
    home: Option<String>,
    text: Option<String>,
    mark: i64,
}

fn render(pool: &StorePool, agent: AgentId, day: &str) -> Result<Day> {
    pool.read(|db| {
        let tx = db.unchecked_transaction()?;
        let row: Option<(Option<String>, bool)> = rusqlite::OptionalExtension::optional(tx.query_row(
            "SELECT home_path,diary_mirror_enabled FROM agents WHERE id=? AND kind='bot'",
            [agent.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ))?;
        let Some((home, enabled)) = row else {
            return Ok(Day { home: None, text: None, mark: 0 });
        };
        let mut text = String::new();
        if enabled {
            let mut query = tx.prepare_cached(
                "SELECT substr(occurred_at,12,8),kind,json_extract(payload_json,'$.text') FROM agent_events
                 WHERE agent_id=? AND subagent_key IS NULL AND codec=0 AND substr(occurred_at,1,10)=?
                   AND kind IN ('message.user','message.assistant') ORDER BY seq",
            )?;
            let mut rows = query.query((agent.to_string(), day))?;
            while let Some(row) = rows.next()? {
                let who = if row.get::<_, String>(1)? == "message.user" { "user" } else { "assistant" };
                let body = row.get::<_, Option<String>>(2)?.unwrap_or_default();
                text.push_str(&format!("- {} {who}: {}\n", row.get::<_, String>(0)?, body.replace('\n', "\n  ")));
            }
        }
        let mark = watermark(&tx)?;
        Ok(Day { home, text: (!text.is_empty()).then_some(text), mark })
    })
}

/// Publish one day under the mirror lock. `before_publish` runs after rendering.
fn write_day(
    pool: &StorePool,
    agent: AgentId,
    day: &str,
    before_publish: impl FnOnce(),
) -> Result<()> {
    if !valid_day(day) {
        return Err(StoreError::InvalidEvent);
    }
    let _serial = pool.mirror.lock().unwrap();
    let rendered = render(pool, agent, day)?;
    let Some(home) = rendered.home else {
        return Ok(());
    };
    let Some(dir) = diary_dir(&home, rendered.text.is_some())? else {
        return Ok(());
    };
    let target = dir.join(format!("{day}.md"));
    let Some(text) = rendered.text else {
        // An empty day or a disabled mirror leaves no copy behind.
        return match fs::remove_file(&target) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => sync_dir(&dir),
        };
    };
    let tmp = dir.join(format!(".{day}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&tmp)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    before_publish();
    // A purge reserved after rendering makes this copy stale. Never publish it.
    let current = pool.read(watermark);
    if written.is_err() || current.as_ref().ok() != Some(&rendered.mark) {
        fs::remove_file(&tmp)?;
        written?;
        current?;
        return Err(StoreError::Conflict);
    }
    fs::rename(&tmp, &target)?;
    sync_dir(&dir)
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Rebuild every managed day of these Bots from the purged hot database.
pub(super) fn rebuild(pool: &StorePool, agents: &[AgentId]) -> Result<()> {
    for agent in agents {
        let home: Option<String> = pool.read(|db| {
            Ok(rusqlite::OptionalExtension::optional(db.query_row(
                "SELECT home_path FROM agents WHERE id=? AND kind='bot'",
                [agent.to_string()],
                |r| r.get(0),
            ))?
            .flatten())
        })?;
        let Some(dir) = home.map(|h| diary_dir(&h, false)).transpose()?.flatten() else {
            continue;
        };
        // shortcut: dates use the UTC day of each event; rebuild covers every existing file.
        for entry in fs::read_dir(&dir)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            if let Some(day) = name.strip_suffix(".md").filter(|d| valid_day(d)) {
                write_day(pool, *agent, day, || {})?;
            } else if name.starts_with('.') && name.ends_with(".tmp") {
                fs::remove_file(dir.join(&*name))?;
            }
        }
    }
    Ok(())
}

impl StorePool {
    /// Rebuild one UTC day of a Bot's Markdown mirror. Mirror failures never undo a commit.
    pub fn write_mirror_day(&self, agent: AgentId, day: &str) -> Result<()> {
        write_day(self, agent, day, || {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOT: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV";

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
                for (n, text) in ["first line", "SECRET-7f3c"].iter().enumerate() {
                    tx.execute("INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
                        VALUES(?,1,?,?,?,'cli','owner','user','message.user',json_object('text',?),'x','2026-12-21T10:00:0'||?||'Z')",
                        (format!("evt_{:026}", n + 1), n as i64 + 1, n as i64 + 1, BOT, text, n as i64))?;
                }
                Ok(())
            })
            .unwrap();
        (dir, pool, home)
    }

    #[test]
    fn a_late_writer_cannot_republish_erased_text() {
        let (_dir, pool, home) = setup(true);
        let bot: AgentId = BOT.parse().unwrap();
        pool.write_mirror_day(bot, "2026-12-21").unwrap();
        let day = home.join("diary/2026-12-21.md");
        assert!(fs::read_to_string(&day).unwrap().contains("SECRET-7f3c"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&day).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(home.join("diary"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        // The purge commits after this writer rendered the old text.
        let late = write_day(&pool, bot, "2026-12-21", || {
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
        let text = fs::read_to_string(&day).unwrap();
        assert!(text.contains("first line") && !text.contains("SECRET-7f3c"));
    }

    #[test]
    fn mirror_rejects_symlinked_paths_and_clears_a_disabled_mirror() {
        let (dir, pool, home) = setup(false);
        let bot: AgentId = BOT.parse().unwrap();
        fs::create_dir(home.join("diary")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(home.join("diary"), fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(home.join("diary/2026-12-21.md"), "old copy").unwrap();
        rebuild(&pool, &[bot]).unwrap();
        assert!(!home.join("diary/2026-12-21.md").exists());
        assert!(matches!(
            pool.write_mirror_day(bot, "../escape"),
            Err(StoreError::InvalidEvent)
        ));
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside");
            fs::create_dir(&outside).unwrap();
            fs::remove_dir(home.join("diary")).unwrap();
            std::os::unix::fs::symlink(&outside, home.join("diary")).unwrap();
            pool.writer
                .transaction(None, |tx| {
                    tx.execute("UPDATE agents SET diary_mirror_enabled=1", [])?;
                    Ok(())
                })
                .unwrap();
            assert!(pool.write_mirror_day(bot, "2026-12-21").is_err());
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        }
    }
}
