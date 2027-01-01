//! Where work goes that a Bot starts without asking. The user lets it run on named models, each with
//! the place that this one sends what it is told to. That is known only once a harness runs, so it is
//! looked at again before anything is said to it.
use super::{
    Result, StoreError, StorePool, automations, bots, estop, graph, limits, patrols, project::NOW,
    runs::against, session, ways,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, DeviceId, PhysicalSessionId, ProjectId, WorkItemId},
    store::{Choice, Destination, GoalScope, Lane, Limit, Refused, Route, StoreResult},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Another Bot does not get what was allowed to the one before, but it stays bound by it.
pub(super) const HANDED: &str = "another Bot leads it";

/// What the user said of a Goal.
struct Said {
    goal: String,
    scope: GoalScope,
    /// Still, as a limit for all that is a part of the Goal.
    holds: bool,
    /// The user took it back. Otherwise it only ran out, or what it rested on is gone.
    withdrawn: bool,
}

impl Said {
    fn on(&self, project: &str) -> &[Route] {
        match self.holds {
            true => self.scope.projects.get(project).map_or(&[], Vec::as_slice),
            false => &[],
        }
    }

    fn lets(&self, bot: &str) -> bool {
        self.scope.revoked_reason.is_none() && self.scope.bot_id.to_string() == bot
    }
}

/// What was said of each Goal from `item` up, itself included, the nearest first.
fn said(db: &Connection, item: &str) -> Result<Vec<Said>> {
    type Row = (
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        bool,
        bool,
    );
    let rows: Vec<Row> = db
        .prepare_cached(&format!(
            "WITH RECURSIVE up(id,n) AS (SELECT ?1,0 UNION ALL SELECT coalesce(x.parent_id,x.goal_id),n+1 FROM work_items x
               JOIN up ON x.id=up.id WHERE coalesce(x.parent_id,x.goal_id) IS NOT NULL)
             SELECT g.scope,g.id,g.bot_id,g.policy_json,g.expires_at,
               CASE WHEN g.revoked_at IS NOT NULL THEN coalesce(g.revoked_reason,'withdrawn') WHEN g.expires_at<={NOW} THEN 'expired'
                 WHEN g.suspended_at IS NOT NULL THEN 'suspended' END,
               g.expires_at>{NOW} AND g.suspended_at IS NULL AND (g.revoked_at IS NULL OR g.revoked_reason IN ('{HANDED}','model_changed')),
               g.revoked_at IS NOT NULL AND coalesce(g.revoked_reason,'withdrawn')='withdrawn'
             FROM up JOIN standing_grants g ON g.scope=up.id AND g.project_id IS NULL AND g.grant_kind='auto_dispatch'
             WHERE g.rowid=(SELECT max(o.rowid) FROM standing_grants o WHERE o.scope=g.scope AND o.project_id IS NULL AND o.grant_kind='auto_dispatch')
             ORDER BY up.n"
        ))?
        .query_map([item], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(
            |(goal, id, bot, policy, expires_at, revoked_reason, holds, withdrawn)| {
                let policy: Value = serde_json::from_str(&policy)?;
                Ok(Said {
                    goal,
                    holds,
                    withdrawn,
                    scope: GoalScope {
                        id,
                        bot_id: bot.parse().map_err(|_| StoreError::Reconcile)?,
                        projects: serde_json::from_value(policy["projects"].clone())?,
                        max_open: serde_json::from_value(policy["max_open"].clone())?,
                        expires_at,
                        revoked_reason,
                    },
                })
            },
        )
        .collect()
}

pub(super) fn scope_of(db: &Connection, goal: &str) -> Result<Option<GoalScope>> {
    let nearest = said(db, goal)?.into_iter().next();
    Ok(nearest
        .filter(|said| said.goal == goal)
        .map(|said| said.scope))
}

