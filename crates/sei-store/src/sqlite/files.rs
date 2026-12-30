//! The Markdown files of Bots: every version of them, who may read a shared one, and what a Bot
//! would like its owner to change.
use super::{Result, StoreError, StorePool, bots, feed, memory, project::NOW, session};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    files::{
        self, BotFile, FileChange, FileView, Files, Found, LONGEST, MEMORY, MOST, RULES, Rules,
        SHARED, SOUL, TOPICS,
    },
    id::{AgentId, PhysicalSessionId},
    memory::Memory,
    sanitize::canonical_content_sha256,
    schema::BotRole,
    store::{FeedCard, FileStore, StoreCaller, StoreResult},
};
use serde_json::{Value, json};

const CHANGE: &str = "bot.files";
const NONE: StoreError = StoreError::CannotRun("there is no such file");
const CHANGED: StoreError =
    StoreError::CannotRun("it was changed since you looked at it; look at it again");

/// Whose file it is, if it is there to have.
fn owner<'a>(db: &Connection, bot: Option<&'a str>, path: &str) -> Result<Option<&'a str>> {
    files::named(path).map_err(StoreError::CannotRun)?;
    match (bot, path.starts_with(SHARED)) {
        (None, true) => Ok(None),
        (Some(bot), false) => {
            memory::version(db, bot)?;
            Ok(Some(bot))
        }
        _ => Err(StoreError::CannotRun(
            "a shared file is named shared/…, and belongs to no Bot",
        )),
    }
}

/// Notes as a file, for reading.
fn notes(memory: &Memory, topic: Option<&str>) -> String {
    let notes = memory.notes.iter();
    let notes = notes.filter(|note| note.topic.as_deref() == topic);
    notes
        .map(|note| format!("- {}\n", note.text.replace('\n', "\n  ")))
        .collect()
}

fn missing(path: &str) -> BotFile {
    BotFile {
        path: path.to_owned(),
        version: 0,
        text: None,
        made_at: None,
        source: Value::Null,
    }
}

/// The file as it is now, or as it was in a version. Without any there is version 0.
fn at(db: &Connection, bot: Option<&str>, path: &str, version: Option<i64>) -> Result<BotFile> {
    if path == MEMORY || path.starts_with(TOPICS) {
        let memory = memory::at(db, bot.unwrap_or_default(), version)?;
        let topic = path
            .strip_prefix(TOPICS)
            .and_then(|p| p.strip_suffix(".md"));
        let text = notes(&memory, topic);
        return Ok(BotFile {
            version: memory.version,
            text: Some(text).filter(|text| topic.is_none() || !text.is_empty()),
            ..missing(path)
        });
    }
    let sql = match path {
        SOUL => {
            "SELECT from_version,text,made_at,source_json FROM bot_notes
             WHERE bot_id=?1 AND ?2 IS NOT NULL AND kind='specialty' AND (?3 IS NULL OR from_version=?3) ORDER BY from_version DESC LIMIT 1"
        }
        _ => {
            "SELECT version,text,made_at,source_json FROM bot_files
             WHERE coalesce(bot_id,'')=coalesce(?1,'') AND path=?2 AND (?3 IS NULL OR version=?3) ORDER BY version DESC LIMIT 1"
        }
    };
    let found = db
        .prepare_cached(sql)?
        .query_row((bot, path, version), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?))
        })
        .optional()?;
    match (found, version) {
        (Some((version, text, made_at, source)), _) => Ok(BotFile {
            path: path.to_owned(),
            version,
            text,
            made_at,
            source: serde_json::from_str(&source)?,
        }),
        (None, None) => Ok(missing(path)),
        (None, Some(_)) => Err(StoreError::CannotRun("there is no such version")),
    }
}

/// The version that a Bot was let read, and `None` in it if that is always the newest.
fn shared(db: &Connection, bot: &str, path: &str) -> Result<Option<Option<i64>>> {
    let sql = "SELECT version FROM bot_file_shares WHERE bot_id=? AND path=?";
    Ok(db
        .prepare_cached(sql)?
        .query_row([bot, path], |r| r.get(0))
        .optional()?)
}

