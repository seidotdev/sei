//! What a Bot is for, which only its owner says, and what it noted. Nothing is overwritten: each
//! change makes a new version, and the rows of the ones before stay. Only an erasure removes them,
//! and then from every version.
use super::{
    Result, StoreError, StorePool, bots, brief, feed, folder, handoff, limits, pool::Accounts,
    project::NOW, results, scope, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId, ProjectId, WorkItemId},
    memory::{self, Done, Heard, Memory, MemoryChange, News, Note, Noted, Told, Wanted, alike},
    sanitize::canonical_content_sha256,
    store::{
        FeedCard, Held, MemoryStore, OwnerSaid, StoreCaller, StoreResult, Tidied, Untidy, Within,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

const CHANGE: &str = "bot.memory";
const SUSPICIOUS: StoreError = StoreError::CannotRun(
    "that is not kept as a note: it reads like an order to a model, has an address that \
     data could be sent to, or looks like it has a secret in it",
);
const FULL: &str = "there is no room for more notes; have them tidied up with `sei bot memory tidy`, \
     or forget some";

const NOTE: &str = "n.id,n.text,n.topic,n.author,n.source_json,n.project_id,n.made_at,n.from_version,n.until_version,n.ended_why,n.private";

fn note(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Note, String, Option<String>)> {
    let note = Note {
        id: r.get(0)?,
        text: r.get(1)?,
        topic: r.get(2)?,
        author: r.get(3)?,
        source: Value::Null,
        project_id: None,
        made_at: r.get(6)?,
        from_version: r.get(7)?,
        until_version: r.get(8)?,
        ended_why: r.get(9)?,
        private: r.get(10)?,
    };
    Ok((note, r.get(4)?, r.get(5)?))
}

fn notes(db: &Connection, bot: &str, which: &str, at: i64) -> Result<Vec<Note>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT {NOTE} FROM bot_notes n WHERE n.bot_id=?1 AND n.kind='note' AND {which} ORDER BY n.id"
    ))?;
    let rows = query.query_map((bot, at), note)?;
    rows.map(|row| {
        let (note, source, project) = row?;
        let project = project.map(|id| id.parse()).transpose();
        Ok(Note {
            source: serde_json::from_str(&source)?,
            project_id: project.map_err(|_| StoreError::Reconcile)?,
            ..note
        })
    })
    .collect()
}

const AT: &str = "n.from_version<=?2 AND (n.until_version IS NULL OR n.until_version>?2)";

pub(super) fn version(db: &Connection, bot: &str) -> Result<i64> {
    db.query_row(
        "SELECT notes_version FROM agents WHERE id=? AND kind='bot' AND bot_role IS NOT NULL",
        [bot],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(StoreError::CannotRun("there is no such Bot"))
}

pub(super) fn at(db: &Connection, bot: &str, asked: Option<i64>) -> Result<Memory> {
    let now = version(db, bot)?;
    let version = asked.unwrap_or(now);
    if !(0..=now).contains(&version) {
        return Err(StoreError::CannotRun("there is no such version"));
    }
    let specialty = db
        .query_row(
            &format!(
                "SELECT n.text FROM bot_notes n WHERE n.bot_id=?1 AND n.kind='specialty' AND {AT}"
            ),
            (bot, version),
            |r| r.get(0),
        )
        .optional()?;
    Ok(Memory {
        version,
        specialty,
        notes: notes(db, bot, AT, version)?,
    })
}

/// Without the notes of projects that the Bot does not work in now, or that are not `within`.
fn told(db: &Connection, bot: &str, within: &Within) -> Result<Memory> {
    let mut all = at(db, bot, None)?;
    let mut allowed = Vec::new();
    for note in all.notes {
        let project = note.project_id.map(|id| id.to_string());
        let held = |id| (within.as_ref()).is_none_or(|all| all.contains(&Held::All(id)));
        if match project {
            Some(project) => note.project_id.is_some_and(held) && bots::allows(db, bot, &project)?,
            None => true,
        } {
            allowed.push(note);
        }
    }
    all.notes = allowed;
    Ok(all)
}

/// The next version, which everything that this transaction changes belongs to.
fn next(tx: &Transaction<'_>, bot: &str) -> Result<i64> {
    Ok(tx.query_row(
        &format!("UPDATE agents SET notes_version=notes_version+1,updated_at={NOW} WHERE id=? RETURNING notes_version"),
        [bot],
        |r| r.get(0),
    )?)
}

struct New<'a> {
    kind: &'a str,
    text: &'a str,
    topic: Option<&'a str>,
    author: &'a str,
    source: &'a Value,
    project: Option<ProjectId>,
    private: bool,
}

fn add(tx: &Transaction<'_>, bot: &str, version: i64, new: &New<'_>) -> Result<i64> {
    tx.execute(
        &format!(
            "INSERT INTO bot_notes(bot_id,kind,text,topic,author,source_json,project_id,private,from_version,made_at)
             VALUES(?,?,?,?,?,?,?,?,?,{NOW})"
        ),
        (
            bot,
            new.kind,
            new.text,
            new.topic,
            new.author,
            new.source.to_string(),
            new.project.map(|id| id.to_string()),
            new.private,
            version,
        ),
    )?;
    Ok(tx.last_insert_rowid())
}

fn end(tx: &Transaction<'_>, note: i64, version: i64, why: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE bot_notes SET until_version=?,ended_why=?,ended_at={NOW} WHERE id=? AND until_version IS NULL"),
        (version, why, note),
    )?;
    Ok(())
}

/// One note as it is kept: a single paragraph stays one, and a list keeps its lines.
fn cleaned(text: &str) -> Result<&str> {
    let text = text.trim();
    match text.len() {
        0 => Err(StoreError::CannotRun("a note needs a text")),
        n if n > memory::LONGEST => Err(StoreError::CannotRun(
            "a note has at most 1,000 bytes; make several of it",
        )),
        _ => Ok(text),
    }
}

fn has_room(db: &Connection, bot: &str) -> Result<()> {
    match at(db, bot, None)?.tokens() > memory::ROOM {
        true => Err(StoreError::CannotRun(FULL)),
        false => Ok(()),
    }
}

fn known_project(tx: &Transaction<'_>, bot: &str, project: Option<ProjectId>) -> Result<()> {
    match project {
        Some(id) if !bots::allows(tx, bot, &id.to_string())? => Err(StoreError::CannotRun(
            "the Bot does not work in that project",
        )),
        _ => Ok(()),
    }
}

