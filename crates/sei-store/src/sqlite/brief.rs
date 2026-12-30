//! What whoever works in a project is told of it: what the user says to all, and for a Task also what
//! the Bots that lead there noted. It is told beside the conversation, so that it can change and be
//! erased, and nothing of a Task is final while its agent goes by something older.
use super::{Result, StoreError, StorePool, bots, memory, project, results};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId, ProjectId},
    memory::{Brief, Note, Told},
    sanitize::canonical_content_sha256,
    store::{BriefStore, GivenTo, ProjectContext, StoreResult},
};
use serde_json::json;

pub(super) const STALE: &str = "what is noted about the project has changed since you were told; call \
     `sei_project_notes`, make sure that this still fits, and then do it again";

/// The Bots in charge there, whose notes for this project are not only for themselves.
fn bots(db: &Connection, leads: &[String], project: &str) -> Result<Vec<String>> {
    let mut query = db.prepare_cached(
        "SELECT id FROM agents WHERE bot_role='project_coordinator' AND project_id=?1 AND deleted_at IS NULL
         UNION SELECT id FROM agents WHERE id IN (SELECT value FROM json_each(?2)) AND kind='bot' AND deleted_at IS NULL",
    )?;
    let of = query.query_map((project, serde_json::to_string(leads)?), |r| r.get(0))?;
    let mut all = Vec::new();
    for bot in of {
        let bot: String = bot?;
        if bots::allows(db, &bot, project)? {
            all.push(bot);
        }
    }
    Ok(all)
}

fn notes(db: &Connection, leads: &[String], project: &str) -> Result<Vec<Note>> {
    let mut all = Vec::new();
    for bot in bots(db, leads, project)? {
        all.extend(memory::at(db, &bot, None)?.notes);
    }
    all.retain(|note| told_there(note, project));
    Ok(all)
}

fn told_there(note: &Note, project: &str) -> bool {
    !note.private && note.project_id.is_some_and(|id| id.to_string() == project)
}

fn of(db: &Connection, project: &str, task: Option<&str>) -> Result<Brief> {
    let instructions: Option<String> = db
        .prepare_cached("SELECT instructions_md FROM projects WHERE id=?")?
        .query_row([project], |r| r.get(0))?;
    let lead = |task: &str| {
        let lead = "SELECT owner_agent_id FROM work_items WHERE id=?";
        db.query_row(lead, [task], |r| r.get::<_, Option<String>>(0))
    };
    let notes = match task {
        Some(task) => notes(db, lead(task)?.as_slice(), project)?,
        None => Vec::new(),
    };
    Ok(Brief {
        told: Told {
            role: mark(instructions.as_deref())?,
            notes: notes.iter().map(|note| note.id).collect(),
        },
        instructions,
        notes,
    })
}

/// How it is kept that somebody was told these instructions.
fn mark(instructions: Option<&str>) -> Result<String> {
    Ok(canonical_content_sha256(&json!(instructions))?)
}

/// The same of a project without any.
pub(super) fn nothing() -> Result<String> {
    mark(None)
}

/// For the turn that `turn` is, if it works in a project.
pub(super) fn for_turn(db: &Connection, turn: &str) -> Result<Option<Brief>> {
    let project: Option<String> = db
        .prepare_cached(
            "SELECT a.project_id FROM physical_sessions p JOIN agents a ON a.id=p.agent_id
             WHERE p.id=? AND a.kind='session' AND a.project_id IS NOT NULL",
        )?
        .query_row([turn], |r| r.get(0))
        .optional()?;
    let Some(project) = project else {
        return Ok(None);
    };
    // Who works on what somebody outside wrote is told what the user says to all, and no notes.
    let task = results::worked(db, turn)?;
    of(db, &project, task.as_deref()).map(Some)
}

/// Whether the agent of this turn goes by something that has changed since. One that was told nothing
/// goes by nothing.
pub(super) fn stale(db: &Connection, turn: &str) -> Result<bool> {
    let told: Option<String> = db
        .prepare_cached("SELECT told_json FROM physical_sessions WHERE id=?")?
        .query_row([turn], |r| r.get(0))?;
    let Some(told) = told else { return Ok(false) };
    let told: Told = serde_json::from_str(&told)?;
    let Some(now) = for_turn(db, turn)? else {
        return Ok(false);
    };
    let task = results::worked(db, turn)?;
    let gone = told.notes.iter().any(|id| !now.told.notes.contains(id));
    Ok(now.told.role != told.role || gone || !lacks(&now, &told, task.as_deref()).is_empty())
}

