//! The emergency stop: one mark, on the Space, a project or a Goal, that every start asks for in its own
//! transaction. What it found at work is read from the history, so a restart knows as much.
use super::{
    Result, StoreError, StorePool, effects,
    project::NOW,
    session::{self, OBSERVED, caller_key, prior_receipt, receipt},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, ProjectId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{
        StopScope, StopStore, StopView, StoppedTurn, StoreCaller, StoreResult, SuspendedGrant,
    },
};
use serde_json::json;

const STOP: &str = "estop.trigger";
const RELEASE: &str = "estop.release";
pub(super) const WHY: &str = "an emergency stop is in force; see `sei estop --status`";
/// The whole Space is stopped.
pub(super) const SPACE: &str = "EXISTS(SELECT 1 FROM space_state WHERE estop_at IS NOT NULL)";
/// The agent `a` works on something that is stopped, or is a part of what is.
const OF_GOAL: &str = "EXISTS(WITH RECURSIVE up(id) AS (SELECT w.id FROM work_items w WHERE a.id IN (w.active_agent_id,w.bound_agent_id)
      UNION SELECT coalesce(x.parent_id,x.goal_id) FROM work_items x JOIN up ON x.id=up.id WHERE coalesce(x.parent_id,x.goal_id) IS NOT NULL)
    SELECT 1 FROM up JOIN work_items p ON p.id=up.id WHERE p.estop_at IS NOT NULL)";
/// The project of the Task or Goal `w` is paused.
pub(super) const PAUSED: (&str, &str) = (
    "EXISTS(SELECT 1 FROM projects z WHERE z.id=w.project_id AND z.paused_at IS NOT NULL)",
    "the project is paused; `sei project resume` lets it go on",
);
/// The same for the agent `a`.
const PAUSED_OF: &str =
    "EXISTS(SELECT 1 FROM projects z WHERE z.id=a.project_id AND z.paused_at IS NOT NULL)";

/// Refused if a stop keeps this agent from taking a turn. The coordinators may still answer when
/// the Space is stopped: they only look things up, and a person needs somebody to ask.
pub(super) fn refuse(db: &Connection, agent: &str) -> Result<()> {
    let stopped = db
        .prepare_cached(&format!(
            "SELECT {SPACE} AND coalesce(a.bot_role,'specialist')='specialist' OR {OF_GOAL},
               a.kind='session' AND {PAUSED_OF} FROM agents a WHERE a.id=?"
        ))?
        .query_row([agent], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (stopped, paused) = stopped.unwrap_or_default();
    allow(stopped)?;
    if paused {
        return Err(StoreError::CannotRun(PAUSED.1));
    }
    Ok(())
}

/// Refused while the project is paused.
pub(super) fn refuse_in(db: &Connection, project: &str) -> Result<()> {
    let paused = db
        .prepare_cached("SELECT 1 FROM projects WHERE id=? AND paused_at IS NOT NULL")?
        .exists([project])?;
    match paused {
        true => Err(StoreError::CannotRun(PAUSED.1)),
        false => Ok(()),
    }
}

/// The same for a Session that is only about to be made.
pub(super) fn refuse_new(db: &Connection, goal: Option<&str>) -> Result<()> {
    allow(db.query_row(
        &format!(
            "SELECT {SPACE} OR EXISTS(SELECT 1 FROM work_items w WHERE w.id=? AND ({OF_WORK}))"
        ),
        [goal],
        |r| r.get(0),
    )?)
}

/// The Task or Goal `w`, or anything that it is a part of, is stopped.
pub(super) const OF_WORK: &str = "EXISTS(WITH RECURSIVE up(id) AS (SELECT w.id UNION SELECT coalesce(x.parent_id,x.goal_id) FROM work_items x JOIN up ON x.id=up.id
       WHERE coalesce(x.parent_id,x.goal_id) IS NOT NULL) SELECT 1 FROM up JOIN work_items p ON p.id=up.id WHERE p.estop_at IS NOT NULL) OR (SELECT estop_at FROM space_state WHERE singleton=1) IS NOT NULL";

pub(super) fn of_work(db: &Connection, id: &str) -> Result<bool> {
    Ok(super::runs::against(db, id, &[(OF_WORK, WHY), PAUSED])?.is_some())
}

fn allow(stopped: bool) -> Result<()> {
    match stopped {
        true => Err(StoreError::CannotRun(WHY)),
        false => Ok(()),
    }
}