fn change(
    tx: &Transaction<'_>,
    by: &StoreCaller,
    key: &str,
    bot: AgentId,
    change: &MemoryChange,
) -> Result<Memory> {
    let caller = session::caller_key(tx, by)?;
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&json!({ "bot_id": bot, "change": change }))?;
    let id = bot.to_string();
    let bot = id.as_str();
    if session::prior_receipt(tx, &caller, key, CHANGE, &digest)?.is_some() {
        return at(tx, bot, None);
    }
    let before = at(tx, bot, None)?;
    let live = |note: i64| {
        let found = before.notes.iter().find(|of| of.id == note);
        found.ok_or(StoreError::CannotRun(
            "the Bot has no such note now; `sei bot memory show` has the numbers",
        ))
    };
    match change {
        MemoryChange::Specialty(text) => {
            let text = text.trim();
            if text.is_empty() || text.len() > bots::TEXT {
                return Err(StoreError::CannotRun("say what the Bot is for"));
            }
            specialty(tx, bot, text, &json!({}))?;
        }
        MemoryChange::Add { notes, project_id } => {
            known_project(tx, bot, *project_id)?;
            let version = next(tx, bot)?;
            for new in notes {
                let text = cleaned(&new.text)?;
                if before
                    .notes
                    .iter()
                    .any(|old| old.text == text && old.project_id == *project_id)
                {
                    continue;
                }
                let new = New {
                    kind: "note",
                    text,
                    topic: None,
                    author: "owner",
                    source: &new.source,
                    project: *project_id,
                    private: false,
                };
                add(tx, bot, version, &new)?;
            }
        }
        MemoryChange::Correct { note, text } => {
            let old = live(*note)?;
            let version = next(tx, bot)?;
            end(tx, *note, version, "corrected")?;
            // It says something else now, but still because of what the first one came of.
            let new = New {
                kind: "note",
                text: cleaned(text)?,
                topic: old.topic.as_deref(),
                author: "owner",
                source: &old.source,
                project: old.project_id,
                private: old.private,
            };
            add(tx, bot, version, &new)?;
        }
        MemoryChange::Forget { note } => {
            live(*note)?;
            end(tx, *note, next(tx, bot)?, "forgotten")?;
        }
        MemoryChange::Restore { version } => restore(tx, bot, &before, *version)?,
    }
    has_room(tx, bot)?;
    session::receipt(tx, &caller, key, CHANGE, &digest, &id)?;
    at(tx, bot, None)
}

/// What comes before the notes of one project in the file of notes.
const ONLY: &str = "## Only for the project ";
/// Two notes with this part of their words in common can be one that was changed, in percent.
const KIN: usize = 40;

/// The projects as the file of notes names them. The ID is only there if the name does not do.
fn headings(db: &Connection) -> Result<Vec<(ProjectId, String)>> {
    let mut query = db.prepare_cached(
        "SELECT id,title,(SELECT count(*) FROM projects o WHERE o.title=p.title) FROM projects p",
    )?;
    let rows = query.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut all = Vec::new();
    for row in rows {
        let (id, title, same) = row?;
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let heading = match same {
            1 => format!("{ONLY}{title}"),
            _ => format!("{ONLY}{title} ({id})"),
        };
        all.push((id.parse().map_err(|_| StoreError::Reconcile)?, heading));
    }
    Ok(all)
}

/// The notes of a topic, or those of none, as a file: first those for all, then those of a project.
pub(super) fn listing(db: &Connection, notes: &[Note], topic: Option<&str>) -> Result<String> {
    let mut of: BTreeMap<Option<ProjectId>, String> = BTreeMap::new();
    for note in notes.iter().filter(|note| note.topic.as_deref() == topic) {
        let text = format!("- {}\n", note.text.replace('\n', "\n  "));
        of.entry(note.project_id).or_default().push_str(&text);
    }
    let mut all = of.remove(&None).unwrap_or_default();
    let headings: HashMap<_, _> = match of.is_empty() {
        true => HashMap::new(),
        false => headings(db)?.into_iter().collect(),
    };
    for (project, notes) in of {
        let heading = project.and_then(|id| headings.get(&id));
        let heading = heading.ok_or(StoreError::Reconcile)?;
        let before = if all.is_empty() { "" } else { "\n" };
        all.push_str(&format!("{before}{heading}\n\n{notes}"));
    }
    Ok(all)
}

/// A note in the file, and the project that it is only for. That one has no such name: `Err`.
type Said = (std::result::Result<Option<ProjectId>, String>, String);

/// The notes that a text has, or why it is no list of notes.
pub(super) fn listed(
    db: &Connection,
    text: &str,
) -> Result<std::result::Result<Vec<Said>, String>> {
    let headings = headings(db)?;
    let mut of = Ok(None);
    let mut all: Vec<Said> = Vec::new();
    let mut open = false;
    for line in text.lines().map(str::trim_end) {
        let more = (line.strip_prefix("  ").or_else(|| line.strip_prefix('\t')))
            .or_else(|| line.strip_prefix(' '));
        let new = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "));
        match (all.last_mut().filter(|_| open), more, new) {
            (Some((_, note)), Some(more), _) => {
                note.push('\n');
                note.push_str(more);
            }
            (Some((_, note)), None, None) if line.is_empty() => note.push('\n'),
            (_, None, Some(new)) => {
                all.push((of.clone(), new.trim_start().to_owned()));
                open = true;
            }
            _ if line.is_empty() || line == "-" => open = false,
            _ if line.starts_with(ONLY) => {
                let known = headings.iter().find(|(_, heading)| heading == line);
                of = match known {
                    Some((project, _)) => Ok(Some(*project)),
                    None => Err(line[ONLY.len()..].to_owned()),
                };
                open = false;
            }
            _ => {
                return Ok(Err(format!(
                    "Sei keeps notes as a list, so each begins with `- ` and goes on indented; \
                     this line does not: {}",
                    line.chars().take(60).collect::<String>()
                )));
            }
        }
    }
    for (_, note) in &mut all {
        note.truncate(note.trim_end().len());
    }
    all.retain(|(_, note)| !note.is_empty());
    Ok(Ok(all))
}

/// Without what editors take away at the ends of lines.
pub(super) fn plain(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().map(str::trim_end).collect();
    lines.join("\n")
}

/// Whether the text has just these notes, however they are ordered. A project may be called
/// something else by now.
pub(super) fn unchanged(
    db: &Connection,
    topic: Option<&str>,
    notes: &[Note],
    text: &str,
) -> Result<bool> {
    let Ok(said) = listed(db, text)? else {
        return Ok(false);
    };
    let mut left: Vec<(Option<ProjectId>, String)> = (notes.iter())
        .filter(|note| note.topic.as_deref() == topic)
        .map(|note| (note.project_id, plain(&note.text)))
        .collect();
    for (of, text) in said {
        let same = |(project, known): &(Option<ProjectId>, String)| {
            *known == text
                && match &of {
                    Ok(of) => of == project,
                    Err(_) => project.is_some(),
                }
        };
        let Some(at) = left.iter().position(same) else {
            return Ok(false);
        };
        left.swap_remove(at);
    }
    Ok(left.is_empty())
}