/// Whether all that the user said of the Goals above `task` leaves room for it on `choice`, or for a
/// Goal, which runs on nothing.
pub(super) fn within(
    db: &Connection,
    task: &str,
    project: &str,
    choice: Option<&Choice>,
) -> Result<bool> {
    Ok(beyond(db, task, project, choice)?.is_none())
}

/// What the user did not say of one of those Goals, if that is so.
fn beyond(
    db: &Connection,
    task: &str,
    project: &str,
    choice: Option<&Choice>,
) -> Result<Option<String>> {
    let goal: Option<String> = db
        .prepare_cached("SELECT goal_id FROM work_items WHERE id=?")?
        .query_row([task], |r| r.get(0))?;
    let goal = goal.unwrap_or_default();
    past_all(db, (task, &goal), project, choice, false)
}

/// The same of what begins for `goal` and is no Task yet. With `approved` a person approved that by
/// itself. Then what was said of a Goal has only to leave room for it, also after that ran out, but
/// not once the user took it back.
pub(super) fn past(
    db: &Connection,
    goal: &str,
    project: &str,
    choice: Option<&Choice>,
    approved: bool,
) -> Result<Option<String>> {
    past_all(db, (goal, goal), project, choice, approved)
}

fn past_all(
    db: &Connection,
    (item, goal): (&str, &str),
    project: &str,
    choice: Option<&Choice>,
    approved: bool,
) -> Result<Option<String>> {
    for above in said(db, item)? {
        let on = (above.scope.projects.get(project)).map_or(&[][..], Vec::as_slice);
        let fits = match choice {
            Some(choice) => on.iter().any(|route| route.choice == *choice),
            None => !on.is_empty(),
        };
        let begun: u32 = db
            .prepare_cached(&format!(
                "WITH RECURSIVE down(id) AS (SELECT ?1 UNION SELECT c.id FROM work_items c JOIN down ON c.parent_id=down.id)
                 SELECT count(*) FROM work_items w JOIN down ON down.id=w.id
                 WHERE w.kind='task' AND w.granted_by IS NOT NULL AND w.id<>?2 AND {}",
                graph::UNDONE
            ))?
            .query_row([&above.goal, item], |r| r.get(0))?;
        // Not which one: whoever reads this may not see that.
        let of = match above.goal == goal {
            true => "its Goal",
            false => "a Goal above its own",
        };
        let lacks = match choice {
            _ if approved && above.withdrawn => format!("what was allowed for {of} was taken back"),
            _ if !approved && !above.holds => {
                format!("what was allowed for {of} does not hold any more")
            }
            _ if on.is_empty() => {
                format!("what was allowed for {of} does not hold for this project")
            }
            Some(choice) if !fits => {
                let on = bots::runs_on(choice);
                format!("what was allowed for {of} does not hold for {on}")
            }
            Some(_) if begun >= above.scope.max_open => {
                format!("as many as were allowed for {of} are open already")
            }
            _ => continue,
        };
        return Ok(Some(lacks));
    }
    Ok(None)
}

/// Whether the user let something begin without asking, and if not, what is lacking.
enum May {
    By(String),
    Lacks(String),
    /// Nothing that was said is about this.
    Unsaid,
}

/// Of which Goals, or of which check, the user said that work of this kind begins without asking.
pub(super) fn begins(
    db: &Connection,
    (item, check): (&str, bool),
    (bot, project): (&str, &str),
) -> Result<Vec<String>> {
    let above = said(db, item)?;
    if above.iter().any(|said| said.on(project).is_empty()) || !bots::allows(db, bot, project)? {
        return Ok(Vec::new());
    }
    if check {
        let own = db
            .prepare_cached(&format!(
                "SELECT 1 FROM standing_grants WHERE scope=? AND project_id=? AND bot_id=? AND grant_kind='auto_dispatch'
                   AND revoked_at IS NULL AND suspended_at IS NULL AND expires_at>{NOW}"
            ))?
            .exists([item, project, bot])?;
        return Ok(own.then(|| item.to_owned()).into_iter().collect());
    }
    let its = above.into_iter().filter(|said| said.lets(bot));
    Ok(its.map(|said| said.goal).collect())
}

