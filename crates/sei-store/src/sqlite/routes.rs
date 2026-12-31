//! Where work goes that a Bot starts without asking. The user lets it run on named models, each with
//! the place that this one sends what it is told to. That is known only once a harness runs, so it is
//! looked at again before anything is said to it.
use super::{Result, StoreError, StorePool, bots, limits, project::NOW, runs::against, session};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId, WorkItemId},
    store::{Choice, Destination, Lane, Limit, Refused, Route, StoreResult},
};
use serde_json::Value;

/// The permission `g` holds for the harness `?h` and the model `?m`.
fn covers(choice: &Choice) -> String {
    let text = |of: &str| format!("'{}'", of.replace('\'', "''"));
    let model = choice.model.as_deref().map_or("NULL".into(), text);
    format!(
        "EXISTS(SELECT 1 FROM json_each(g.policy_json,'$.on') o WHERE o.value->>'$.provider'={} AND o.value->>'$.model' IS {model})",
        text(&choice.provider)
    )
}

/// The permission of this kind that holds now for `choice`, if one does, and what it says.
pub(super) fn granted(
    db: &Connection,
    (bot, project): (&str, &str),
    what: &str,
    choice: &Choice,
    and: &str,
) -> Result<Option<(String, String)>> {
    Ok(db
        .query_row(
            &format!(
                "SELECT g.id,g.policy_json FROM standing_grants g WHERE g.bot_id=?1 AND g.project_id=?2
                   AND g.grant_kind='auto_dispatch' AND g.scope=?3 AND {}
                   AND g.revoked_at IS NULL AND g.suspended_at IS NULL AND g.expires_at>{NOW} AND {and}
                 ORDER BY g.rowid DESC LIMIT 1",
                covers(choice)
            ),
            (bot, project, what),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Where `choice` last sent what it was told, in this project if it ran there.
fn known(db: &Connection, project: &str, choice: &Choice) -> Result<Option<Destination>> {
    let last: Option<String> = db
        .query_row(
            "SELECT p.destination_json FROM physical_sessions p JOIN agents a ON a.id=p.agent_id
             LEFT JOIN workspaces w ON w.id=a.workspace_id
             WHERE p.provider=?1 AND p.destination_json->>'$.endpoint' IS NOT NULL AND p.destination_json->>'$.account' IS NOT NULL
             ORDER BY w.project_id IS ?2 DESC,?3 IS NULL OR p.model IS ?3 DESC,p.rowid DESC LIMIT 1",
            (&choice.provider, project, &choice.model),
            |r| r.get(0),
        )
        .optional()?;
    Ok(last.map(|last| serde_json::from_str(&last)).transpose()?)
}

/// What the user now allows: each of these, and where it goes.
pub(super) fn of(
    db: &Connection,
    lanes: &[Lane],
    project: &str,
    on: &[Choice],
) -> Result<Vec<Route>> {
    let mut all: Vec<Route> = Vec::new();
    for choice in on {
        if all.iter().any(|route| route.choice == *choice) {
            continue;
        }
        // The Bot itself uses the harness's own login, also where the project has an account.
        let to = match limits::first(db, lanes, project, &choice.provider)? {
            Some(lane) => Some(lane.to.clone()),
            None => known(db, project, choice)?,
        };
        let to = to.ok_or_else(|| {
            StoreError::Refused(format!(
                "Sei cannot tell yet where {} sends what it is told, and for whom. Run something \
                 on it once, and allow it then",
                bots::runs_on(choice)
            ))
        })?;
        all.push(Route {
            choice: choice.clone(),
            to,
        });
    }
    Ok(all)
}

pub(super) fn listed(policy: &Value) -> Result<Vec<Route>> {
    Ok(match &policy["on"] {
        Value::Null => Vec::new(),
        on => serde_json::from_value(on.clone())?,
    })
}

/// Nothing starts by itself on `choice` in this project any more, whatever let it. The rest of what
/// was allowed stays, for as long as it was.
pub(super) fn not_on(
    tx: &Transaction<'_>,
    bot: &str,
    project: &str,
    choice: &Choice,
) -> Result<()> {
    let held: Vec<(String, String)> = tx
        .prepare(&format!(
            "SELECT id,policy_json FROM standing_grants g WHERE bot_id=? AND project_id=? AND grant_kind='auto_dispatch'
               AND revoked_at IS NULL AND {}",
            covers(choice)
        ))?
        .query_map([bot, project], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if held.is_empty() {
        return Err(StoreError::CannotRun(
            "nothing was allowed to start by itself on that in this project",
        ));
    }
    for (id, policy) in held {
        let mut policy: Value = serde_json::from_str(&policy)?;
        let mut on = listed(&policy)?;
        on.retain(|route| route.choice != *choice);
        let why = if on.is_empty() {
            "withdrawn"
        } else {
            "replaced"
        };
        tx.execute(
            &format!("UPDATE standing_grants SET revoked_at={NOW},revoked_reason=? WHERE id=?"),
            (why, &id),
        )?;
        if on.is_empty() {
            continue;
        }
        policy["on"] = serde_json::to_value(on)?;
        tx.execute(
            &format!(
                "INSERT INTO standing_grants(id,bot_id,project_id,scope,model,grant_kind,policy_json,granted_by_member,granted_by_device,expires_at,suspended_at,created_at)
                 SELECT ?2,bot_id,project_id,scope,model,grant_kind,?3,granted_by_member,granted_by_device,expires_at,suspended_at,{NOW}
                 FROM standing_grants WHERE id=?1"
            ),
            (&id, format!("grt_{}", ulid::Ulid::generate()), policy.to_string()),
        )?;
    }
    Ok(())
}

/// `task` started, or goes on, by this permission and not because a person said so.
pub(super) fn by(tx: &Transaction<'_>, task: &str, grant: Option<&str>) -> Result<()> {
    tx.execute(
        "UPDATE work_items SET granted_by=?2 WHERE id=?1 AND granted_by IS NOT ?2",
        (task, grant),
    )?;
    Ok(())
}

/// What the Task that this Session works on may run on without a person. `None` if a person said
/// what it does. What counts is what the Bot that leads it now has: a permission that was renewed as it
/// is now, and none that is over or suspended.
fn bound(db: &Connection, session: &str) -> Result<Option<Vec<Route>>> {
    let policy: Option<Option<String>> = db
        .query_row(
            &format!("SELECT (SELECT iif(n.revoked_at IS NOT NULL AND n.revoked_reason NOT IN ('model_changed','replaced')
                   OR n.suspended_at IS NOT NULL OR n.expires_at<={NOW},NULL,n.policy_json)
                 FROM standing_grants n WHERE n.bot_id=w.owner_agent_id AND n.project_id=g.project_id AND n.scope=g.scope ORDER BY n.rowid DESC LIMIT 1)
             FROM runs r JOIN work_items w ON w.id=r.task_id JOIN standing_grants g ON g.id=w.granted_by
             WHERE r.agent_id=? AND r.outcome IS NULL"),
            [session],
            |r| r.get(0),
        )
        .optional()?;
    let Some(policy) = policy else {
        return Ok(None);
    };
    let policy: Value = serde_json::from_str(policy.as_deref().unwrap_or("{}"))?;
    listed(&policy).map(Some)
}

/// Note where this turn goes, and say why it may not go there.
fn may_go(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    to: &Destination,
) -> Result<Option<Refused>> {
    let turn = turn.to_string();
    let (session, provider, model): (String, String, Option<String>) = tx.query_row(
        "UPDATE physical_sessions SET destination_json=? WHERE id=? RETURNING agent_id,provider,model",
        (serde_json::to_string(to)?, &turn),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let Some(routes) = bound(tx, &session)? else {
        return Ok(None);
    };
    let known = to.endpoint.is_some() && to.account.is_some();
    // One that the harness chose by itself was allowed as that.
    let same = |route: &&Route| {
        route.choice.provider == provider
            && (route.choice.model.is_none() || route.choice.model == model)
    };
    let reason = match routes.iter().find(same) {
        Some(route) if known && route.to == *to => return Ok(None),
        _ if !known => "Sei could not tell where this would send what it is told, or for whom",
        Some(_) => {
            "this would send what it is told somewhere else, for another account or by other rules \
             than you allowed"
        }
        None => "you did not let work start by itself on this, or not any more",
    };
    Ok(Some(Refused {
        why: Limit::Elsewhere,
        reason: format!(
            "{reason}, so nothing was sent. If you run it yourself, it goes there; \
             `sei bot policy set` allows it for later as well"
        ),
    }))
}

/// The Bot has a Task that it leads go on with something else that the user allowed.
fn run_on(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    task: WorkItemId,
    choice: &Choice,
) -> Result<()> {
    let bot = bots::speaking(tx, &turn.to_string())?;
    let id = task.to_string();
    let refused = [
        (
            "w.kind<>'task' OR w.lifecycle<>'open'",
            "this Task is closed",
        ),
        (
            "w.held_by_member_id IS NOT NULL",
            "the user has taken it over; what it runs on is theirs to say",
        ),
        (
            super::race::IN,
            "each candidate of a race stays on what it was started on",
        ),
        (
            "coalesce(w.way_json->>'$.fixed',0)=1 OR (w.way_json->'$.worker' IS NOT NULL AND w.granted_by IS NULL)",
            "the user said what does this Task; ask them if it should be something else",
        ),
        (
            "w.bound_agent_id IS NULL",
            "it did not run yet; say what is to do it when you suggest it",
        ),
    ];
    let row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT project_id,bound_agent_id FROM work_items WHERE id=? AND owner_agent_id=?",
            (&id, &bot),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((project, session)) = row else {
        return Err(StoreError::CannotRun(
            "you are not in charge of such a Task",
        ));
    };
    if let Some(why) = against(tx, &id, &refused)? {
        return Err(StoreError::CannotRun(why));
    }
    let grant = granted(tx, (&bot, &project), bots::START, choice, "1")?;
    let (grant, _) = grant.ok_or_else(|| {
        StoreError::Refused(format!(
            "the user did not let work start by itself on {} in this project; tell them why you \
             would use it, and they can switch the Session themselves",
            bots::runs_on(choice)
        ))
    })?;
    session::moved(tx, &session.unwrap_or_default(), choice)?;
    by(tx, &id, Some(&grant))
}

impl StorePool {
    /// Note where the model of this turn gets what it is told, and say why it may not if nobody
    /// was asked about that.
    pub async fn may_go(
        &self,
        turn: PhysicalSessionId,
        to: &Destination,
    ) -> StoreResult<Option<Refused>> {
        let to = to.clone();
        self.queued(move |tx| may_go(tx, turn, &to)).await
    }

    /// Where the Session's turn may go, if a person did not start it.
    pub async fn routes(&self, session: AgentId) -> StoreResult<Option<Vec<Route>>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| bound(db, &session.to_string())))
            .await
            .map_err(Into::into)
    }

    pub async fn run_on(
        &self,
        turn: PhysicalSessionId,
        task: WorkItemId,
        choice: Choice,
    ) -> StoreResult<()> {
        self.queued(move |tx| run_on(tx, turn, task, &choice)).await
    }

    /// The Task that the Session carries out at this moment.
    pub async fn works_on(&self, session: AgentId) -> StoreResult<Option<WorkItemId>> {
        let pool = self.clone();
        let of = "SELECT task_id FROM runs WHERE agent_id=? AND outcome IS NULL";
        let task: Option<String> = blocking::unblock(move || {
            pool.read(|db| {
                Ok(db
                    .query_row(of, [session.to_string()], |r| r.get(0))
                    .optional()?)
            })
        })
        .await?;
        task.map(|id| id.parse().map_err(|_| StoreError::Reconcile.into()))
            .transpose()
    }
}