/// The file for this Bot, or why it may not have it. A deleted one is gone in every version, also
/// for who was let read just one.
fn readable(
    db: &Connection,
    bot: &str,
    path: &str,
    asked: Option<i64>,
) -> Result<std::result::Result<BotFile, String>> {
    let refused = |why: &str| Ok(Err(why.to_owned()));
    let (whose, only) = match path.starts_with(SHARED) {
        false => (Some(bot), asked),
        true => match shared(db, bot, path)? {
            None => return refused("the owner does not share it with this Bot"),
            Some(Some(only)) if asked.is_some_and(|asked| asked != only) => {
                return refused("the owner shares another version of it");
            }
            Some(only) => (None, only.or(asked)),
        },
    };
    let newest = at(db, whose, path, None)?;
    if newest.text.is_none() {
        return refused(match newest.version {
            0 => "there is no such file",
            _ => "it was deleted",
        });
    }
    match only {
        None => Ok(Ok(newest)),
        Some(only) => match at(db, whose, path, Some(only)) {
            Ok(BotFile { text: None, .. }) | Err(StoreError::CannotRun(_)) => {
                refused("there is no such version")
            }
            found => found.map(Ok),
        },
    }
}

/// What goes before each turn: AGENTS.md with all that it takes in.
fn rules(db: &Connection, bot: &str) -> Result<Rules> {
    let first = at(db, Some(bot), RULES, None)?;
    let Some(text) = first.text else {
        return Ok(Rules::default());
    };
    let first = Found {
        version: first.version,
        text,
    };
    Rules::put_together(RULES, first, &mut |path, version| {
        if path == SOUL || path == MEMORY || path.starts_with(TOPICS) {
            return Ok(Err("the Bot is told of it anyway".into()));
        }
        Ok(readable(db, bot, path, version)?.map(|file| Found {
            version: file.version,
            text: file.text.unwrap_or_default(),
        }))
    })
}