/// This version of Sei was withdrawn for what the action `e` does towards the outside.
pub(super) const BARRED: &str = "EXISTS(SELECT 1 FROM barred b WHERE b.ability=CASE
    WHEN e.connector_id IS NOT NULL THEN 'channel' WHEN e.action='client_call' THEN 'call'
    WHEN e.action='request' THEN 'request' WHEN e.action='line' THEN 'deliver' WHEN e.action GLOB 'git:*' THEN 'push' END)";
pub(super) const BARRED_WHY: &str = "this version of Sei was withdrawn because of how it does this, so it begins nothing of the kind; \
     see `sei update status`";

/// Why the action towards the outside `id` is held back, if it is.
pub(super) fn holds(db: &Connection, id: &str) -> Result<Option<&'static str>> {
    let barred = format!("SELECT {BARRED} FROM effect_receipts e WHERE e.operation_id=?");
    if db.query_row(&barred, [id], |r| r.get(0))? {
        return Ok(Some(BARRED_WHY));
    }
    let stopped: bool = db.query_row(
        &format!(
            "SELECT {SPACE} OR EXISTS(SELECT 1 FROM work_items w WHERE w.id=e.work_item_id AND ({OF_WORK} OR {}))
               OR EXISTS(SELECT 1 FROM agents a WHERE a.id=e.agent_id AND ({OF_GOAL} OR {PAUSED_OF}))
             FROM effect_receipts e WHERE e.operation_id=?",
            PAUSED.0
        ),
        [id],
        |r| r.get(0),
    )?;
    Ok(stopped.then_some(WHY))
}

