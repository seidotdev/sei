//! The Markdown files of Bots: every version of them, who may read a shared one, and what a Bot
//! would like its owner to change.
use super::{
    Result, StoreError, StorePool, bots, brief, feed, folder, memory, project::NOW, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    files::{
        self, BotFile, FileChange, FileView, Files, Found, LONGEST, MEMORY, MOST, RULES, Rules,
        SHARED, SOUL, TOPICS,
    },
    id::{AgentId, PhysicalSessionId},
    sanitize::canonical_content_sha256,
    schema::BotRole,
    store::{FeedCard, FileStore, StoreCaller, StoreResult},
};
use serde_json::{Value, json};

const CHANGE: &str = "bot.files";
const NONE: StoreError = StoreError::CannotRun("there is no such file");
pub(super) const CHANGED: StoreError =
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

/// Every version of SOUL.md. It is gone from the one on in which nothing followed another.
const SOULS: &str = "WITH souls AS (
    SELECT from_version AS version,nullif(text,'') AS text,made_at,source_json FROM bot_notes WHERE bot_id=?1 AND ?2 IS NOT NULL AND kind='specialty'
    UNION ALL SELECT until_version,NULL,ended_at,'{}' FROM bot_notes n WHERE bot_id=?1 AND kind='specialty' AND until_version IS NOT NULL
      AND NOT EXISTS(SELECT 1 FROM bot_notes m WHERE m.bot_id=n.bot_id AND m.kind='specialty' AND m.from_version=n.until_version))";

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
pub(super) fn at(
    db: &Connection,
    bot: Option<&str>,
    path: &str,
    version: Option<i64>,
) -> Result<BotFile> {
    if path == MEMORY || path.starts_with(TOPICS) {
        let memory = memory::at(db, bot.unwrap_or_default(), version)?;
        let topic = path
            .strip_prefix(TOPICS)
            .and_then(|p| p.strip_suffix(".md"));
        let text = memory::listing(db, &memory.notes, topic)?;
        return Ok(BotFile {
            version: memory.version,
            text: Some(text).filter(|text| topic.is_none() || !text.is_empty()),
            ..missing(path)
        });
    }
    let sql = match path {
        SOUL => &format!(
            "{SOULS} SELECT version,text,made_at,source_json FROM souls WHERE ?3 IS NULL OR version=?3 ORDER BY version DESC LIMIT 1"
        ),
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
pub(super) fn newest(db: &Connection, bot: Option<&str>) -> Result<Vec<(String, i64, String)>> {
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
    let text = memory::listing(db, &memory.notes, None)?;
    all.push(view(MEMORY.into(), memory.version, &text));
    for topic in memory.topics().keys() {
        let text = memory::listing(db, &memory.notes, Some(topic))?;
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

pub(super) fn write(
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
        let Some(text) = text else {
            return memory::no_specialty(tx, bot);
        };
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
            // Changes in other places of the file fit together.
            let text = match (looked_at(*base), &now.text) {
                (Ok(()), _) => text.clone(),
                (Err(_), Some(newest)) if *base > 0 => at(tx, whose, path, Some(*base))?
                    .text
                    .and_then(|then| diffy::merge(&then, newest, text).ok())
                    .ok_or(CHANGED)?,
                (changed, _) => return changed.and(Err(CHANGED)),
            };
            write(tx, whose, path, Some(&text), &json!({}))?;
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

/// One at a time, so that the owner sees each as it is.
pub(super) fn wish_note(tx: &Transaction<'_>, bot: &str, wish: &memory::Wish) -> Result<()> {
    let waits = tx
        .prepare_cached("SELECT text FROM bot_rule_wishes WHERE bot_id=? AND path=?")?
        .query_row((bot, MEMORY), |r| r.get::<_, String>(0))
        .optional()?;
    match waits {
        Some(same) if same == wish.text => return Ok(()),
        Some(_) => {
            return Err(StoreError::CannotRun(
                "the user has not decided yet about the last note that you asked them about",
            ));
        }
        None => {}
    }
    tx.execute(
        &format!(
            "INSERT INTO bot_rule_wishes(id,bot_id,path,base,text,why,turn_id,project_id,private,result,made_at) VALUES(?,?,?,?,?,'',?,?,?,?,{NOW})"
        ),
        (
            format!("rul_{}", ulid::Ulid::generate()),
            bot,
            MEMORY,
            wish.instead,
            &wish.text,
            &wish.turn,
            wish.project.map(|id| id.to_string()),
            wish.private,
            &wish.result,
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
    if take && path == MEMORY {
        let rest = "SELECT project_id,private,result FROM bot_rule_wishes WHERE id=?";
        let (project, private, result): (Option<String>, bool, Option<String>) =
            tx.query_row(rest, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let project = project.map(|id| id.parse()).transpose();
        let wish = memory::Wish {
            turn,
            text,
            project: project.map_err(|_| StoreError::Reconcile)?,
            private,
            instead: base,
            result,
        };
        memory::granted(tx, &bot, &wish)?;
    } else if take {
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
        "SELECT r.id,r.bot_id,r.path,r.base,r.text,r.why,r.made_at,a.title,r.project_id,r.private,r.result,
           (SELECT text FROM bot_notes n WHERE n.id=r.base AND n.until_version IS NULL),(SELECT p.title FROM projects p WHERE p.id=r.project_id)
         FROM bot_rule_wishes r JOIN agents a ON a.id=r.bot_id
         WHERE a.deleted_at IS NULL AND a.status<>'archived' ORDER BY r.made_at",
    )?;
    let rows = query.query_map([], |r| {
        Ok((
            (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            (r.get::<_, String>(4)?, r.get::<_, String>(5)?),
            (r.get::<_, String>(6)?, r.get::<_, String>(7)?),
            (
                (r.get::<_, Option<String>>(8)?, r.get::<_, bool>(9)?),
                r.get::<_, Option<String>>(10)?,
                (
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                ),
            ),
        ))
    })?;
    let mut cards = Vec::new();
    for row in rows {
        let ((card_id, bot), path, base, (text, why), (created_at, title), of) = row?;
        let ((project, private), result, (now, name)) = of;
        if let (MEMORY, Some(project)) = (path.as_str(), project) {
            cards.push(guess(
                Asks {
                    card_id,
                    bot,
                    title,
                    project,
                    name,
                    text,
                    now,
                    base,
                    private,
                    result,
                },
                created_at,
            ));
            continue;
        }
        if path == MEMORY {
            cards.push(FeedCard {
                card_id,
                kind: "rules".into(),
                version: String::new(),
                needs_you: true,
                title: format!("{title} would like to note something for all of its projects"),
                project_id: None,
                work_item_id: None,
                session_id: None,
                lead: Some(bot),
                options: vec![
                    feed::option("approve", "Note it for all projects", None),
                    feed::option("decline", "Do not note it", None),
                ],
                details: json!({ "path": path, "why": "whoever works with it in another project may see this then", "wanted": text }),
                blocks: 0,
                created_at,
            });
            continue;
        }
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

/// A note about one project that nobody said, or that is other than what the user said.
struct Asks {
    card_id: String,
    bot: String,
    title: String,
    project: String,
    name: Option<String>,
    text: String,
    now: Option<String>,
    base: i64,
    private: bool,
    result: Option<String>,
}

fn guess(asks: Asks, created_at: String) -> FeedCard {
    let (title, name) = (asks.title, asks.name.unwrap_or_default());
    let old = asks.base > 0 && asks.now.is_none();
    let why = match (&asks.result, asks.base) {
        (Some(_), 0) => "work on a Task showed it",
        (Some(_), _) => "work on a Task showed something else than what you said before",
        (None, _) => "nobody said so: it is what the Bot takes to be your wish",
    };
    let who = match asks.private {
        true => "only the Bot goes by it then",
        false => "whoever works on its Tasks in the project is told it then",
    };
    FeedCard {
        card_id: asks.card_id,
        kind: "rules".into(),
        version: String::new(),
        needs_you: true,
        title: format!("{title} would like to go by this in {name} from now on"),
        project_id: asks.project.parse().ok(),
        work_item_id: None,
        session_id: None,
        lead: Some(asks.bot),
        options: vec![
            feed::option(
                "approve",
                "Go by it from now on",
                old.then_some("the note that it would take the place of was changed since"),
            ),
            feed::option("decline", "Do not", None),
        ],
        details: json!({ "path": MEMORY, "why": format!("{why}; {who}"), "now": asks.now,
            "wanted": asks.text, "result": asks.result }),
        blocks: 0,
        created_at,
    }
}

/// Whoever may read the file now, and the newest version of it. What was in it in any version goes.
pub(super) fn all_of(
    db: &Connection,
    bot: Option<AgentId>,
    path: &str,
) -> Result<(i64, u64, Vec<AgentId>)> {
    let id = bot.map(|id| id.to_string());
    let whose = owner(db, id.as_deref(), path)?;
    let (through, there): (Option<i64>, i64) = if of_notes(path) || path == SOUL {
        let bot = whose.unwrap_or_default();
        let sql = "SELECT count(*) FROM bot_notes WHERE bot_id=?1 AND text<>'' AND CASE ?2 WHEN 'SOUL.md' THEN kind='specialty'
             WHEN 'MEMORY.md' THEN kind='note' AND topic IS NULL ELSE kind='note' AND 'memory/'||topic||'.md'=?2 END";
        let there = db.query_row(sql, (bot, path), |r| r.get(0))?;
        (Some(memory::version(db, bot)?), there)
    } else {
        let sql = "SELECT max(version),count(text) FROM bot_files WHERE coalesce(bot_id,'')=coalesce(?1,'') AND path=?2";
        db.query_row(sql, (whose, path), |r| Ok((r.get(0)?, r.get(1)?)))?
    };
    let through = through.filter(|_| there > 0).ok_or(NONE)?;
    let readers = match bot {
        // And who was told its notes for work.
        Some(bot) if of_notes(path) => {
            let which = "n.bot_id=?1 AND n.from_version<=?3 AND CASE ?2 WHEN 'MEMORY.md' THEN n.topic IS NULL ELSE 'memory/'||n.topic||'.md'=?2 END";
            let args = (bot.to_string(), path, through);
            [vec![bot], brief::told_of(db, which, args)?].concat()
        }
        Some(bot) => vec![bot],
        // shortcut: not the Bots that could read it once and no longer can; record every reader if
        // somebody needs their harnesses' records found too.
        None => {
            let mut query =
                db.prepare_cached("SELECT bot_id FROM bot_file_shares WHERE path=? ORDER BY 1")?;
            let rows = query.query_map([path], |r| r.get::<_, String>(0))?;
            let mut readers = Vec::new();
            for id in rows {
                readers.push(id?.parse().map_err(|_| StoreError::Reconcile)?);
            }
            readers
        }
    };
    Ok((through, there.unsigned_abs(), readers))
}

fn of_notes(path: &str) -> bool {
    path == MEMORY || path.starts_with(TOPICS)
}

/// Nothing stays of the file up to this version, but that there were so many.
pub(super) fn erase(
    tx: &Transaction<'_>,
    bot: Option<&str>,
    path: &str,
    through: i64,
) -> Result<()> {
    if of_notes(path) || path == SOUL {
        let bot = bot.ok_or(StoreError::Reconcile)?;
        memory::erase(tx, bot, path, through)?;
    } else {
        tx.execute(
            "UPDATE bot_files SET text=NULL,source_json='{}' WHERE coalesce(bot_id,'')=coalesce(?,'') AND path=? AND version<=?",
            (bot, path, through),
        )?;
        // Whoever looked at the last one cannot write over it any more.
        tx.execute(
            &format!(
                "INSERT INTO bot_files(bot_id,path,version,text,source_json,made_at) SELECT ?1,?2,?3+1,NULL,'{{}}',{NOW}
                 WHERE NOT EXISTS(SELECT 1 FROM bot_files WHERE coalesce(bot_id,'')=coalesce(?1,'') AND path=?2 AND version>?3)
                   AND (?1 IS NULL OR EXISTS(SELECT 1 FROM agents WHERE id=?1))"
            ),
            (bot, path, through),
        )?;
    }
    tx.execute(
        "DELETE FROM bot_rule_wishes WHERE bot_id=? AND path=?",
        (bot, path),
    )?;
    // Each answer has the file as it was then.
    tx.execute(
        "UPDATE rpc_idempotency_receipts SET response_json=NULL
         WHERE kind='rpc' AND state='completed' AND method IN ('bot.change_files','bot.change_memory')",
        [],
    )?;
    folder::purged(tx, bot, path)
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
                SOUL => &format!("{SOULS} SELECT version FROM souls ORDER BY 1"),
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