/// What lets `bot` begin `task` on `choice` without asking, since that is for a Goal it leads.
fn for_goal(
    db: &Connection,
    task: &str,
    (bot, project): (&str, &str),
    choice: Option<&Choice>,
) -> Result<May> {
    let by = (said(db, task)?.into_iter()).find(|said| said.holds && said.lets(bot));
    let Some(by) = by else {
        return Ok(May::Unsaid);
    };
    if !bots::allows(db, bot, project)? {
        return Ok(May::Lacks("its Bot does not work in this project".into()));
    }
    Ok(match beyond(db, task, project, choice)? {
        Some(lacks) => May::Lacks(lacks),
        None => May::By(by.scope.id),
    })
}

/// What the user has to allow for the draft `task` to begin without asking, if it is one that could.
pub(super) fn lacks(db: &Connection, task: &str) -> Result<Option<String>> {
    Ok(match in_goal(db, task)? {
        May::Lacks(why) => Some(why),
        _ => None,
    })
}

/// Let the draft `task` of this Bot begin, if it is for a Goal and the user allowed that.
pub(super) fn begin_in_goal(tx: &Transaction<'_>, task: &str) -> Result<()> {
    let May::By(grant) = in_goal(tx, task)? else {
        return Ok(());
    };
    match graph::approve(tx, task) {
        Ok(()) => by(tx, task, Some(&grant)),
        // It waits for somebody, as any other suggestion does.
        Err(StoreError::CannotRun(_) | StoreError::Seals(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

fn in_goal(db: &Connection, task: &str) -> Result<May> {
    let plain = [(
        "w.plan_status<>'draft' OR w.lifecycle<>'open' OR w.cancel_at IS NOT NULL OR w.parent_id IS NOT w.goal_id OR w.goal_id IS NULL
           OR w.owner_agent_id IS NULL OR w.project_id IS NULL
           OR w.plan_artifact_json IS NOT NULL OR trim(coalesce(w.done_when_md,''))=''
           -- There is no sandbox for several.
           OR json_array_length(coalesce(w.way_json->'$.repositories','[]'))>1
           OR EXISTS(SELECT 1 FROM agents a WHERE a.id=w.owner_agent_id AND a.paused_at IS NOT NULL)
           OR EXISTS(SELECT 1 FROM work_items g WHERE g.id=w.goal_id AND (g.origin_role<>'owner' OR g.plan_status<>'ready'))
           OR EXISTS(SELECT 1 FROM work_items o WHERE o.work_fingerprint=w.work_fingerprint AND o.plan_status='rejected')
           -- What a check finds begins only by what was said of the check.
           OR EXISTS(SELECT 1 FROM coordination_duties d JOIN json_each(d.members_json) m ON m.value=w.id WHERE d.duty_kind='patrol')",
        "",
    )];
    if against(db, task, &plain)?.is_some() {
        return Ok(May::Unsaid);
    }
    let (bot, project, goal): (String, String, bool) = db.query_row(
        "SELECT owner_agent_id,project_id,kind='goal' FROM work_items WHERE id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let (_, worker, _) = ways::of(db, task)?;
    // Another Bot is not its to send.
    if worker.as_ref().is_some_and(|worker| worker.bot.is_some()) {
        return Ok(May::Unsaid);
    }
    let runs = match worker {
        Some(worker) => Some(worker.choice),
        None => bots::choice(db, &bot)?,
    };
    if runs.is_none() {
        return Ok(May::Unsaid);
    }
    let runs = runs.filter(|_| !goal);
    for_goal(db, task, (&bot, &project), runs.as_ref())
}

/// The user says what may begin in this Goal without asking, in place of what was said before.
pub(super) fn allow_in(
    tx: &Transaction<'_>,
    goal: &str,
    (days, max_open): (Option<u32>, Option<u32>),
    (projects, on): (&[ProjectId], &[Choice]),
    device: Option<DeviceId>,
    lanes: &[Lane],
) -> Result<()> {
    let Some(days) = days else {
        return patrols::revoke(tx, goal, "withdrawn");
    };
    graph::open_goal(tx, goal)?;
    estop::refuse_new(tx, None)?;
    let unlimited = format!(
        "w.budget_json IS NULL AND NOT {}",
        graph::over_is("p.budget_json IS NOT NULL")
    );
    let reasons = [
        (
            unlimited.as_str(),
            "give the Goal a budget first, with `sei tasks update --budget-usd`; what begins in it without you stays within that",
        ),
        (estop::OF_WORK, "an emergency stop is in force"),
        (
            "w.origin_role<>'owner'",
            "somebody outside wrote this Goal, so what begins in it is for you to approve",
        ),
    ];
    if let Some(why) = against(tx, goal, &reasons)? {
        return Err(StoreError::CannotRun(why));
    }
    if days == 0 || days > bots::MOST_DAYS {
        return Err(StoreError::CannotRun("it holds for 1 to 90 days"));
    }
    let (bot, most): (Option<String>, u32) = tx.query_row(
        "SELECT owner_agent_id,coalesce(?2,max_open,5) FROM work_items WHERE id=?1",
        (goal, max_open),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let bot = bot.ok_or(StoreError::CannotRun("no Bot leads this Goal"))?;
    if most == 0 {
        return Err(StoreError::CannotRun("say how many may be open at once"));
    }
    let own = bots::choice(tx, &bot)?.ok_or(StoreError::CannotRun(
        "choose what the Bot runs on first; the permission holds for that model only",
    ))?;
    let all = match projects {
        [] => bots::scope(tx, &bot)?,
        these => these.to_vec(),
    };
    let on = if on.is_empty() {
        std::slice::from_ref(&own)
    } else {
        on
    };
    let mut there = BTreeMap::new();
    // One in which only the lead of a part works is a limit for that part.
    for project in all {
        let project = project.to_string();
        let known = tx
            .prepare_cached("SELECT 1 FROM projects WHERE id=? AND deleted_at IS NULL")?
            .exists([&project])?;
        if !known {
            return Err(StoreError::CannotRun("there is no such project"));
        }
        there.insert(project.clone(), of(tx, lanes, &project, on)?);
    }
    let (member, device) = bots::giver(tx, device)?;
    patrols::revoke(tx, goal, "replaced")?;
    tx.execute(
        &format!("INSERT INTO standing_grants(id,bot_id,scope,model,grant_kind,policy_json,granted_by_member,granted_by_device,expires_at,created_at)
         VALUES(?,?,?,?,'auto_dispatch',?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?||' days'),{NOW})"),
        (format!("grt_{}", ulid::Ulid::generate()), &bot, goal, bots::runs_on(&own),
         policy(&there, most).to_string(), member, device, days),
    )?;
    Ok(())
}

/// `on` is what all of them have, for whoever only asks about that.
fn policy(projects: &BTreeMap<String, Vec<Route>>, max_open: u32) -> Value {
    let mut on: Vec<&Route> = Vec::new();
    for route in projects.values().flatten() {
        if !on.contains(&route) {
            on.push(route);
        }
    }
    json!({ "projects": projects, "max_open": max_open, "on": on })
}

/// Nothing that was allowed for a Goal in the tree of `root` holds any longer, nor for a check if
/// `checks` too.
pub(super) fn forget(tx: &Transaction<'_>, root: &str, why: &str, checks: bool) -> Result<()> {
    revoke(
        tx,
        root,
        why,
        if checks { "1" } else { "project_id IS NULL" },
    )
}

/// What may begin by itself for a Goal has a limit. Without any, somebody has to allow it again.
pub(super) fn unlimited(tx: &Transaction<'_>, root: &str) -> Result<()> {
    let without = format!(
        "project_id IS NULL AND EXISTS(SELECT 1 FROM work_items w WHERE w.id=scope AND w.budget_json IS NULL AND NOT {})",
        graph::over_is("p.budget_json IS NOT NULL")
    );
    revoke(tx, root, "it has no budget any more", &without)
}

fn revoke(tx: &Transaction<'_>, root: &str, why: &str, which: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE standing_grants SET revoked_at={NOW},revoked_reason=?2 WHERE revoked_at IS NULL AND {which} AND scope IN (
               WITH RECURSIVE down(id) AS (SELECT ?1 UNION SELECT c.id FROM work_items c JOIN down ON c.parent_id=down.id OR (c.goal_id=down.id AND c.execution_mode='wake_bot'))
               SELECT id FROM down UNION SELECT p.automation_id FROM automation_approvals p JOIN down ON p.lead_of=down.id WHERE p.revoked_at IS NULL)"
        ),
        (root, why),
    )?;
    Ok(())
}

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
        all.push(match limits::first(db, lanes, project, &choice.provider)? {
            Some(lane) => Route {
                choice: choice.clone(),
                to: lane.to.clone(),
            },
            None => own(db, project, choice)?,
        });
    }
    Ok(all)
}

/// The same with the harness's own login, as the Bot itself uses it.
pub(super) fn own(db: &Connection, project: &str, choice: &Choice) -> Result<Route> {
    let to = known(db, project, choice)?.ok_or_else(|| {
        StoreError::Refused(format!(
            "Sei cannot tell yet where {} sends what it is told, and for whom. Run something \
             on it once, and allow it then",
            bots::runs_on(choice)
        ))
    })?;
    Ok(Route {
        choice: choice.clone(),
        to,
    })
}

/// Why something that runs on this, and sends what it is told there, is none of `routes`, if so.
pub(super) fn off(
    routes: &[Route],
    (provider, model): (&str, Option<&str>),
    to: &Destination,
    none: &'static str,
) -> Option<&'static str> {
    if to.endpoint.is_none() || to.account.is_none() {
        return Some("Sei could not tell where this would send what it is told, or for whom");
    }
    // One that the harness chose by itself was allowed as that.
    let same = |route: &&Route| {
        route.choice.provider == provider
            && (route.choice.model.is_none() || route.choice.model.as_deref() == model)
    };
    let mut same = routes.iter().filter(same).peekable();
    if same.peek().is_none() {
        return Some(none);
    }
    (!same.any(|route| route.to == *to)).then_some(
        "this would send what it is told somewhere else, for another account or by other rules \
         than you allowed",
    )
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
    let in_goals = narrow(tx, Some(bot), project, |route| route.choice != *choice)?;
    let in_rules = automations::not_on(tx, bot, project, choice)?;
    if held.is_empty() && !in_goals && !in_rules {
        return Err(StoreError::CannotRun(
            "nothing was allowed to start by itself on that in this project",
        ));
    }
    for (id, policy) in held {
        let mut policy: Value = serde_json::from_str(&policy)?;
        let mut on = listed(&policy)?;
        on.retain(|route| route.choice != *choice);
        policy["on"] = serde_json::to_value(&on)?;
        replace(tx, &id, (!on.is_empty()).then_some(policy))?;
    }
    Ok(())
}

