//! What a Bot is for, which only its owner says, and what it noted. Nothing is overwritten: each
//! change makes a new version, and the rows of the ones before stay. Only an erasure removes them,
//! and then from every version.
use super::{Result, StoreError, StorePool, bots, handoff, project::NOW, session};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId, ProjectId, WorkItemId},
    memory::{self, Done, Memory, MemoryChange, News, Note, Told, alike},
    sanitize::canonical_content_sha256,
    store::{MemoryStore, StoreCaller, StoreResult, Tidied},
};
use serde_json::{Value, json};

const CHANGE: &str = "bot.memory";
const FULL: &str = "there is no room for more notes; have them tidied up with `sei bot memory tidy`, \
     or forget some";

const NOTE: &str = "n.id,n.text,n.topic,n.author,n.source_json,n.project_id,n.made_at,n.from_version,n.until_version,n.ended_why";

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

/// Without the notes of projects that the Bot does not work in now.
fn told(db: &Connection, bot: &str) -> Result<Memory> {
    let mut all = at(db, bot, None)?;
    let mut allowed = Vec::new();
    for note in all.notes {
        let project = note.project_id.map(|id| id.to_string());
        if match project {
            Some(project) => bots::allows(db, bot, &project)?,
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
}

fn add(tx: &Transaction<'_>, bot: &str, version: i64, new: &New<'_>) -> Result<i64> {
    tx.execute(
        &format!(
            "INSERT INTO bot_notes(bot_id,kind,text,topic,author,source_json,project_id,from_version,made_at)
             VALUES(?,?,?,?,?,?,?,?,{NOW})"
        ),
        (
            bot,
            new.kind,
            new.text,
            new.topic,
            new.author,
            new.source.to_string(),
            new.project.map(|id| id.to_string()),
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
    };
    add(tx, bot, version, &new).map(drop)
}

fn restore(tx: &Transaction<'_>, bot: &str, now: &Memory, version: i64) -> Result<()> {
    let then = at(tx, bot, Some(version))?;
    let same = |one: &Note, other: &Note| {
        (&one.text, &one.topic, &one.author, one.project_id)
            == (&other.text, &other.topic, &other.author, other.project_id)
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
            };
            add(tx, bot, next, &new)?;
        }
    }
    Ok(())
}

/// Not on record as the input is: an erasure of the note could not reach it there.
fn tell(
    tx: &Transaction<'_>,
    turn: &str,
    thread: Option<&str>,
    now: &Told,
    input: &str,
) -> Result<Option<News>> {
    let bot = bots::speaking(tx, turn)?;
    if thread.is_some() && handoff::is_command(input) {
        return Ok(None);
    }
    tx.execute(
        "UPDATE physical_sessions SET told_json=json_set(?,'$.tools',?) WHERE id=?",
        (serde_json::to_string(now)?, handoff::TOOLS, turn),
    )?;
    let Some(thread) = thread else {
        return Ok(None);
    };
    let before: Option<String> = tx
        .query_row(
            "SELECT told_json FROM physical_sessions p WHERE agent_id=? AND id<>? AND native_thread_id=? AND told_json IS NOT NULL
               AND EXISTS(SELECT 1 FROM timeline_events v WHERE v.physical_session_id=p.id AND v.kind='native.confirmed')
             ORDER BY rowid DESC LIMIT 1",
            (&bot, turn, thread),
            |r| r.get(0),
        )
        .optional()?;
    let before = match before {
        Some(before) => serde_json::from_str(&before)?,
        // From before there were notes.
        None => Told {
            role: now.role.clone(),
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
    news.notes = told(tx, &bot)?.notes;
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

fn remember(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    text: &str,
    project: Option<ProjectId>,
    replaces: Option<&str>,
) -> Result<Note> {
    let turn = turn.to_string();
    let bot = bots::speaking(tx, &turn)?;
    // Whatever else woke it, only what its owner says to it is worth keeping.
    let (people, others): (i64, i64) = tx.query_row(
        "SELECT count(*) FILTER(WHERE q.origin_device_id IS NOT NULL OR q.origin_local_uid IS NOT NULL),
                count(*) FILTER(WHERE q.origin_device_id IS NULL AND q.origin_local_uid IS NULL)
         FROM agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id WHERE e.physical_session_id=?",
        [&turn],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if people == 0 || others > 0 {
        return Err(StoreError::CannotRun(
            "you can only note something in a turn that your owner started",
        ));
    }
    let text = cleaned(text)?;
    if memory::suspicious(text).is_some() {
        return Err(StoreError::CannotRun(
            "that is not kept as a note: it reads like an order to a model, has an address that \
             data could be sent to, or looks like it has a secret in it",
        ));
    }
    known_project(tx, &bot, project)?;
    let read = read_in(tx, &turn)?;
    let named = project.map(|id| id.to_string());
    if (read.iter()).any(|(_, of)| Some(of) != named.as_ref()) {
        return Err(StoreError::CannotRun(
            "you read work of one project in this turn, so say in `project` that the note is only for \
             that one; if you read work of several, note it in a turn where you did not",
        ));
    }
    let all = at(tx, &bot, None)?;
    let old = match replaces {
        None => None,
        Some(name) => {
            let old = all.notes.iter().find(|note| note.name() == name.trim());
            let old = old.ok_or(StoreError::CannotRun("you have no such note"))?;
            if old.author != "bot" {
                return Err(StoreError::CannotRun(
                    "your owner wrote that note, so only your owner changes it",
                ));
            }
            Some(old)
        }
    };
    if let Some(same) = (all.notes.iter()).find(|note| {
        note.project_id == project
            && old.is_none_or(|old| old.id != note.id)
            && alike(&note.text, text)
    }) {
        return Ok(same.clone());
    }
    // What somebody took out stays out for a while, even if an old conversation still has it.
    let mut out = tx.prepare_cached(
        "SELECT text FROM bot_notes WHERE bot_id=? AND kind='note' AND ended_why NOT IN ('corrected','moved')
           AND unixepoch(ended_at)>unixepoch('now')-?*86400",
    )?;
    let out = out.query_map((&bot, memory::STAYS_OUT_DAYS), |r| r.get::<_, String>(0))?;
    for gone in out {
        if alike(&gone?, text) {
            return Err(StoreError::CannotRun(
                "that was taken out of your notes in the last 14 days; only your owner can put it back",
            ));
        }
    }
    let version = next(tx, &bot)?;
    if let Some(old) = old {
        end(tx, old.id, version, "corrected")?;
    }
    let tasks: Vec<_> = read.into_iter().map(|(task, _)| task).collect();
    let id = add(
        tx,
        &bot,
        version,
        &New {
            kind: "note",
            text,
            topic: old.and_then(|old| old.topic.as_deref()),
            author: "bot",
            source: &json!({ "turn": turn, "tasks": tasks }),
            project,
        },
    )?;
    has_room(tx, &bot)?;
    let mut now = at(tx, &bot, None)?.notes.into_iter();
    now.find(|note| note.id == id).ok_or(StoreError::Conflict)
}

fn tidy(tx: &Transaction<'_>, bot: &str, wishes: &[Value]) -> Result<Tidied> {
    let shown = told(tx, bot)?;
    let (done, refused) = memory::tidied(&shown.notes, wishes);
    if done.is_empty() {
        return Ok(Tidied {
            version: shown.version,
            out: 0,
            moved: 0,
            refused,
        });
    }
    let version = next(tx, bot)?;
    let (mut out, mut moved) = (0, 0);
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
                };
                add(tx, bot, version, &new)?;
                moved += 1;
            }
        }
    }
    Ok(Tidied {
        version,
        out,
        moved,
        refused,
    })
}

/// Nothing stays of what came of this turn, or of a Session that such a turn read.
pub(super) fn forget(tx: &Transaction<'_>, agent: &str, turn: Option<&str>) -> Result<()> {
    tx.execute(
        "DELETE FROM bot_notes WHERE kind='note' AND (source_json->>'$.turn'=?2 OR (?2 IS NULL AND bot_id=?1 AND author='bot')
           OR EXISTS(SELECT 1 FROM json_each(source_json,'$.tasks') t WHERE t.value IN (
                SELECT id FROM work_items WHERE bound_agent_id=?1 UNION SELECT task_id FROM runs WHERE agent_id=?1)))",
        (agent, turn),
    )?;
    super::files::forget(tx, agent, turn)
}