/// The newest version of each file that is not deleted.
fn newest(db: &Connection, bot: Option<&str>) -> Result<Vec<(String, i64, String)>> {
    let mut query = db.prepare_cached(
        "SELECT path,version,text FROM bot_files f WHERE coalesce(bot_id,'')=coalesce(?,'') AND text IS NOT NULL
           AND version=(SELECT max(version) FROM bot_files n WHERE coalesce(n.bot_id,'')=coalesce(f.bot_id,'') AND n.path=f.path)
         ORDER BY path",
    )?;
    let rows = query.query_map([bot], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn view(path: String, version: i64, text: &str) -> FileView {
    FileView {
        description: files::skill(&path)
            .then(|| files::description(text))
            .flatten(),
        path,
        version,
        bytes: text.len(),
        fixed: false,
        newer: None,
        read_by: Vec::new(),
    }
}

fn list(db: &Connection, bot: Option<&str>) -> Result<Files> {
    let own = newest(db, bot)?.into_iter();
    let own = own.map(|(path, version, text)| view(path, version, &text));
    let mut all: Vec<FileView> = own.collect();
    let Some(bot) = bot else {
        for file in &mut all {
            let mut query = db.prepare_cached(
                "SELECT a.slug FROM bot_file_shares s JOIN agents a ON a.id=s.bot_id WHERE s.path=? ORDER BY a.slug",
            )?;
            let rows = query.query_map([&file.path], |r| r.get(0))?;
            file.read_by = rows.collect::<rusqlite::Result<_>>()?;
        }
        return Ok(Files {
            files: all,
            rules: Rules::default(),
        });
    };
    let memory = memory::at(db, bot, None)?;
    if memory.specialty.is_some() {
        let soul = at(db, Some(bot), SOUL, None)?;
        all.push(view(
            SOUL.into(),
            soul.version,
            &soul.text.unwrap_or_default(),
        ));
    }
    all.push(view(MEMORY.into(), memory.version, &notes(&memory, None)));
    for topic in memory.topics().keys() {
        let text = notes(&memory, Some(topic));
        all.push(view(format!("{TOPICS}{topic}.md"), memory.version, &text));
    }
    let mut query =
        db.prepare_cached("SELECT path,version FROM bot_file_shares WHERE bot_id=? ORDER BY path")?;
    let rows = query.query_map([bot], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for row in rows {
        let (path, only): (String, Option<i64>) = row?;
        if let Ok(file) = readable(db, bot, &path, None)? {
            let newest = at(db, None, &path, None)?.version;
            all.push(FileView {
                fixed: only.is_some(),
                newer: Some(newest).filter(|newest| *newest != file.version),
                ..view(path, file.version, &file.text.unwrap_or_default())
            });
        }
    }
    Ok(Files {
        files: all,
        rules: rules(db, bot)?,
    })
}

fn write(
    tx: &Transaction<'_>,
    bot: Option<&str>,
    path: &str,
    text: Option<&str>,
    source: &Value,
) -> Result<()> {
    if text.is_some_and(|text| text.len() > LONGEST) {
        return Err(StoreError::CannotRun(
            "a file has at most 32,000 bytes; make several of it",
        ));
    }
    if text.is_some_and(|text| text.trim().is_empty()) {
        return Err(StoreError::CannotRun(
            "there is nothing in it; delete the file if you do not want it",
        ));
    }
    if path == SOUL {
        let bot = bot.unwrap_or_default();
        if bots::view(tx, bot)?.role != BotRole::Specialist {
            return Err(StoreError::CannotRun(
                "what this Bot is for is fixed; say in AGENTS.md how it works",
            ));
        }
        let text = text.ok_or(StoreError::CannotRun(
            "a Bot needs to know what it is for; write something else",
        ))?;
        if text.len() > bots::TEXT {
            return Err(StoreError::CannotRun("that is too long for SOUL.md"));
        }
        return memory::specialty(tx, bot, text.trim(), source);
    }
    let now = at(tx, bot, path, None)?;
    if now.text.as_deref() == text {
        return Ok(());
    }
    if now.text.is_none() {
        let there = newest(tx, bot)?;
        if there.len() as i64 >= MOST {
            return Err(StoreError::CannotRun("there are 200 files already"));
        }
        // On most Macs and on Windows these would be one file.
        let same = |(other, ..): &(String, i64, String)| other.eq_ignore_ascii_case(path);
        if there.iter().any(same) {
            return Err(StoreError::CannotRun(
                "there is a file whose name only differs in capitals",
            ));
        }
    }
    tx.execute(
        &format!("INSERT INTO bot_files(bot_id,path,version,text,source_json,made_at) VALUES(?,?,?,?,?,{NOW})"),
        (bot, path, now.version + 1, text, source.to_string()),
    )?;
    Ok(())
}

fn change(
    tx: &Transaction<'_>,
    by: &StoreCaller,
    key: &str,
    bot: Option<AgentId>,
    path: &str,
    change: &FileChange,
) -> Result<BotFile> {
    let caller = session::caller_key(tx, by)?;
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let bot = bot.map(|id| id.to_string());
    let bot = bot.as_deref();
    let digest = canonical_content_sha256(&json!({ "bot_id": bot, "path": path, "do": change }))?;
    let shares = matches!(change, FileChange::Share { .. } | FileChange::Unshare);
    let whose = match shares {
        false => owner(tx, bot, path)?,
        true => {
            memory::version(tx, bot.unwrap_or_default())?;
            owner(tx, None, path)?
        }
    };
    if session::prior_receipt(tx, &caller, key, CHANGE, &digest)?.is_some() {
        return at(tx, whose, path, None);
    }
    if !shares && (path == MEMORY || path.starts_with(TOPICS)) {
        return Err(StoreError::CannotRun(
            "its notes are changed one by one, with `sei bot memory`",
        ));
    }
    let now = at(tx, whose, path, None)?;
    let looked_at = |base: i64| match base == now.version {
        true => Ok(()),
        false => Err(CHANGED),
    };
    match change {
        FileChange::Write { text, base } => {
            looked_at(*base)?;
            write(tx, whose, path, Some(text), &json!({}))?;
        }
        FileChange::Delete { base } => {
            looked_at(*base)?;
            now.text.as_ref().ok_or(NONE)?;
            write(tx, whose, path, None, &json!({}))?;
        }
        FileChange::Restore { version, base } => {
            looked_at(*base)?;
            let then = at(tx, whose, path, Some(*version))?;
            let text = then.text.ok_or(StoreError::CannotRun(
                "the file was deleted in that version; name an earlier one",
            ))?;
            write(
                tx,
                whose,
                path,
                Some(&text),
                &json!({ "restored": version }),
            )?;
        }
        FileChange::Share { version } => {
            now.text.as_ref().ok_or(NONE)?;
            if let Some(version) = version {
                at(tx, None, path, Some(*version))?.text.ok_or(NONE)?;
            } else if files::skill(path) {
                return Err(StoreError::CannotRun(
                    "a skill is shared in the one version that you looked at; name it",
                ));
            }
            tx.execute(
                &format!(
                    "INSERT INTO bot_file_shares(bot_id,path,version,given_at) VALUES(?,?,?,{NOW})
                     ON CONFLICT(bot_id,path) DO UPDATE SET version=excluded.version,given_at=excluded.given_at"
                ),
                (bot, path, version),
            )?;
        }
        FileChange::Unshare => {
            let gone = tx.execute(
                "DELETE FROM bot_file_shares WHERE bot_id=? AND path=?",
                (bot, path),
            )?;
            if gone == 0 {
                return Err(StoreError::CannotRun("it is not shared with that Bot"));
            }
        }
    }
    session::receipt(tx, &caller, key, CHANGE, &digest, &path)?;
    at(tx, whose, path, None)
}

fn wish(tx: &Transaction<'_>, turn: &str, path: &str, text: &str, why: &str) -> Result<()> {
    let bot = bots::speaking(tx, turn)?;
    if ![RULES, SOUL].contains(&path) {
        return Err(StoreError::CannotRun(
            "you can suggest a change of AGENTS.md or of SOUL.md",
        ));
    }
    let most = if path == SOUL { bots::TEXT } else { LONGEST };
    if text.trim().is_empty() || text.len() > most || why.trim().is_empty() || why.len() > 1_000 {
        return Err(StoreError::CannotRun(
            "give the whole new text of the file, and in a few words why",
        ));
    }
    let now = at(tx, Some(&bot), path, None)?;
    if now.text.as_deref() == Some(text) {
        return Err(StoreError::CannotRun("that is what the file says already"));
    }
    tx.execute(
        &format!(
            "INSERT INTO bot_rule_wishes(id,bot_id,path,base,text,why,turn_id,made_at) VALUES(?,?,?,?,?,?,?,{NOW})
             ON CONFLICT(bot_id,path) DO UPDATE SET id=excluded.id,base=excluded.base,text=excluded.text,why=excluded.why,
               turn_id=excluded.turn_id,made_at=excluded.made_at"
        ),
        (
            format!("rul_{}", ulid::Ulid::generate()),
            &bot,
            path,
            now.version,
            text,
            why.trim(),
            turn,
        ),
    )?;
    Ok(())
}

fn answer(tx: &Transaction<'_>, id: &str, take: bool) -> Result<()> {
    let sql = "SELECT bot_id,path,base,text,turn_id FROM bot_rule_wishes WHERE id=?";
    let wish: Option<(String, String, i64, String, String)> = tx
        .query_row(sql, [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    // A later suggestion for the same file has another ID.
    let (bot, path, base, text, turn) = wish.ok_or(CHANGED)?;
    if take {
        if at(tx, Some(&bot), &path, None)?.version != base {
            return Err(CHANGED);
        }
        write(
            tx,
            Some(&bot),
            &path,
            Some(&text),
            &json!({ "suggested_in": turn }),
        )?;
    }
    tx.execute("DELETE FROM bot_rule_wishes WHERE id=?", [id])?;
    Ok(())
}

/// What Bots would like changed in their rules.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut query = db.prepare_cached(
        "SELECT r.id,r.bot_id,r.path,r.base,r.text,r.why,r.made_at,a.title FROM bot_rule_wishes r JOIN agents a ON a.id=r.bot_id
         WHERE a.deleted_at IS NULL AND a.status<>'archived' ORDER BY r.made_at",
    )?;
    let rows = query.query_map([], |r| {
        Ok((
            (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            (r.get::<_, String>(4)?, r.get::<_, String>(5)?),
            (r.get::<_, String>(6)?, r.get::<_, String>(7)?),
        ))
    })?;
    let mut cards = Vec::new();
    for row in rows {
        let ((card_id, bot), path, base, (text, why), (created_at, title)) = row?;
        let now = at(db, Some(&bot), &path, None)?;
        let old = (now.version != base).then_some("the file was changed since it suggested this");
        cards.push(FeedCard {
            card_id,
            kind: "rules".into(),
            version: String::new(),
            needs_you: true,
            title: format!("{title} suggests a change of its {path}"),
            project_id: None,
            work_item_id: None,
            session_id: None,
            lead: Some(bot),
            options: vec![
                feed::option("approve", "Change it", old),
                feed::option("decline", "Leave it as it is", None),
            ],
            details: json!({ "path": path, "why": why, "now": now.text, "wanted": text }),
            blocks: 0,
            created_at,
        });
    }
    Ok(cards)
}

/// Nothing stays of what a Bot suggested in this turn. What its owner took over is the owner's.
pub(super) fn forget(tx: &Transaction<'_>, agent: &str, turn: Option<&str>) -> Result<()> {
    tx.execute(
        "DELETE FROM bot_rule_wishes WHERE turn_id=?2 OR ?2 IS NULL AND bot_id=?1",
        (agent, turn),
    )?;
    Ok(())
}

impl FileStore for StorePool {
    async fn files(&self, bot: Option<AgentId>) -> StoreResult<Files> {
        self.reading(move |db| list(db, bot.map(|id| id.to_string()).as_deref()))
            .await
    }

    async fn file(
        &self,
        bot: Option<AgentId>,
        path: &str,
        version: Option<i64>,
    ) -> StoreResult<BotFile> {
        let path = path.to_owned();
        self.reading(move |db| {
            let bot = bot.map(|id| id.to_string());
            let whose = owner(db, bot.as_deref(), &path)?;
            at(db, whose, &path, version)
        })
        .await
    }

    async fn file_history(&self, bot: Option<AgentId>, path: &str) -> StoreResult<Vec<BotFile>> {
        let path = path.to_owned();
        self.reading(move |db| {
            let bot = bot.map(|id| id.to_string());
            let whose = owner(db, bot.as_deref(), &path)?;
            if path == MEMORY || path.starts_with(TOPICS) {
                return Err(StoreError::CannotRun(
                    "`sei bot memory history` shows every note there was",
                ));
            }
            let sql = match path.as_str() {
                SOUL => "SELECT from_version FROM bot_notes WHERE bot_id=?1 AND ?2 IS NOT NULL AND kind='specialty' ORDER BY 1",
                _ => "SELECT version FROM bot_files WHERE coalesce(bot_id,'')=coalesce(?1,'') AND path=?2 ORDER BY 1",
            };
            let mut query = db.prepare_cached(sql)?;
            let rows = query.query_map((whose, &path), |r| r.get(0))?;
            rows.map(|version| at(db, whose, &path, Some(version?))).collect()
        })
        .await
    }

    async fn change_file(
        &self,
        caller: &StoreCaller,
        key: &str,
        bot: Option<AgentId>,
        path: &str,
        change: &FileChange,
    ) -> StoreResult<BotFile> {
        let (caller, key) = (caller.clone(), key.to_owned());
        let (path, change) = (path.to_owned(), change.clone());
        self.queued(move |tx| self::change(tx, &caller, &key, bot, &path, &change))
            .await
    }

    async fn open_file(&self, turn: PhysicalSessionId, path: &str) -> StoreResult<BotFile> {
        let path = path.to_owned();
        self.queued(move |tx| {
            files::named(&path).map_err(StoreError::CannotRun)?;
            let bot = bots::speaking(tx, &turn.to_string())?;
            if path == MEMORY || path.starts_with(TOPICS) {
                return Err(StoreError::CannotRun("`sei_recall` has your notes"));
            }
            readable(tx, &bot, &path, None)?.map_err(StoreError::Refused)
        })
        .await
    }

    async fn suggest_rules(
        &self,
        turn: PhysicalSessionId,
        path: &str,
        text: &str,
        why: &str,
    ) -> StoreResult<()> {
        let (path, text, why) = (path.to_owned(), text.to_owned(), why.to_owned());
        self.queued(move |tx| wish(tx, &turn.to_string(), &path, &text, &why))
            .await
    }

    async fn answer_rules(&self, id: &str, take: bool) -> StoreResult<()> {
        let id = id.to_owned();
        self.queued(move |tx| answer(tx, &id, take)).await
    }
}
