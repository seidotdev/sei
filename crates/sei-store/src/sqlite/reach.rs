//! One more repository for work that is under way. It gets a copy of its own beside the files that
//! it has. What the project does not have, only the user can add, and is asked for that.
use super::{
    Result, StoreError, StorePool, project, race, results,
    runs::{Check, against, refused},
    steps, ways, workspaces,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{PhysicalSessionId, WorkspaceId},
    schema::CheckoutKind,
    store::{Asked, Reach, ReachStore, StoreResult},
};
use serde_json::{Value, json};

/// Most that one piece of work has at once.
const MOST: usize = 10;

struct Work {
    task: String,
    agent: String,
    project: String,
}

fn work(db: &Connection, turn: PhysicalSessionId) -> Result<Work> {
    let physical = turn.to_string();
    let (task, project) = results::worker(db, &physical)?.ok_or(StoreError::CannotRun(
        "only work on a Task of the user's own can get another repository",
    ))?;
    let not = [
        (
            race::IN,
            "a candidate of a race works in the one repository that all of them got",
        ),
        (
            ways::IS,
            "work that only looks into something has one repository; say in what you hand in which other it needs",
        ),
    ];
    if let Some(why) = against(db, &task, &not)? {
        return Err(StoreError::CannotRun(why));
    }
    let agent = db.query_row(
        "SELECT agent_id FROM physical_sessions WHERE id=?",
        [&physical],
        |r| r.get(0),
    )?;
    Ok(Work {
        task,
        agent,
        project,
    })
}

fn reach(db: &Connection, turn: PhysicalSessionId) -> Result<Reach> {
    let work = work(db, turn)?;
    let place: String = db.query_row(
        "SELECT workspace_id FROM agents WHERE id=?",
        [&work.agent],
        |r| r.get(0),
    )?;
    let workspace = workspaces::view(db, &place)?;
    if !workspace.managed
        || workspace.kind == CheckoutKind::Directory
        || sei_types::sandbox::place(std::path::Path::new(&workspace.root_path)).is_some()
    {
        return Err(StoreError::CannotRun(
            "you do not work in a copy that Sei made outside of a sandbox, so no other repository can come \
             beside it. Hand in what you have, and say which repository the rest needs",
        ));
    }
    Ok(Reach {
        project_id: work.project.parse().map_err(|_| StoreError::Reconcile)?,
        workspace,
        known: project::repositories(db, &work.project)?,
    })
}

/// `new` is there now, beside what the work has. Without a list so far, that is `own`.
fn add(tx: &Transaction<'_>, turn: PhysicalSessionId, own: &Value, new: &Value) -> Result<()> {
    let now = reach(tx, turn)?;
    let (name, path) = (&new["name"], &new["repoPath"]);
    if !(now.known.iter()).any(|one| *name == one.name && *path == one.path) {
        return Err(StoreError::CannotRun(
            "the project does not have that any more",
        ));
    }
    let mut all = match now.workspace.repos {
        Some(Value::Array(all)) => all,
        _ => vec![own.clone()],
    };
    if all.iter().any(|one| one["name"] == *name) {
        return Ok(());
    }
    if all.len() >= MOST {
        return Err(StoreError::CannotRun(
            "10 repositories are the most at once",
        ));
    }
    let mut new = new.clone();
    // The run goes on with it once this turn has ended.
    new["new"] = json!(true);
    all.push(new);
    tx.execute(
        "UPDATE checkouts SET repos_json=? WHERE id=?",
        (
            json!(all).to_string(),
            now.workspace.checkout_id.to_string(),
        ),
    )?;
    Ok(())
}