fn marked(db: &Connection, scope: StopScope) -> Result<Option<String>> {
    Ok(match scope {
        StopScope::Space => db.query_row("SELECT estop_at FROM space_state", [], |r| r.get(0))?,
        StopScope::Goal { goal_id } => db
            .query_row(
                "SELECT estop_at FROM work_items WHERE id=? AND kind='goal'",
                [goal_id.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::CannotRun("there is no such Goal"))?,
        StopScope::Project { project_id } => db
            .query_row(
                "SELECT paused_at FROM projects WHERE id=? AND archived_at IS NULL AND deleted_at IS NULL",
                [project_id.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::CannotRun(
                "there is no such project, or it is archived; `sei project restore` brings it back",
            ))?,
    })
}

fn mark(tx: &Transaction<'_>, scope: StopScope, to: &str) -> Result<()> {
    match scope {
        StopScope::Space => tx.execute(&format!("UPDATE space_state SET estop_at={to}"), [])?,
        StopScope::Goal { goal_id } => tx.execute(
            &format!("UPDATE work_items SET estop_at={to},updated_at={NOW} WHERE id=?"),
            [goal_id.to_string()],
        )?,
        StopScope::Project { project_id } => tx.execute(
            &format!("UPDATE projects SET paused_at={to},updated_at={NOW} WHERE id=?"),
            [project_id.to_string()],
        )?,
    };
    Ok(())
}

fn stop(tx: &Transaction<'_>, by: &StoreCaller, key: &str, scope: StopScope) -> Result<StopView> {
    let caller = asked_by(tx, by, key)?;
    let digest = canonical_content_sha256(&json!(scope))?;
    let before = marked(tx, scope)?;
    if let Some(at) = prior_receipt(tx, &caller, key, STOP, &digest)? {
        let at: String = serde_json::from_str(&at)?;
        if before.as_ref() != Some(&at) {
            return Err(StoreError::CannotRun(
                "that stop was released since; ask for a new one",
            ));
        }
        return view(tx, scope, at);
    }
    // One that is in force already keeps its time.
    let now = match scope {
        StopScope::Project { .. } => "paused_at",
        _ => "estop_at",
    };
    mark(tx, scope, &format!("coalesce({now},{NOW})"))?;
    let at = marked(tx, scope)?.ok_or(StoreError::Reconcile)?;
    if scope == StopScope::Space {
        tx.execute(
            "UPDATE standing_grants SET suspended_at=?1
             WHERE revoked_at IS NULL AND suspended_at IS NULL AND julianday(expires_at)>julianday('now')",
            [&at],
        )?;
    }
    receipt(tx, &caller, key, STOP, &digest, &at)?;
    view(tx, scope, at)
}

fn release(
    tx: &Transaction<'_>,
    by: &StoreCaller,
    key: &str,
    scope: StopScope,
    seen: &str,
    ids: &[String],
) -> Result<()> {
    let caller = asked_by(tx, by, key)?;
    let digest = canonical_content_sha256(&json!({ "stop": scope, "at": seen, "restore": ids }))?;
    if prior_receipt(tx, &caller, key, RELEASE, &digest)?.is_some() {
        return Ok(());
    }
    // Somebody may have released it and stopped again, for a reason this caller has not seen.
    if marked(tx, scope)?.as_deref() != Some(seen) {
        return Err(StoreError::CannotRun(
            "this is not the stop that is in force now; look at `sei estop --status` again",
        ));
    }
    if scope != StopScope::Space && !ids.is_empty() {
        return Err(StoreError::CannotRun(
            "stopping a Goal or a project suspends no permission",
        ));
    }
    mark(tx, scope, "NULL")?;
    for id in ids {
        restore(tx, id, None)?;
    }
    receipt(tx, &caller, key, RELEASE, &digest, &())
}

/// Let one suspended permission hold again.
pub(super) fn restore(tx: &Transaction<'_>, id: &str, bot: Option<&str>) -> Result<()> {
    let restored = tx.execute(
        &format!(
            "UPDATE standing_grants AS g SET suspended_at=NULL WHERE id=?1 AND (?2 IS NULL OR bot_id=?2)
               AND suspended_at IS NOT NULL AND revoked_at IS NULL AND julianday(expires_at)>julianday('now')
               AND NOT EXISTS(SELECT 1 FROM paired_devices d WHERE d.id=g.granted_by_device AND d.revoked_at IS NOT NULL)
               AND NOT {SPACE}"
        ),
        (id, bot),
    )?;
    match restored {
        1 => Ok(()),
        _ => Err(StoreError::CannotRun(
            "only a suspended permission that was not withdrawn and has not run out can hold again, and only when nothing is stopped",
        )),
    }
}

fn asked_by(tx: &Transaction<'_>, by: &StoreCaller, key: &str) -> Result<String> {
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    caller_key(tx, by)
}

fn view(db: &Connection, scope: StopScope, at: String) -> Result<StopView> {
    let (goal, project) = match scope {
        StopScope::Space => (None, None),
        StopScope::Goal { goal_id } => (Some(goal_id.to_string()), None),
        StopScope::Project { project_id } => (None, Some(project_id.to_string())),
    };
    let of = (&at, &goal, &project);
    let turns = db
        .prepare(
            &format!("SELECT a.id,p.id,a.title,p.status,(SELECT {OBSERVED}->>'$.outcome' FROM timeline_events e
                 WHERE e.physical_session_id=p.id AND e.kind='execution.observed' AND e.codec=0 AND {OBSERVED}->>'$.scope'='turn'
                   AND {OBSERVED}->>'$.capture.source'='host' ORDER BY e.seq DESC LIMIT 1)
             FROM physical_sessions p JOIN agents a ON a.id=p.agent_id
             WHERE julianday(p.created_at)<=julianday(?1)
               AND (p.status='delivering' OR EXISTS(SELECT 1 FROM timeline_events e WHERE e.physical_session_id=p.id
                 AND e.kind='execution.observed' AND e.codec=0 AND {OBSERVED}->>'$.scope'='turn'
                 AND {OBSERVED}->>'$.capture.source'='host' AND {OBSERVED}->>'$.outcome' IS NOT NULL
                 AND julianday(e.occurred_at)>=julianday(?1)))
               AND (?2 IS NULL OR EXISTS(SELECT 1 FROM work_items w WHERE w.id IN (WITH RECURSIVE down(id) AS (SELECT ?2 UNION SELECT c.id FROM work_items c JOIN down ON c.parent_id=down.id UNION SELECT c.id FROM work_items c JOIN down ON c.goal_id=down.id) SELECT id FROM down) AND a.id IN (w.active_agent_id,w.bound_agent_id)))
               AND (?3 IS NULL OR (a.project_id=?3 AND a.kind='session'))
             ORDER BY p.created_at,p.id"),
        )?
        .query_map(of, |r| {
            let (status, outcome): (String, Option<String>) = (r.get(3)?, r.get(4)?);
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?, status, outcome))
        })?
        .map(|row| {
            let (session, turn, title, status, outcome) = row?;
            let state = match (status.as_str(), outcome.as_deref()) {
                ("delivering", _) => "stopping",
                // A lost process may well have gone on.
                (_, None | Some("unknown")) => "unknown",
                _ => "stopped",
            };
            Ok(StoppedTurn {
                session_id: session::of(&session)?,
                turn: turn.parse().map_err(|_| StoreError::Reconcile)?,
                title,
                state: state.into(),
            })
        })
        .collect::<Result<_>>()?;
    let outside = db
        .prepare(&format!(
            "SELECT {} FROM effect_receipts e WHERE (state IN ('pending','sending','unknown') OR julianday(updated_at)>=julianday(?1))
               AND (?2 IS NULL OR EXISTS(SELECT 1 FROM work_items w WHERE w.id IN (WITH RECURSIVE down(id) AS (SELECT ?2 UNION SELECT c.id FROM work_items c JOIN down ON c.parent_id=down.id UNION SELECT c.id FROM work_items c JOIN down ON c.goal_id=down.id) SELECT id FROM down) AND (w.id=e.work_item_id OR w.bound_agent_id=e.agent_id)))
               AND (?3 IS NULL OR EXISTS(SELECT 1 FROM work_items w WHERE w.project_id=?3 AND w.id=e.work_item_id)
                 OR EXISTS(SELECT 1 FROM agents a WHERE a.project_id=?3 AND a.id=e.agent_id))
             ORDER BY rowid",
            effects::OF
        ))?
        .query_map(of, effects::view)?
        .collect::<rusqlite::Result<_>>()?;
    type Grant = (String, String, Option<String>, String, String, String);
    let grants: Vec<Grant> = match scope {
        StopScope::Goal { .. } | StopScope::Project { .. } => Vec::new(),
        StopScope::Space => db
            .prepare(
                "SELECT id,bot_id,project_id,grant_kind,scope,expires_at FROM standing_grants
                 WHERE suspended_at IS NOT NULL AND revoked_at IS NULL AND julianday(expires_at)>julianday('now') ORDER BY rowid",
            )?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?
            .collect::<rusqlite::Result<_>>()?,
    };
    let suspended = (grants.into_iter())
        .map(|(id, bot, project, kind, allows, expires_at)| {
            Ok(SuspendedGrant {
                id,
                bot_id: bot.parse::<AgentId>().map_err(|_| StoreError::Reconcile)?,
                project_id: (project.map(|id| id.parse()).transpose())
                    .map_err(|_| StoreError::Reconcile)?,
                kind,
                allows,
                expires_at,
            })
        })
        .collect::<Result<_>>()?;
    Ok(StopView {
        scope,
        at,
        turns,
        outside,
        suspended,
    })
}