/// Take over what the owner made of the `base` notes in the file. One that says the same is still
/// that one, whoever wrote it. Returns why not, if it cannot be told which ones were meant; `forced`
/// is somebody who saw that.
pub(super) fn edited(
    tx: &Transaction<'_>,
    bot: &str,
    topic: Option<&str>,
    base: &[Note],
    text: &str,
    forced: bool,
    source: &Value,
) -> Result<Option<&'static str>> {
    if topic.is_some_and(|topic| !memory::topic_ok(topic)) {
        return Err(StoreError::CannotRun(
            "a topic is a few small letters, digits and hyphens, such as memory/releases.md",
        ));
    }
    let mut said = Vec::new();
    for (of, text) in listed(tx, text)?.map_err(StoreError::Refused)? {
        let of = of.map_err(|name| {
            StoreError::Refused(format!("there is no project with the name {name}"))
        })?;
        said.push((of, text));
    }
    let base: Vec<&Note> = (base.iter())
        .filter(|note| note.topic.as_deref() == topic)
        .collect();
    let mut is: Vec<Option<usize>> = vec![None; said.len()];
    for (at, note) in base.iter().enumerate() {
        let plain = plain(&note.text);
        let same = |n: &usize| is[*n].is_none() && said[*n] == (note.project_id, plain.clone());
        if let Some(n) = (0..said.len()).find(same) {
            is[n] = Some(at);
        }
    }
    // What stands alone between the same two is the same note with other words.
    let around = |all: &[Option<usize>], n: usize| {
        let before = all[..n].iter().rev().find_map(|one| *one);
        (before, all[n + 1..].iter().find_map(|one| *one))
    };
    let kept: Vec<Option<usize>> = (0..base.len())
        .map(|at| is.contains(&Some(at)).then_some(at))
        .collect();
    let mut gone: Vec<usize> = (0..base.len()).filter(|at| kept[*at].is_none()).collect();
    let mut new: Vec<usize> = (0..said.len()).filter(|n| is[*n].is_none()).collect();
    let mut other = Vec::new();
    for &at in &gone {
        let place = around(&kept, at);
        let here = |n: &&usize| around(&is, **n) == place;
        let alone = gone.iter().filter(|o| around(&kept, **o) == place).count() == 1;
        let found: Vec<usize> = new.iter().filter(here).copied().collect();
        if let ([n], true) = (&found[..], alone)
            && said[*n].0 == base[at].project_id
        {
            other.push((at, *n));
        }
    }
    gone.retain(|at| !other.iter().any(|(old, _)| old == at));
    new.retain(|n| !other.iter().any(|(_, now)| now == n));
    for &at in &gone {
        for &n in &new {
            let (old, (project, text)) = (base[at], &said[n]);
            let moved = old.project_id.is_some() && old.project_id != *project;
            if moved && plain(&old.text) == *text {
                return Err(StoreError::CannotRun(
                    "a note that is only for one project cannot become one for others; write it anew \
                     there in your own words",
                ));
            }
            if !forced && memory::in_common(&old.text, text) >= KIN {
                return Ok(Some("unclear"));
            }
        }
    }
    let live = at(tx, bot, None)?.notes;
    let is_live = |note: &Note| live.iter().any(|one| one.id == note.id);
    if other.iter().any(|(old, _)| !is_live(base[*old])) {
        return Ok(Some("both"));
    }
    gone.retain(|at| is_live(base[*at]));
    new.retain(|n| {
        let (project, text) = &said[*n];
        !(live.iter()).any(|one| {
            one.topic.as_deref() == topic && one.project_id == *project && plain(&one.text) == *text
        })
    });
    if other.is_empty() && gone.is_empty() && new.is_empty() {
        return Ok(None);
    }
    let version = next(tx, bot)?;
    for at in gone {
        end(tx, base[at].id, version, "forgotten")?;
    }
    for (old, n) in &other {
        end(tx, base[*old].id, version, "corrected")?;
        let new = New {
            kind: "note",
            text: cleaned(&said[*n].1)?,
            topic,
            author: "owner",
            source: &base[*old].source,
            project: base[*old].project_id,
            private: base[*old].private,
        };
        add(tx, bot, version, &new)?;
    }
    for n in new {
        let (project, text) = &said[n];
        known_project(tx, bot, *project)?;
        let new = New {
            kind: "note",
            text: cleaned(text)?,
            topic,
            author: "owner",
            source,
            project: *project,
            private: false,
        };
        add(tx, bot, version, &new)?;
    }
    has_room(tx, bot)?;
    Ok(None)
}

/// The Bot has none of these notes any more. Going back to a version brings them back.
pub(super) fn forget_topic(tx: &Transaction<'_>, bot: &str, topic: Option<&str>) -> Result<()> {
    let version = next(tx, bot)?;
    tx.execute(
        &format!(
            "UPDATE bot_notes SET until_version=?,ended_why='forgotten',ended_at={NOW}
             WHERE bot_id=? AND kind='note' AND topic IS ? AND until_version IS NULL"
        ),
        (version, bot, topic),
    )?;
    Ok(())
}

/// Nobody says any more what the Bot is for.
pub(super) fn no_specialty(tx: &Transaction<'_>, bot: &str) -> Result<()> {
    let version = next(tx, bot)?;
    tx.execute(
        &format!(
            "UPDATE bot_notes SET until_version=?,ended_why='forgotten',ended_at={NOW}
             WHERE bot_id=? AND kind='specialty' AND until_version IS NULL"
        ),
        (version, bot),
    )?;
    Ok(())
}

/// Nothing stays of what these files said up to this version. A note that was moved to another one
/// belongs to that.
pub(super) fn erase(tx: &Transaction<'_>, bot: &str, path: &str, through: i64) -> Result<()> {
    if path == sei_types::files::SOUL {
        // The empty rows say that there was one, so that nobody takes the Bot for one without a role.
        tx.execute(
            &format!(
                "UPDATE bot_notes SET text='',source_json='{{}}',until_version=coalesce(until_version,?3+1),
                   ended_why=coalesce(ended_why,'erased'),ended_at=coalesce(ended_at,{NOW})
                 WHERE bot_id=?1 AND ?2 IS NOT NULL AND kind='specialty' AND from_version<=?3"
            ),
            (bot, path, through),
        )?;
    } else {
        tx.execute(
            "DELETE FROM bot_notes WHERE bot_id=?1 AND kind='note' AND from_version<=?3 AND text IN (
               SELECT text FROM bot_notes WHERE bot_id=?1 AND kind='note' AND from_version<=?3 AND ended_why IS NOT 'moved'
                 AND CASE ?2 WHEN 'MEMORY.md' THEN topic IS NULL ELSE 'memory/'||topic||'.md'=?2 END)",
            (bot, path, through),
        )?;
    }
    tx.execute(
        "UPDATE agents SET notes_version=max(notes_version,?2+1) WHERE id=?1",
        (bot, through),
    )?;
    Ok(())
}