/// Tells whoever works in several repositories where each is.
pub(super) fn places(db: &Connection, workspace: Option<WorkspaceId>) -> Result<Option<String>> {
    let Some(workspace) = workspace else {
        return Ok(None);
    };
    let all: Option<String> = db.query_row(
        "SELECT c.repos_json FROM workspaces k JOIN checkouts c ON c.id=k.checkout_id WHERE k.id=?",
        [workspace.to_string()],
        |r| r.get(0),
    )?;
    let all: Vec<Value> = match all {
        Some(all) => serde_json::from_str(&all)?,
        None => return Ok(None),
    };
    if all.len() < 2 {
        return Ok(None);
    }
    let mut told = String::from("You work in these repositories, each in a copy of its own:");
    for one in &all {
        told.push_str(&line(one));
    }
    told.push_str(
        "\nBefore you change one, read the instructions that it has, such as its `AGENTS.md`.",
    );
    Ok(Some(told))
}

fn line(one: &Value) -> String {
    let text = |key: &str| one[key].as_str().unwrap_or_default();
    format!("\n- {}: {}", text("name"), text("worktreePath"))
}

/// What came while `agent` was at its last turn, and is not said yet.
pub(super) fn came(tx: &Transaction<'_>, agent: &str) -> Result<Option<String>> {
    let found: Option<(String, String)> = tx
        .prepare_cached(
            "SELECT c.id,c.repos_json FROM agents a JOIN workspaces k ON k.id=a.workspace_id JOIN checkouts c ON c.id=k.checkout_id
             WHERE a.id=? AND EXISTS(SELECT 1 FROM json_each(c.repos_json) m WHERE m.value->>'$.new'=1)",
        )?
        .query_row([agent], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((checkout, all)) = found else {
        return Ok(None);
    };
    let mut all: Vec<Value> = serde_json::from_str(&all)?;
    let mut told = String::from("You can work in these repositories now as well:");
    for one in &mut all {
        if one
            .as_object_mut()
            .and_then(|one| one.remove("new"))
            .is_some()
        {
            told.push_str(&line(one));
        }
    }
    tx.execute(
        "UPDATE checkouts SET repos_json=? WHERE id=?",
        (json!(all).to_string(), checkout),
    )?;
    told.push_str(
        "\nEach is a copy of its own, on a branch of its own. Read the instructions that it has, such \
         as its `AGENTS.md`, and go on with your Task.",
    );
    Ok(Some(told))
}

/// The user was asked for it in this run and agreed.
fn agreed(db: &Connection, turn: PhysicalSessionId, sha256: &str) -> Result<bool> {
    let work = work(db, turn)?;
    Ok(db
        .prepare_cached(
            "SELECT 1 FROM gates g JOIN runs r ON r.id=g.payload_json->>'$.run_id' JOIN json_each(g.payload_json,'$.requests') q
             WHERE r.agent_id=? AND r.outcome IS NULL AND g.status='approved' AND q.value->>'$.sha256'=?",
        )?
        .exists((&work.agent, sha256))?)
}

fn ask(tx: &Transaction<'_>, turn: PhysicalSessionId, asked: Asked) -> Result<()> {
    let work = reach(tx, turn).and_then(|_| work(tx, turn))?;
    // Nobody is asked for what could not go on.
    let task = work.task.parse().map_err(|_| StoreError::Reconcile)?;
    refused(tx, task, Check::GoOn)?;
    steps::ask(tx, &work.agent, turn, asked)
}

impl ReachStore for StorePool {
    async fn reach(&self, turn: PhysicalSessionId) -> StoreResult<Reach> {
        self.reading(move |db| reach(db, turn)).await
    }

    async fn add_copy(&self, turn: PhysicalSessionId, own: Value, new: Value) -> StoreResult<()> {
        self.queued(move |tx| add(tx, turn, &own, &new)).await
    }

    async fn repository_agreed(&self, turn: PhysicalSessionId, sha256: &str) -> StoreResult<bool> {
        let sha256 = sha256.to_owned();
        self.reading(move |db| agreed(db, turn, &sha256)).await
    }

    async fn ask_repository(&self, turn: PhysicalSessionId, asked: Asked) -> StoreResult<()> {
        self.queued(move |tx| ask(tx, turn, asked.clone())).await
    }
}