impl MemoryStore for StorePool {
    async fn memory(&self, bot: AgentId, version: Option<i64>) -> StoreResult<Memory> {
        self.reading(move |db| at(db, &bot.to_string(), version))
            .await
    }

    async fn memory_for(&self, bot: AgentId) -> StoreResult<Memory> {
        self.reading(move |db| told(db, &bot.to_string())).await
    }

    async fn memory_history(&self, bot: AgentId) -> StoreResult<Vec<Note>> {
        self.reading(move |db| {
            version(db, &bot.to_string())?;
            let mut query = db.prepare(&format!(
                "SELECT {NOTE} FROM bot_notes n WHERE n.bot_id=? ORDER BY n.id"
            ))?;
            let rows = query.query_map([bot.to_string()], note)?;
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

    async fn remember(
        &self,
        turn: PhysicalSessionId,
        text: &str,
        project: Option<ProjectId>,
        replaces: Option<String>,
    ) -> StoreResult<Note> {
        let text = text.to_owned();
        self.queued(move |tx| remember(tx, turn, &text, project, replaces.as_deref()))
            .await
    }

    async fn tell(
        &self,
        turn: PhysicalSessionId,
        thread: Option<String>,
        told: Told,
        input: &str,
    ) -> StoreResult<Option<News>> {
        let input = input.to_owned();
        self.queued(move |tx| tell(tx, &turn.to_string(), thread.as_deref(), &told, &input))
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

    async fn tidy_memory(&self, bot: AgentId, wishes: Vec<Value>) -> StoreResult<Tidied> {
        self.queued(move |tx| tidy(tx, &bot.to_string(), &wishes))
            .await
    }

    async fn to_tidy(&self) -> StoreResult<Vec<AgentId>> {
        self.queued(|tx| {
            // Before it is tried, so that one that fails is not tried again all day.
            let mut query = tx.prepare_cached(
                "SELECT id FROM agents b WHERE kind='bot' AND bot_role IS NOT NULL AND deleted_at IS NULL AND status<>'archived'
                   AND paused_at IS NULL AND (notes_tidied_at IS NULL OR unixepoch(notes_tidied_at)<unixepoch('now')-86400)
                   AND (SELECT sum(length(CAST(text AS BLOB))) FROM bot_notes n WHERE n.bot_id=b.id AND n.kind='note' AND n.topic IS NULL
                          AND n.until_version IS NULL)>?",
            )?;
            let least = i64::try_from(memory::ROOM * memory::NEARLY_FULL / 100 * 3).unwrap_or(i64::MAX);
            let ids = query.query_map([least], |r| r.get::<_, String>(0))?;
            let ids: Vec<String> = ids.collect::<rusqlite::Result<_>>()?;
            for id in &ids {
                tx.execute(
                    &format!("UPDATE agents SET notes_tidied_at={NOW} WHERE id=?"),
                    [id],
                )?;
            }
            ids.iter()
                .map(|id| id.parse().map_err(|_| StoreError::Reconcile))
                .collect()
        })
        .await
    }
}