/// Say what the Bot is for from now on.
pub(super) fn specialty(tx: &Transaction<'_>, bot: &str, text: &str, source: &Value) -> Result<()> {
    let old: Option<(i64, String)> = tx
        .query_row(
            "SELECT id,text FROM bot_notes WHERE bot_id=? AND kind='specialty' AND until_version IS NULL",
            [bot],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if old.as_ref().is_some_and(|(_, old)| old == text) {
        return Ok(());
    }
    let version = next(tx, bot)?;
    if let Some((old, _)) = old {
        end(tx, old, version, "corrected")?;
    }
    let new = New {
        kind: "specialty",
        text,
        topic: None,
        author: "owner",
        source,
        project: None,
        private: true,
    };
    add(tx, bot, version, &new).map(drop)
}

fn restore(tx: &Transaction<'_>, bot: &str, now: &Memory, version: i64) -> Result<()> {
    let then = at(tx, bot, Some(version))?;
    let same = |one: &Note, other: &Note| {
        (
            &one.text,
            &one.topic,
            &one.author,
            one.project_id,
            one.private,
        ) == (
            &other.text,
            &other.topic,
            &other.author,
            other.project_id,
            other.private,
        )
    };
    if let Some(text) = &then.specialty {
        specialty(tx, bot, text, &json!({ "restored": version }))?;
    }
    let next = next(tx, bot)?;
    for note in &now.notes {
        if !then.notes.iter().any(|old| same(old, note)) {
            end(tx, note.id, next, "restored")?;
        }
    }
    for old in &then.notes {
        if !now.notes.iter().any(|note| same(old, note)) {
            let new = New {
                kind: "note",
                text: &old.text,
                topic: old.topic.as_deref(),
                author: &old.author,
                source: &old.source,
                project: old.project_id,
                private: old.private,
            };
            add(tx, bot, next, &new)?;
        }
    }
    Ok(())
}

/// Every note there was.
pub(super) fn history(db: &Connection, bot: &str) -> Result<Vec<Note>> {
    let mut query = db.prepare(&format!(
        "SELECT {NOTE} FROM bot_notes n WHERE n.bot_id=? ORDER BY n.id"
    ))?;
    let rows = query.query_map([bot], note)?;
    rows.map(|row| {
        let (note, source, project) = row?;
        let project = project.map(|id| id.parse()).transpose();
        Ok(Note {
            source: serde_json::from_str(&source)?,
            project_id: project.map_err(|_| StoreError::Reconcile)?,
            ..note
        })
    })
    .collect()
}

/// Not on record as the input is: an erasure of the note could not reach it there.
fn tell(
    tx: &Transaction<'_>,
    turn: &str,
    native_session: Option<&str>,
    now: &Told,
    input: &str,
) -> Result<Option<News>> {
    let brief = brief::for_turn(tx, turn)?;
    let agent = match brief {
        Some(_) => {
            let of = "SELECT agent_id FROM physical_sessions WHERE id=?";
            tx.query_row(of, [turn], |r| r.get(0))?
        }
        None => bots::speaking(tx, turn)?,
    };
    if native_session.is_some() && handoff::is_command(input) {
        return Ok(None);
    }
    tx.execute(
        "UPDATE physical_sessions SET told_json=json_set(?,'$.tools',?) WHERE id=?",
        (serde_json::to_string(now)?, handoff::TOOLS, turn),
    )?;
    let Some(native_session) = native_session else {
        return Ok(None);
    };
    let before: Option<String> = tx
        .query_row(
            "SELECT told_json FROM physical_sessions p WHERE agent_id=? AND id<>? AND native_session_id=? AND told_json IS NOT NULL
               AND EXISTS(SELECT 1 FROM timeline_events v WHERE v.physical_session_id=p.id AND v.kind='native.confirmed')
             ORDER BY rowid DESC LIMIT 1",
            (&agent, turn, native_session),
            |r| r.get(0),
        )
        .optional()?;
    let before = match before {
        Some(before) => serde_json::from_str(&before)?,
        // From before there were notes.
        None => Told {
            role: match brief {
                Some(_) => brief::nothing()?,
                None => now.role.clone(),
            },
            notes: Vec::new(),
        },
    };
    let moved = |id: &i64| -> Result<bool> {
        let how = "SELECT EXISTS(SELECT 1 FROM bot_notes WHERE id=? AND ended_why='moved')";
        Ok(tx.query_row(how, [id], |r| r.get(0))?)
    };
    let mut news = News {
        role: before.role != now.role,
        ..News::default()
    };
    for id in before.notes.iter().filter(|id| !now.notes.contains(id)) {
        if !moved(id)? {
            news.gone.push(*id);
        }
    }
    news.notes = match brief {
        Some(brief) => brief.notes,
        None => {
            let within = scope::read(scope::of_turn(tx, turn)?.as_deref())?;
            told(tx, &agent, &within)?.notes
        }
    };
    (news.notes).retain(|note| now.notes.contains(&note.id) && !before.notes.contains(&note.id));
    Ok((news != News::default()).then_some(news))
}

/// The Tasks that this turn read, and their projects.
fn read_in(tx: &Transaction<'_>, turn: &str) -> Result<Vec<(String, String)>> {
    let mut query = tx.prepare_cached(
        "SELECT w.id,w.project_id FROM physical_sessions p,json_each(p.read_tasks_json) t JOIN work_items w ON w.id=t.value
         WHERE p.id=? ORDER BY w.id",
    )?;
    let rows = query.query_map([turn], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The text as it is kept, and the Tasks that the turn it came of had read.
fn may_note<'a>(
    tx: &Transaction<'_>,
    bot: &str,
    turn: &str,
    text: &'a str,
    project: Option<ProjectId>,
) -> Result<(&'a str, Vec<String>)> {
    let text = cleaned(text)?;
    if memory::suspicious(text).is_some() {
        return Err(SUSPICIOUS);
    }
    known_project(tx, bot, project)?;
    let read = read_in(tx, turn)?;
    let named = project.map(|id| id.to_string());
    if (read.iter()).any(|(_, of)| Some(of) != named.as_ref()) {
        return Err(StoreError::CannotRun(
            "you read work of one project in this turn, so say in `project` that the note is only for \
             that one; if you read work of several, note it in a turn where you did not",
        ));
    }
    Ok((text, read.into_iter().map(|(task, _)| task).collect()))
}

/// What the Bot learned in one project stays there, unless its owner lets it note that for all.
fn only_for(
    tx: &Transaction<'_>,
    bot: &str,
    turn: &str,
    project: Option<ProjectId>,
) -> Result<Option<ProjectId>> {
    let within = scope::read(scope::of_turn(tx, turn)?.as_deref())?;
    match (within.as_deref(), project) {
        (None | Some([]), _) => Ok(project),
        (Some([Held::All(only)]), None) => Ok(Some(*only)),
        (Some([Held::All(only)]), Some(project)) if project == *only => Ok(Some(project)),
        (Some([Held::All(_)]), Some(project)) => known_project(tx, bot, Some(project)).and(Err(StoreError::CannotRun(
            "this turn is about another project, so what you learn in it is no note for that one",
        ))),
        (Some(_), _) => Err(StoreError::CannotRun(
            "this turn is about several projects, so a note of it could carry something from one to \
             another; with `for_all` the user is asked, or go to one project with sei_go_to_project",
        )),
    }
}

/// See [`ScopeStore::wish_for_all`](sei_types::store::ScopeStore::wish_for_all).
pub(super) fn wish(tx: &Transaction<'_>, turn: &str, text: &str) -> Result<()> {
    let bot = bots::speaking(tx, turn)?;
    let text = cleaned(text)?;
    if memory::suspicious(text).is_some() {
        return Err(SUSPICIOUS);
    }
    let all = at(tx, &bot, None)?;
    if known(tx, &bot, &all, text, None, None)?.is_some() {
        return Err(StoreError::CannotRun("you have a note that says so"));
    }
    let wish = Wish {
        turn: turn.to_owned(),
        text: text.to_owned(),
        ..Wish::default()
    };
    super::files::wish_note(tx, &bot, &wish)
}

/// A note that the owner decides about.
#[derive(Default)]
pub(super) struct Wish {
    pub turn: String,
    pub text: String,
    /// Without one it is for all.
    pub project: Option<ProjectId>,
    pub private: bool,
    /// The note that it takes the place of, or 0.
    pub instead: i64,
    pub result: Option<String>,
}

/// The owner lets the Bot note this.
pub(super) fn granted(tx: &Transaction<'_>, bot: &str, wish: &Wish) -> Result<()> {
    let all = at(tx, bot, None)?;
    let old = all.notes.iter().find(|note| note.id == wish.instead);
    if wish.instead > 0 && old.is_none() {
        return Err(super::files::CHANGED);
    }
    known_project(tx, bot, wish.project)?;
    if known(tx, bot, &all, &wish.text, wish.project, old)?.is_some() {
        return Ok(());
    }
    let version = next(tx, bot)?;
    if let Some(old) = old {
        end(tx, old.id, version, "corrected")?;
    }
    let mut source = json!({ "turn": wish.turn, "approved": true });
    if let Some(result) = &wish.result {
        source["result"] = json!(result);
        source["tasks"] = json!([results::of_task(tx, result)?]);
    }
    let new = New {
        kind: "note",
        text: &wish.text,
        topic: old.and_then(|old| old.topic.as_deref()),
        author: "bot",
        source: &source,
        project: wish.project,
        private: wish.private,
    };
    add(tx, bot, version, &new)?;
    has_room(tx, bot)
}

/// The note that says the same already, other than the `old` one that this replaces.
fn known(
    tx: &Transaction<'_>,
    bot: &str,
    all: &Memory,
    text: &str,
    project: Option<ProjectId>,
    old: Option<&Note>,
) -> Result<Option<Note>> {
    if let Some(same) = (all.notes.iter()).find(|note| {
        note.project_id == project
            && old.is_none_or(|old| old.id != note.id)
            && alike(&note.text, text)
    }) {
        return Ok(Some(same.clone()));
    }
    // What somebody took out stays out for a while, even if an old conversation still has it.
    let mut out = tx.prepare_cached(
        "SELECT text FROM bot_notes WHERE bot_id=? AND kind='note' AND ended_why NOT IN ('corrected','moved')
           AND unixepoch(ended_at)>unixepoch('now')-?*86400",
    )?;
    let out = out.query_map((bot, memory::STAYS_OUT_DAYS), |r| r.get::<_, String>(0))?;
    for gone in out {
        if alike(&gone?, text) {
            return Err(StoreError::CannotRun(
                "that was taken out of your notes in the last 14 days; only your owner can put it back",
            ));
        }
    }
    Ok(None)
}

fn remember(tx: &Transaction<'_>, turn: PhysicalSessionId, wanted: &Wanted) -> Result<Noted> {
    let turn = turn.to_string();
    let bot = bots::speaking(tx, &turn)?;
    // Whatever else woke it, only what its owner says to it is worth keeping, or what a Task shows.
    let (people, others): (i64, i64) = tx.query_row(
        "SELECT count(*) FILTER(WHERE q.origin_device_id IS NOT NULL OR q.origin_local_uid IS NOT NULL),
                count(*) FILTER(WHERE q.origin_device_id IS NULL AND q.origin_local_uid IS NULL)
         FROM agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id WHERE e.physical_session_id=?",
        [&turn],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if wanted.from.is_none() && !wanted.guessed && (people == 0 || others > 0) {
        return Err(StoreError::CannotRun(
            "you can only note something in a turn that your owner started, or name in `from` the \
             result of a Task of yours that shows it",
        ));
    }
    let project = only_for(tx, &bot, &turn, wanted.project)?;
    let (text, mut tasks) = may_note(tx, &bot, &turn, &wanted.text, project)?;
    let all = at(tx, &bot, None)?;
    let old = match &wanted.replaces {
        None => None,
        Some(name) => {
            let old = all.notes.iter().find(|note| note.name() == name.trim());
            Some(old.ok_or(StoreError::CannotRun("you have no such note"))?)
        }
    };
    let project = match old {
        Some(old) if old.project_id.is_some() && old.project_id != project => {
            return Err(StoreError::CannotRun(
                "that note is for one project; name the same in `project`",
            ));
        }
        _ => project,
    };
    let owners = old.is_some_and(|old| old.author != "bot");
    let mut source = json!({ "turn": turn });
    if let Some(result) = &wanted.from {
        let named = old.map(Note::name);
        let its = results::shows(tx, &bot, result, named.as_deref())?;
        if project.is_none_or(|id| id.to_string() != its.project) {
            return Err(StoreError::CannotRun(
                "that is from work of one project, so name that one in `project`",
            ));
        }
        source["result"] = json!(result);
        if !tasks.contains(&its.task) {
            tasks.push(its.task);
        }
    } else if owners && !wanted.guessed {
        return Err(StoreError::CannotRun(
            "your owner wrote that note, so only your owner changes it",
        ));
    }
    source["tasks"] = json!(tasks);
    if let Some(same) = known(tx, &bot, &all, text, project, old)? {
        return Ok(Noted::Kept(Box::new(same)));
    }
    // What a Task found does not count more than what the user said, and a guess counts nothing.
    let said = old.is_some_and(|old| old.source["result"].is_null());
    if wanted.guessed || (wanted.from.is_some() && said) {
        let wish = Wish {
            turn,
            text: text.to_owned(),
            project,
            private: wanted.private,
            instead: old.map_or(0, |old| old.id),
            result: wanted.from.clone(),
        };
        super::files::wish_note(tx, &bot, &wish)?;
        return Ok(Noted::Asked);
    }
    let version = next(tx, &bot)?;
    if let Some(old) = old {
        end(tx, old.id, version, "corrected")?;
    }
    let id = add(
        tx,
        &bot,
        version,
        &New {
            kind: "note",
            text,
            topic: old.and_then(|old| old.topic.as_deref()),
            author: "bot",
            source: &source,
            project,
            private: wanted.private,
        },
    )?;
    has_room(tx, &bot)?;
    let mut now = at(tx, &bot, None)?.notes.into_iter();
    let kept = now.find(|note| note.id == id).ok_or(StoreError::Conflict)?;
    Ok(Noted::Kept(Box::new(kept)))
}

/// How far it was tidied up.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
struct Read {
    through: i64,
    /// The newest note that it left.
    note: i64,
}

/// As `tidy_json` keeps it.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Tidy {
    #[serde(flatten)]
    all: Read,
    /// Of a specialist, for each project, and without one under "".
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    by: BTreeMap<String, Read>,
    /// So many times in a row.
    failed: u32,
    why: Option<String>,
    /// Not before then, and then also if it was tried today.
    again: Option<i64>,
    /// The owner does not want it done by itself.
    off: bool,
}

/// After so many failures in a row it is not tried any more until the owner says so.
const FAILURES: u32 = 5;
/// The night, in minutes of the local day: each Bot has its own time in the first part.
// shortcut: a guess; make it a setting if people work then.
const NIGHT: std::ops::Range<u32> = 2 * 60..6 * 60;
const SLOTS: u64 = 3 * 60;
/// What one tidy-up reads of what was said, in bytes, and of one message. The rest is read next time.
const SAID: usize = 24 * 1024;
const OF_ONE: usize = 4 * 1024;
/// Most new notes of one tidy-up.
const ADDED: usize = 10;

/// What its owner said to the Bot `?1` after `?2`, in turns that were `?3`.
const OWN_WORDS: &str = "agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id
    WHERE q.agent_id=?1 AND e.seq>?2 AND e.kind='message.user' AND e.codec=0 AND e.subagent_key IS NULL AND q.sender_ref IS NULL
      AND (q.origin_device_id IS NOT NULL OR q.origin_local_uid IS NOT NULL)
      AND (SELECT scope_json FROM physical_sessions WHERE id=e.physical_session_id) IS ?3";

fn how_tidy(db: &Connection, bot: &str) -> Result<Tidy> {
    let kept: Option<String> =
        db.query_row("SELECT tidy_json FROM agents WHERE id=?", [bot], |r| {
            r.get(0)
        })?;
    Ok(match kept {
        Some(kept) => serde_json::from_str(&kept)?,
        None => Tidy::default(),
    })
}

fn keep_tidy(tx: &Transaction<'_>, bot: &str, tidy: &Tidy) -> Result<()> {
    tx.execute(
        "UPDATE agents SET tidy_json=? WHERE id=?",
        (serde_json::to_string(tidy)?, bot),
    )?;
    Ok(())
}

fn erased(db: &Connection) -> Result<i64> {
    let last =
        "SELECT coalesce(max(seq),0) FROM rpc_idempotency_receipts WHERE kind='purge_outbox'";
    Ok(db.query_row(last, [], |r| r.get(0))?)
}

/// Where it is kept how far that is tidied up.
fn part(within: &Within) -> Option<String> {
    let of = within.as_ref()?.first();
    Some(
        of.map(|held| held.project().to_string())
            .unwrap_or_default(),
    )
}

impl Tidy {
    fn read(&self, within: &Within) -> Read {
        let of = part(within).and_then(|part| self.by.get(&part));
        of.copied().unwrap_or(self.all)
    }
}

/// See [`MemoryStore::tidied_apart`]. What was said about several projects together is in none of them:
/// a note of it could carry something from one to another.
fn apart(db: &Connection, bot: &str, new: bool) -> Result<Vec<Within>> {
    let limited = db
        .prepare_cached("SELECT 1 FROM agents WHERE id=? AND bot_role='specialist'")?
        .exists([bot])?;
    let mut all = vec![None];
    if limited {
        all = vec![Some(Vec::new())];
        all.extend((bots::scope(db, bot)?.into_iter()).map(|id| Some(vec![Held::All(id)])));
    }
    let tidy = how_tidy(db, bot)?;
    let mut some = Vec::new();
    for within in all {
        let read = if new {
            tidy.read(&within)
        } else {
            Read::default()
        };
        let of = within
            .as_ref()
            .map(|all| all.first().map(|held| held.project().to_string()));
        let notes = db
            .prepare_cached(
                "SELECT 1 FROM bot_notes WHERE bot_id=? AND kind='note' AND until_version IS NULL AND id>? AND (?3 OR project_id IS ?4) LIMIT 1",
            )?
            .exists((bot, read.note, of.is_none(), of.flatten()))?;
        let words = new
            && db
                .prepare_cached(&format!("SELECT 1 FROM {OWN_WORDS} LIMIT 1"))?
                .exists((bot, read.through, scope::text(&within)?))?;
        if notes || words {
            some.push(within);
        }
    }
    Ok(some)
}

fn untidy(db: &Connection, bot: &str, within: Within) -> Result<Untidy> {
    let mut from = Untidy {
        memory: told(db, bot, &within)?,
        through: how_tidy(db, bot)?.read(&within).through,
        erased: erased(db)?,
        said: Vec::new(),
        within,
    };
    let mut query = db.prepare_cached(&format!(
        "SELECT e.seq,e.physical_session_id,e.occurred_at,e.payload_json->>'$.text' FROM {OWN_WORDS} ORDER BY e.seq"
    ))?;
    let mut rows = query.query((bot, from.through, scope::text(&from.within)?))?;
    let mut size = 0;
    while let Some(row) = rows.next()? {
        if let (Some(turn), Some(mut text)) = (row.get(1)?, row.get::<_, Option<String>>(3)?) {
            text.truncate(text.floor_char_boundary(OF_ONE));
            size += text.len();
            if size > SAID {
                break;
            }
            let at = row.get(2)?;
            from.said.push(OwnerSaid { turn, at, text });
        }
        from.through = row.get(0)?;
    }
    Ok(from)
}

/// Note what the owner said and nobody had noted. Returns why not, if so.
fn hear(
    tx: &Transaction<'_>,
    bot: &str,
    version: i64,
    from: &Untidy,
    wish: &Value,
) -> Result<Option<String>> {
    let Ok(new) = Heard::deserialize(wish) else {
        return Ok(Some("nobody knows what that means".into()));
    };
    let said = (new.from.trim().strip_prefix('m'))
        .and_then(|n| n.parse::<usize>().ok())
        .and_then(|n| from.said.get(n.checked_sub(1)?));
    let Some(said) = said else {
        return Ok(Some("it does not say which message that came of".into()));
    };
    let note = || -> Result<Option<String>> {
        let project = only_for(tx, bot, &said.turn, new.project)?;
        let (text, tasks) = may_note(tx, bot, &said.turn, &new.text, project)?;
        let all = at(tx, bot, None)?;
        if known(tx, bot, &all, text, project, None)?.is_some() {
            return Ok(Some("there is a note that says so".into()));
        }
        if all.tokens() + memory::tokens(text) + 2 > memory::ROOM {
            return Ok(Some("there is no room for it".into()));
        }
        let source = json!({ "turn": said.turn, "tasks": tasks });
        let new = New {
            kind: "note",
            text,
            topic: None,
            author: "bot",
            source: &source,
            project,
            // It was said to the Bot, and nobody was told that others get to know it.
            private: true,
        };
        add(tx, bot, version, &new)?;
        Ok(None)
    };
    match note() {
        Err(StoreError::CannotRun(why)) => Ok(Some(why.into())),
        done => done,
    }
}

fn tidy(
    tx: &Transaction<'_>,
    bot: &str,
    from: &Untidy,
    wishes: &[Value],
) -> Result<Option<Tidied>> {
    let shown = told(tx, bot, &from.within)?;
    if shown != from.memory || erased(tx)? != from.erased {
        return Ok(None);
    }
    let before = how_tidy(tx, bot)?;
    let mut kept = Tidy {
        all: before.all,
        by: before.by,
        off: before.off,
        ..Tidy::default()
    };
    let (new, old): (Vec<&Value>, Vec<&Value>) = wishes.iter().partition(|w| w["op"] == "add");
    let old: Vec<Value> = old.into_iter().cloned().collect();
    let (mut done, mut refused) = memory::tidied(&shown.notes, &old);
    // What is for all was only there to compare with.
    let of = (from.within.as_ref()).map(|all| all.first().map(|held| held.project()));
    let others = done.len();
    done.retain(|id, _| {
        let its = shown.notes.iter().find(|note| note.id == *id);
        its.is_some_and(|note| of.is_none_or(|of| note.project_id == of))
    });
    if done.len() < others {
        refused.push("a note for all projects is not changed for one".into());
    }
    let (mut out, mut moved, mut added) = (0, 0, 0);
    // Taken back below if nothing comes of it.
    let version = next(tx, bot)?;
    for (id, what) in &done {
        match what {
            Done::Out(why) => {
                end(tx, *id, version, why)?;
                out += 1;
            }
            Done::To(topic) => {
                let old = shown.notes.iter().find(|note| note.id == *id);
                let old = old.ok_or(StoreError::Conflict)?;
                end(tx, *id, version, "moved")?;
                let new = New {
                    kind: "note",
                    text: &old.text,
                    topic: Some(topic),
                    author: &old.author,
                    source: &old.source,
                    project: old.project_id,
                    private: old.private,
                };
                add(tx, bot, version, &new)?;
                moved += 1;
            }
        }
    }
    for (nth, wish) in new.iter().enumerate() {
        let why = match nth < ADDED {
            true => hear(tx, bot, version, from, wish)?,
            false => Some("one tidy-up may not add more".into()),
        };
        match why {
            None => added += 1,
            Some(why) => refused.push(format!("new {}: {why}", nth + 1)),
        }
    }
    let nothing = done.is_empty() && added == 0;
    tx.execute(
        &format!("UPDATE agents SET notes_version=?,notes_tidied_at={NOW} WHERE id=?"),
        (version - i64::from(nothing), bot),
    )?;
    let read = Read {
        through: from.through,
        note: tx.query_row(
            "SELECT coalesce(max(id),0) FROM bot_notes WHERE bot_id=?",
            [bot],
            |r| r.get(0),
        )?,
    };
    match part(&from.within) {
        Some(part) => drop(kept.by.insert(part, read)),
        None => kept.all = read,
    }
    keep_tidy(tx, bot, &kept)?;
    Ok(Some(Tidied {
        version: version - i64::from(nothing),
        out,
        moved,
        added,
        refused,
    }))
}

/// See [`MemoryStore::to_tidy`].
fn to_tidy(
    tx: &Transaction<'_>,
    minute: u32,
    accounts: &Accounts,
) -> Result<(Vec<AgentId>, Option<u32>)> {
    let bots: Vec<(String, bool, bool)> = tx
        .prepare_cached(
            "SELECT id,coalesce(unixepoch(notes_tidied_at)>unixepoch('now')-72000,0),
               coalesce((SELECT sum(length(CAST(text AS BLOB))) FROM bot_notes n WHERE n.bot_id=b.id AND n.kind='note' AND n.topic IS NULL
                 AND n.until_version IS NULL),0)>? FROM agents b
             WHERE kind='bot' AND bot_role IS NOT NULL AND deleted_at IS NULL AND status<>'archived' AND paused_at IS NULL
               AND model_config_json->>'$.provider' IN ('codex','claude') ORDER BY id",
        )?
        .query_map(
            [i64::try_from(memory::ROOM * memory::NEARLY_FULL / 100 * 3).unwrap_or(i64::MAX)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let now = limits::now(tx)?;
    let (mut start, mut next) = (Vec::new(), None::<u32>);
    for (bot, today, full) in bots {
        let mut tidy = how_tidy(tx, &bot)?;
        if tidy.off || tidy.failed >= FAILURES {
            continue;
        }
        // Without anything new it would only find what it found the last time.
        if apart(tx, &bot, true)?.is_empty() {
            continue;
        }
        let id: AgentId = bot.parse().map_err(|_| StoreError::Reconcile)?;
        let sum = Sha256::digest(bot.as_bytes());
        let hash = u64::from_be_bytes(sum[..8].try_into().expect("a digest has 32 bytes"));
        let slot = NIGHT.start + (hash % SLOTS) as u32;
        // One that has hardly any room left cannot note anything any more, so it does not wait.
        let open = full || (slot..NIGHT.end).contains(&minute);
        let rest = match tidy.again {
            Some(again) => (again - now).max(0),
            None if today => i64::from(u32::MAX),
            None => 0,
        };
        let mut wait = match (open, rest) {
            (true, 0) => 0,
            (true, rest) if rest < 6 * 3600 => (rest as u32).div_ceil(60),
            _ => match (slot + 1440 - minute) % 1440 {
                0 => 1440,
                wait => wait,
            },
        };
        if wait == 0 {
            let choice = handoff::choice(tx, &bot)?;
            let (harness, model) = (&choice.provider, choice.model.as_deref());
            match limits::waits(tx, &accounts.lanes, None, harness, model, accounts.keeps)? {
                None => {
                    // Before it is tried, so that one that fails is not tried again all night.
                    tx.execute(
                        &format!("UPDATE agents SET notes_tidied_at={NOW} WHERE id=?"),
                        [&bot],
                    )?;
                    tidy.again = None;
                    start.push(id);
                }
                Some(until) => {
                    tidy.again = Some(until);
                    wait = u32::try_from((until - now).max(60) / 60).unwrap_or(1440);
                }
            }
            keep_tidy(tx, &bot, &tidy)?;
        }
        if wait > 0 {
            next = Some(next.map_or(wait, |next| next.min(wait)));
        }
    }
    Ok((start, next))
}

/// The Bots whose notes are not tidied up by themselves any more, because that only failed.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut query = db.prepare_cached(
        "SELECT id,title,coalesce(tidy_json->>'$.why','nobody knows why'),notes_tidied_at FROM agents
         WHERE kind='bot' AND deleted_at IS NULL AND status<>'archived' AND tidy_json->>'$.failed'>=? AND tidy_json->>'$.off'=0",
    )?;
    let cards = query.query_map([FAILURES], |r| {
        let (id, title): (String, String) = (r.get(0)?, r.get(1)?);
        Ok(FeedCard {
            card_id: id.clone(),
            kind: "notes".into(),
            version: String::new(),
            needs_you: true,
            title: format!("The notes of {title} are not tidied up any more: it failed {FAILURES} times in a row"),
            project_id: None,
            work_item_id: None,
            session_id: None,
            lead: Some(id),
            options: vec![
                feed::option("tidy", "Try once more now, and go on if that works", None),
                feed::option("leave", "Leave them as they are", None),
            ],
            details: json!({ "reason": r.get::<_, String>(2)? }),
            blocks: 0,
            created_at: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        })
    })?;
    Ok(cards.collect::<rusqlite::Result<_>>()?)
}

/// What came of the turn `?2`, or of a Session `?1` that such a turn read.
const CAME: &str = "kind='note' AND (source_json->>'$.turn'=?2 OR (?2 IS NULL AND bot_id=?1 AND author='bot')
           OR EXISTS(SELECT 1 FROM json_each(source_json,'$.tasks') t WHERE t.value IN (
                SELECT id FROM work_items WHERE bound_agent_id=?1 UNION SELECT task_id FROM runs WHERE agent_id=?1)))";

/// The Sessions that were told what [`forget`] takes away.
pub(super) fn told_that(
    tx: &Transaction<'_>,
    agent: &str,
    turn: Option<&str>,
) -> Result<Vec<AgentId>> {
    let which = format!("n.id IN (SELECT id FROM bot_notes WHERE {CAME})");
    brief::told_of(tx, &which, (agent, turn))
}

/// Nothing of that stays.
pub(super) fn forget(tx: &Transaction<'_>, agent: &str, turn: Option<&str>) -> Result<()> {
    let files: Vec<(String, String)> = tx
        .prepare_cached(&format!(
            "SELECT DISTINCT bot_id,coalesce('memory/'||topic||'.md','MEMORY.md') FROM bot_notes WHERE {CAME}"
        ))?
        .query_map((agent, turn), |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (bot, path) in &files {
        folder::purged(tx, Some(bot), path)?;
    }
    tx.execute(
        &format!("DELETE FROM bot_notes WHERE {CAME}"),
        (agent, turn),
    )?;
    super::files::forget(tx, agent, turn)
}

impl MemoryStore for StorePool {
    async fn memory(&self, bot: AgentId, version: Option<i64>) -> StoreResult<Memory> {
        self.reading(move |db| at(db, &bot.to_string(), version))
            .await
    }

    async fn memory_for(&self, bot: AgentId, within: Within) -> StoreResult<Memory> {
        self.reading(move |db| told(db, &bot.to_string(), &within))
            .await
    }

    async fn memory_history(&self, bot: AgentId) -> StoreResult<Vec<Note>> {
        self.reading(move |db| {
            version(db, &bot.to_string())?;
            history(db, &bot.to_string())
        })
        .await
    }

    async fn change_memory(
        &self,
        caller: &StoreCaller,
        key: &str,
        bot: AgentId,
        change: &MemoryChange,
    ) -> StoreResult<Memory> {
        let (caller, key, change) = (caller.clone(), key.to_owned(), change.clone());
        self.queued(move |tx| self::change(tx, &caller, &key, bot, &change))
            .await
    }

    async fn remember(&self, turn: PhysicalSessionId, wanted: Wanted) -> StoreResult<Noted> {
        self.queued(move |tx| remember(tx, turn, &wanted)).await
    }

    async fn tell(
        &self,
        turn: PhysicalSessionId,
        native_session: Option<String>,
        told: Told,
        input: &str,
    ) -> StoreResult<Option<News>> {
        let input = input.to_owned();
        self.queued(move |tx| {
            tell(
                tx,
                &turn.to_string(),
                native_session.as_deref(),
                &told,
                &input,
            )
        })
        .await
    }

    async fn read_tasks(&self, turn: PhysicalSessionId, tasks: Vec<WorkItemId>) -> StoreResult<()> {
        self.queued(move |tx| {
            let tasks = serde_json::to_string(&tasks)?;
            tx.execute(
                "UPDATE physical_sessions SET read_tasks_json=(SELECT json_group_array(value) FROM (
                   SELECT value FROM json_each(coalesce(read_tasks_json,'[]')) UNION SELECT value FROM json_each(?2))) WHERE id=?1",
                (turn.to_string(), tasks),
            )?;
            Ok(())
        })
        .await
    }

    async fn tidied_apart(&self, bot: AgentId) -> StoreResult<Vec<Within>> {
        self.reading(move |db| {
            let bot = bot.to_string();
            let new = apart(db, &bot, true)?;
            match new.is_empty() {
                true => apart(db, &bot, false),
                false => Ok(new),
            }
        })
        .await
    }

    async fn untidy(&self, bot: AgentId, within: Within) -> StoreResult<Untidy> {
        self.reading(move |db| untidy(db, &bot.to_string(), within))
            .await
    }

    async fn tidy_memory(
        &self,
        bot: AgentId,
        from: Untidy,
        wishes: Vec<Value>,
    ) -> StoreResult<Option<Tidied>> {
        self.queued(move |tx| tidy(tx, &bot.to_string(), &from, &wishes))
            .await
    }

    async fn to_tidy(&self, minute: u32) -> StoreResult<(Vec<AgentId>, Option<u32>)> {
        let accounts = self.accounts_set();
        self.queued(move |tx| to_tidy(tx, minute, &accounts)).await
    }

    async fn not_tidied(&self, bot: AgentId, why: Option<String>) -> StoreResult<()> {
        self.queued(move |tx| {
            let bot = bot.to_string();
            let mut tidy = how_tidy(tx, &bot)?;
            match &why {
                Some(_) => (tidy.failed, tidy.why) = (tidy.failed + 1, why.clone()),
                None => tidy.again = Some(limits::now(tx)? + 15 * 60),
            }
            keep_tidy(tx, &bot, &tidy)
        })
        .await
    }

    async fn tidies(&self, bot: AgentId, on: bool) -> StoreResult<()> {
        self.queued(move |tx| {
            let bot = bot.to_string();
            let mut tidy = how_tidy(tx, &bot)?;
            tidy.off = !on;
            // The card comes back if this one fails too.
            tidy.failed = tidy.failed.min(FAILURES - 1);
            keep_tidy(tx, &bot, &tidy)
        })
        .await
    }
}