/// The notes that who was `told` this does not have. What its own `task` showed it knows.
fn lacks(now: &Brief, told: &Told, task: Option<&str>) -> Vec<i64> {
    let own = |note: &&Note| {
        let of = note.source["tasks"].as_array().into_iter().flatten();
        note.source["result"].is_string()
            && of.filter_map(|id| id.as_str()).any(|id| Some(id) == task)
    };
    let new = now
        .notes
        .iter()
        .filter(|note| !told.notes.contains(&note.id));
    new.filter(|note| !own(note)).map(|note| note.id).collect()
}

/// The turn that `agent` takes now goes by something older. What cannot be taken back waits.
pub(super) fn refuse(db: &Connection, agent: &str) -> Result<()> {
    let turn: Option<String> = db
        .prepare_cached(
            "SELECT p.id FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
             WHERE a.id=? AND a.kind='session' AND p.status='delivering'",
        )?
        .query_row([agent], |r| r.get(0))
        .optional()?;
    match turn {
        Some(turn) if stale(db, &turn)? => Err(StoreError::CannotRun(STALE)),
        _ => Ok(()),
    }
}

/// The agent asks for it in its turn, and knows it from then on.
fn look(tx: &Transaction<'_>, turn: PhysicalSessionId) -> Result<Brief> {
    let turn = turn.to_string();
    let now = for_turn(tx, &turn)?.ok_or(StoreError::Forbidden)?;
    tx.execute(
        "UPDATE physical_sessions SET told_json=json_patch(told_json,?) WHERE id=? AND told_json IS NOT NULL",
        (serde_json::to_string(&now.told)?, &turn),
    )?;
    Ok(now)
}

/// Where each open run stands with what is noted now.
fn given(db: &Connection, project: &str) -> Result<Vec<GivenTo>> {
    let mut query = db.prepare_cached(
        "SELECT r.task_id,p.id,p.status='delivering'
         FROM runs r JOIN work_items w ON w.id=r.task_id AND w.project_id=?1
         JOIN physical_sessions p ON p.agent_id=r.agent_id AND p.told_json IS NOT NULL
         WHERE r.outcome IS NULL ORDER BY r.task_id,p.ordinal",
    )?;
    let rows = query.query_map([project], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, bool>(2)?,
        ))
    })?;
    let mut all: Vec<GivenTo> = Vec::new();
    for row in rows {
        let (task, turn, running) = row?;
        let told: String = db.query_row(
            "SELECT told_json FROM physical_sessions WHERE id=?",
            [&turn],
            |r| r.get(0),
        )?;
        let told: Told = serde_json::from_str(&told)?;
        let task_id = task.parse().map_err(|_| StoreError::Reconcile)?;
        let now = of(db, project, Some(&task))?;
        all.retain(|one| one.task != task_id);
        let waiting = lacks(&now, &told, Some(&task));
        all.push(GivenTo {
            task: task_id,
            state: match (now.told.role != told.role || !waiting.is_empty(), running) {
                (true, _) => "waiting",
                (false, true) => "told",
                (false, false) => "answered",
            }
            .into(),
            waiting,
        });
    }
    Ok(all)
}

/// The Sessions that were told a note for which `which` holds, of the row `n`.
pub(super) fn told_of(
    db: &Connection,
    which: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<AgentId>> {
    let mut query = db.prepare(&format!(
        "SELECT DISTINCT p.agent_id FROM physical_sessions p JOIN agents a ON a.id=p.agent_id AND a.kind='session' AND a.deleted_at IS NULL,
           json_each(p.told_json,'$.notes') t JOIN bot_notes n ON n.id=t.value WHERE {which} ORDER BY 1"
    ))?;
    let ids = query.query_map(args, |r| r.get::<_, String>(0))?;
    ids.map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
        .collect()
}

impl BriefStore for StorePool {
    async fn brief(&self, turn: PhysicalSessionId) -> StoreResult<Option<Brief>> {
        self.reading(move |db| for_turn(db, &turn.to_string()))
            .await
    }

    async fn look_at_brief(&self, turn: PhysicalSessionId) -> StoreResult<Brief> {
        self.queued(move |tx| look(tx, turn)).await
    }

    async fn project_context(&self, id: ProjectId) -> StoreResult<ProjectContext> {
        self.reading(move |db| {
            let id = id.to_string();
            let instructions = project::settings(db, &id)?.instructions;
            let leads: Vec<String> = db
                .prepare_cached("SELECT DISTINCT owner_agent_id FROM work_items WHERE project_id=? AND owner_agent_id IS NOT NULL")?
                .query_map([&id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut all = Vec::new();
            for bot in bots(db, &leads, &id)? {
                all.extend(memory::history(db, &bot)?);
            }
            all.retain(|note| told_there(note, &id));
            let (notes, earlier) = all.into_iter().partition(|note| note.until_version.is_none());
            Ok(ProjectContext {
                instructions,
                notes,
                earlier,
                given_to: given(db, &id)?,
            })
        })
        .await
    }
}