/// Of what this Bot, or any, may begin in its Goals, only these stay in `project`. Whether that is less.
pub(super) fn narrow(
    tx: &Transaction<'_>,
    bot: Option<&str>,
    project: &str,
    stays: impl Fn(&Route) -> bool,
) -> Result<bool> {
    let held: Vec<(String, String)> = tx
        .prepare("SELECT id,policy_json FROM standing_grants WHERE bot_id=coalesce(?,bot_id) AND project_id IS NULL AND revoked_at IS NULL
           AND grant_kind='auto_dispatch' AND policy_json->'$.projects' IS NOT NULL")?
        .query_map([bot], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut less = false;
    for (id, kept) in held {
        let kept: Value = serde_json::from_str(&kept)?;
        let mut all: BTreeMap<String, Vec<Route>> =
            serde_json::from_value(kept["projects"].clone())?;
        let Some(on) = all.get_mut(project) else {
            continue;
        };
        let before = on.len();
        on.retain(&stays);
        if on.len() == before {
            continue;
        }
        less = true;
        all.retain(|_, on| !on.is_empty());
        let most = serde_json::from_value(kept["max_open"].clone())?;
        replace(tx, &id, (!all.is_empty()).then(|| policy(&all, most)))?;
    }
    Ok(less)
}

/// This says something else from now on, for as long as it was to hold, or nothing any more.
fn replace(tx: &Transaction<'_>, id: &str, policy: Option<Value>) -> Result<()> {
    let why = policy.as_ref().map_or("withdrawn", |_| "replaced");
    tx.execute(
        &format!("UPDATE standing_grants SET revoked_at={NOW},revoked_reason=? WHERE id=?"),
        (why, id),
    )?;
    let Some(policy) = policy else { return Ok(()) };
    tx.execute(
        &format!(
            "INSERT INTO standing_grants(id,bot_id,project_id,scope,model,grant_kind,policy_json,granted_by_member,granted_by_device,expires_at,suspended_at,created_at)
             SELECT ?2,bot_id,project_id,scope,model,grant_kind,?3,granted_by_member,granted_by_device,expires_at,suspended_at,{NOW}
             FROM standing_grants WHERE id=?1"
        ),
        (id, format!("grt_{}", ulid::Ulid::generate()), policy.to_string()),
    )?;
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
    type Row = (String, String, Option<String>, bool, Option<String>);
    let row: Option<Row> = db
        .query_row(
            &format!("SELECT w.id,w.project_id,w.owner_agent_id,g.project_id IS NULL,(SELECT iif(n.revoked_at IS NOT NULL AND n.revoked_reason NOT IN ('model_changed','replaced')
                   OR n.suspended_at IS NOT NULL OR n.expires_at<={NOW},NULL,n.policy_json)
                 FROM standing_grants n WHERE n.bot_id=w.owner_agent_id AND n.project_id=g.project_id AND n.scope=g.scope ORDER BY n.rowid DESC LIMIT 1)
             FROM runs r JOIN work_items w ON w.id=r.task_id JOIN standing_grants g ON g.id=w.granted_by
             WHERE r.agent_id=? AND r.outcome IS NULL"),
            [session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((task, project, lead, for_goal, policy)) = row else {
        return Ok(None);
    };
    let above = said(db, &task)?;
    let mut routes = match (for_goal, lead) {
        (true, Some(lead)) if bots::allows(db, &lead, &project)? => (above.iter())
            .find(|said| said.holds && said.lets(&lead))
            .map_or(Vec::new(), |said| said.on(&project).to_vec()),
        (true, _) => Vec::new(),
        (false, _) => {
            let policy: Value = serde_json::from_str(policy.as_deref().unwrap_or("{}"))?;
            listed(&policy)?
        }
    };
    for said in above {
        routes.retain(|route| said.on(&project).contains(route));
    }
    Ok(Some(routes))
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
    let none = "you did not let work start by itself on this, or not any more";
    let Some(reason) = off(&routes, (&provider, model.as_deref()), to, none) else {
        return Ok(None);
    };
    Ok(Some(Refused {
        why: Limit::Elsewhere,
        reason: format!(
            "{reason}, so nothing was sent. If you run it yourself, it goes there; \
             `sei bot policy set`, or `sei tasks allow` for a Goal, allows it for later as well"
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
        ("w.lifecycle<>'open'", "this Task is closed"),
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
    let grant = match granted(tx, (&bot, &project), bots::START, choice, "1")? {
        Some((grant, _)) if within(tx, &id, &project, Some(choice))? => Some(grant),
        _ => match for_goal(tx, &id, (&bot, &project), Some(choice))? {
            May::By(grant) => Some(grant),
            _ => None,
        },
    };
    let grant = grant.ok_or_else(|| {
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