fn stops(db: &Connection) -> Result<Vec<StopView>> {
    let mut all = Vec::new();
    if let Some(at) = marked(db, StopScope::Space)? {
        all.push(view(db, StopScope::Space, at)?);
    }
    let marks = |sql: &str| -> Result<Vec<(String, String)>> {
        let mut query = db.prepare(sql)?;
        let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let paused = "SELECT id,paused_at FROM projects WHERE paused_at IS NOT NULL AND archived_at IS NULL AND deleted_at IS NULL ORDER BY paused_at,id";
    for (id, at) in marks(paused)? {
        let project_id: ProjectId = id.parse().map_err(|_| StoreError::Reconcile)?;
        all.push(view(db, StopScope::Project { project_id }, at)?);
    }
    let goals = "SELECT id,estop_at FROM work_items WHERE kind='goal' AND estop_at IS NOT NULL ORDER BY estop_at,id";
    for (id, at) in marks(goals)? {
        let goal_id: WorkItemId = id.parse().map_err(|_| StoreError::Reconcile)?;
        all.push(view(db, StopScope::Goal { goal_id }, at)?);
    }
    Ok(all)
}

impl StopStore for StorePool {
    async fn stop(
        &self,
        caller: &StoreCaller,
        key: &str,
        scope: StopScope,
    ) -> StoreResult<StopView> {
        let (caller, key) = (caller.clone(), key.to_owned());
        self.queued(move |tx| stop(tx, &caller, &key, scope)).await
    }

    async fn release(
        &self,
        caller: &StoreCaller,
        key: &str,
        scope: StopScope,
        at: &str,
        restore: &[String],
    ) -> StoreResult<()> {
        let (caller, key, at) = (caller.clone(), key.to_owned(), at.to_owned());
        let restore = restore.to_vec();
        self.queued(move |tx| release(tx, &caller, &key, scope, &at, &restore))
            .await
    }

    async fn stopped(&self, agent: AgentId) -> StoreResult<bool> {
        let pool = self.clone();
        let refused = move |db: &Connection| match refuse(db, &agent.to_string()) {
            Err(StoreError::CannotRun(_)) => Ok(true),
            other => other.map(|()| false),
        };
        blocking::unblock(move || pool.read(refused))
            .await
            .map_err(Into::into)
    }

    async fn work_stopped(&self, id: WorkItemId) -> StoreResult<bool> {
        self.reading(move |db| of_work(db, &id.to_string())).await
    }

    async fn stops(&self) -> StoreResult<Vec<StopView>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(stops))
            .await
            .map_err(Into::into)
    }
}
