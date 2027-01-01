//! Rules that do something by themselves, what each version of one says, and which one a person
//! approved. Nothing here starts anything: whatever does asks [`lacks`] first.
use super::{
    Result, StoreError, StorePool, authorization, bots, estop, graph,
    project::{NOW, new_id},
    routes, schedule, session, upkeep,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    automation::{
        Action, Approval, AutomationChange, AutomationChanged, AutomationStore, AutomationVersion,
        AutomationView, Deed, Rule, RuleRoute, Scope, Source, WHOLE, When,
    },
    id::{DeviceId, GateId, ProjectId, TriggerId},
    sanitize::canonical_content_sha256,
    schema::{GrantTarget, Permission},
    store::{Choice, HandedRule, Lane, Route, StoreCaller, StoreResult, Timing},
};
use serde_json::{Value, json};

const METHOD: &str = "automation.change";
const MOST_PARTS: usize = 64;
const OTHER_LEAD: &str = "another Bot leads that now; approve a version for that one";
const CHANGED: StoreError =
    StoreError::CannotRun("this has changed since you looked at it; look at the rule again");

struct Row {
    last: u32,
    draft: Option<u32>,
    paused_at: Option<String>,
    archived_at: Option<String>,
    copied_from: Option<(String, u32)>,
}

fn row(db: &Connection, id: TriggerId) -> Result<Row> {
    db.prepare_cached(
        "SELECT (SELECT max(version) FROM automation_versions WHERE automation_id=a.id),draft,paused_at,archived_at,
           copied_from,copied_version FROM automations a WHERE id=?",
    )?
    .query_row([id.to_string()], |r| {
        Ok(Row {
            last: r.get(0)?,
            draft: r.get(1)?,
            paused_at: r.get(2)?,
            archived_at: r.get(3)?,
            copied_from: (r.get::<_, Option<String>>(4)?).zip(r.get(5)?),
        })
    })
    .optional()?
    .ok_or(StoreError::CannotRun("there is no such rule"))
}

/// The same, if it can still change.
fn open(db: &Connection, id: TriggerId) -> Result<Row> {
    let row = row(db, id)?;
    match row.archived_at {
        None => Ok(row),
        Some(_) => Err(StoreError::CannotRun(
            "this rule is archived; a copy of it is a new one",
        )),
    }
}

fn rule(db: &Connection, id: TriggerId, version: u32) -> Result<Rule> {
    let text: Option<String> = db
        .prepare_cached(
            "SELECT rule_json FROM automation_versions WHERE automation_id=? AND version=?",
        )?
        .query_row((id.to_string(), version), |r| r.get(0))
        .optional()?;
    let text = text.ok_or(StoreError::CannotRun("this rule has no such version"))?;
    Ok(serde_json::from_str(&text)?)
}

/// The version that counts, and what it was approved for.
fn approved(db: &Connection, id: TriggerId) -> Result<Option<(u32, Scope)>> {
    let found: Option<(u32, String)> = db
        .prepare_cached("SELECT version,scope_json FROM automation_approvals WHERE automation_id=? AND revoked_at IS NULL")?
        .query_row([id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    found
        .map(|(version, scope)| Ok((version, serde_json::from_str(&scope)?)))
        .transpose()
}

/// The card that asks about a version, as long as nobody answered it.
fn asked(db: &Connection, id: TriggerId) -> Result<Option<GateId>> {
    let gate: Option<String> = db
        .prepare_cached(
            "SELECT id FROM gates WHERE status='pending' AND payload_json->>'$.automation.id'=?",
        )?
        .query_row([id.to_string()], |r| r.get(0))
        .optional()?;
    gate.map(|id| id.parse().map_err(|_| StoreError::Reconcile))
        .transpose()
}

fn withdraw(tx: &Transaction<'_>, id: TriggerId) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE gates SET status='cancelled',resolved_at={NOW} WHERE status='pending' AND payload_json->>'$.automation.id'=?"
        ),
        [id.to_string()],
    )?;
    Ok(())
}

/// What was approved of these rules holds no longer, nor what they could begin by that.
fn end(tx: &Transaction<'_>, which: &str, of: &str, why: &str) -> Result<()> {
    for sql in [
        format!(
            "UPDATE standing_grants SET revoked_at={NOW},revoked_reason=?2 WHERE revoked_at IS NULL
               AND scope IN (SELECT automation_id FROM automation_approvals WHERE revoked_at IS NULL AND {which})"
        ),
        format!("UPDATE automation_approvals SET revoked_at={NOW},revoked_reason=?2 WHERE revoked_at IS NULL AND {which}"),
    ] {
        tx.execute(&sql, (of, why))?;
    }
    Ok(())
}

/// Such a rule, whether it has its Bot look, its card, and what its Bot had to lead for that.
type OfWork = (HandedRule, bool, String, Option<String>);

/// A rule that was approved for this Goal or Task or for whoever leads it, the card that it was
/// approved on, and what its Bot led then.
pub(super) fn of_work(db: &Connection, item: &str) -> Result<Vec<OfWork>> {
    type Row = (String, u32, String, String, bool, String, Option<String>);
    let rows: Vec<Row> = db
        .prepare_cached(
            "SELECT p.automation_id,p.version,v.rule_json->>'$.name',v.rule_json->>'$.bot_id',
               v.rule_json->'$.action.discover' IS NOT NULL,p.gate_id,p.lead_of
             FROM automation_approvals p JOIN automation_versions v ON v.automation_id=p.automation_id AND v.version=p.version
             WHERE p.revoked_at IS NULL AND (p.goal_id=?1 OR p.lead_of=?1) ORDER BY 1",
        )?
        .query_map([item], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(id, version, name, bot, looks, gate, lead_of)| {
            let rule = HandedRule {
                id: id.parse().map_err(|_| StoreError::Reconcile)?,
                version,
                name,
                bot_id: bot.parse().map_err(|_| StoreError::Reconcile)?,
                ends: false,
            };
            Ok((rule, looks, gate, lead_of))
        })
        .collect()
}

/// Another Bot leads this, so what the one before did because it led it has to be approved again.
pub(super) fn handed(tx: &Transaction<'_>, item: &str) -> Result<()> {
    end(tx, "lead_of=?1", item, routes::HANDED)
}

/// Nothing that was approved runs on `choice` in this project any more, by rules that this Bot does.
pub(super) fn not_on(
    tx: &Transaction<'_>,
    bot: &str,
    project: &str,
    choice: &Choice,
) -> Result<bool> {
    let its = "project_id=?3 AND gate_id IN (SELECT p.gate_id FROM automation_approvals p JOIN automation_versions v
        ON v.automation_id=p.automation_id AND v.version=p.version WHERE p.revoked_at IS NULL AND v.rule_json->>'$.bot_id'=?4)";
    unroute(tx, choice, its, &[project, bot])
}

fn unroute(tx: &Transaction<'_>, choice: &Choice, which: &str, of: &[&str]) -> Result<bool> {
    let mut all = vec![Some(choice.provider.as_str()), choice.model.as_deref()];
    all.extend(of.iter().map(|one| Some(*one)));
    let n = tx.execute(
        &format!(
            "UPDATE automation_routes SET revoked_at={NOW} WHERE revoked_at IS NULL AND route_json->>'$.provider'=?1
               AND route_json->>'$.model' IS ?2 AND {which}"
        ),
        rusqlite::params_from_iter(all),
    )?;
    Ok(n > 0)
}

/// The device has no access any more.
pub(super) fn take_back(tx: &Transaction<'_>, device: &str) -> Result<()> {
    end(tx, "device=?1", device, "device_revoked")
}

/// Whether this Bot leads it now.
fn leads(db: &Connection, bot: &str, item: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND owner_agent_id=?")?
        .exists([item, bot])?)
}

/// What the Bot of this rule leads that the rule is for, if it does.
fn lead_of(db: &Connection, rule: &Rule) -> Result<Option<String>> {
    let of = match rule.action {
        Action::Continue { task_id } => Some(task_id),
        _ => rule.goal_id,
    };
    Ok(match of.map(|id| id.to_string()) {
        Some(of) if leads(db, &rule.bot_id.to_string(), &of)? => Some(of),
        _ => None,
    })
}

/// What keeps the rule from doing anything, whatever that is, if something does.
fn hinders(db: &Connection, rule: &Rule) -> Result<Option<String>> {
    let first = || -> Result<()> {
        let bot = rule.bot_id.to_string();
        if let Some(goal) = rule.goal_id {
            let goal = goal.to_string();
            graph::open_goal(db, &goal)?;
            estop::refuse_new(db, Some(&goal))?;
        }
        estop::refuse_new(db, None)?;
        let there = "SELECT 1 FROM agents WHERE id=? AND kind='bot' AND deleted_at IS NULL AND status<>'archived'";
        if !db.prepare_cached(there)?.exists([&bot])? {
            return Err(StoreError::CannotRun("there is no such Bot"));
        }
        // It looks as whoever leads the Goal.
        if let (Action::Discover { .. }, Some(goal)) = (&rule.action, rule.goal_id)
            && !leads(db, &bot, &goal.to_string())?
        {
            return Err(StoreError::CannotRun(OTHER_LEAD));
        }
        bots::listens(db, &bot)?;
        let (roleless, why) = bots::ROLELESS;
        let none = format!("SELECT 1 FROM (SELECT ? AS owner_agent_id) w WHERE {roleless}");
        if db.prepare_cached(&none)?.exists([&bot])? {
            return Err(StoreError::CannotRun(why));
        }
        if let Action::Continue { task_id } = rule.action {
            let of_goal: Option<Option<String>> = db
                .prepare_cached("SELECT goal_id FROM work_items WHERE id=? AND kind='task' AND lifecycle='open' AND plan_status='ready' AND cancel_at IS NULL")?
                .query_row([task_id.to_string()], |r| r.get(0))
                .optional()?;
            match of_goal {
                Some(goal) if goal == rule.goal_id.map(|id| id.to_string()) => {}
                Some(_) => return Err(StoreError::CannotRun("its Task is not for the same Goal")),
                None => return Err(StoreError::CannotRun("its Task is not open any more")),
            }
            // It, or something between it and the Goal, can be stopped by itself.
            estop::refuse_new(db, Some(&task_id.to_string()))?;
        }
        Ok(())
    };
    why(first())
}

fn why(went: Result<()>) -> Result<Option<String>> {
    match went {
        Ok(()) => Ok(None),
        Err(StoreError::CannotRun(why)) => Ok(Some(why.into())),
        Err(StoreError::Refused(why)) => Ok(Some(why)),
        Err(e) => Err(e),
    }
}

/// Why this version does nothing now, if so.
fn stands(db: &Connection, id: TriggerId, version: u32, rule: &Rule) -> Result<Option<String>> {
    let row = row(db, id)?;
    let why = match approved(db, id)? {
        _ if row.archived_at.is_some() => "the rule is archived",
        None => "nobody approved this version, or that was taken back",
        Some((now, _)) if now != version => "another version of the rule was approved",
        _ if row.paused_at.is_some() => "the rule is paused",
        _ if !still_leads(db, id, rule)? => OTHER_LEAD,
        _ => return hinders(db, rule),
    };
    Ok(Some(why.into()))
}

/// Whether its Bot leads what it led when this was approved.
fn still_leads(db: &Connection, id: TriggerId, rule: &Rule) -> Result<bool> {
    let of: Option<String> = db
        .prepare_cached(
            "SELECT lead_of FROM automation_approvals WHERE automation_id=? AND revoked_at IS NULL",
        )?
        .query_row([id.to_string()], |r| r.get(0))?;
    match of {
        Some(of) => leads(db, &rule.bot_id.to_string(), &of),
        None => Ok(true),
    }
}

/// What the approved version may run on in this project now, or without one when the Bot looks.
fn approved_on(db: &Connection, id: TriggerId, project: Option<ProjectId>) -> Result<Vec<Route>> {
    let rows: Vec<String> = db
        .prepare_cached(
            "SELECT r.route_json FROM automation_routes r JOIN automation_approvals p ON p.gate_id=r.gate_id AND p.revoked_at IS NULL
             WHERE p.automation_id=? AND r.project_id IS ? AND r.revoked_at IS NULL ORDER BY r.id",
        )?
        .query_map((id.to_string(), project.map(|id| id.to_string())), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    rows.iter()
        .map(|row| Ok(serde_json::from_str(row)?))
        .collect()
}

/// Why this would not be what somebody approved that it runs on, where, and for whom.
fn off(
    db: &Connection,
    id: TriggerId,
    project: Option<ProjectId>,
    on: &Route,
) -> Result<Option<String>> {
    let all = approved_on(db, id, project)?;
    let what = (on.choice.provider.as_str(), on.choice.model.as_deref());
    let none = "the rule was not approved to run on this, or not any more";
    Ok(routes::off(&all, what, &on.to, none).map(Into::into))
}

fn in_project(
    db: &Connection,
    rule: &Rule,
    project: ProjectId,
    on: Option<&Choice>,
) -> Result<Option<String>> {
    let (bot, project) = (rule.bot_id.to_string(), project.to_string());
    if !bots::allows(db, &bot, &project)? {
        return Ok(Some("its Bot does not work in this project".into()));
    }
    if let Some(why) = why(estop::refuse_in(db, &project))? {
        return Ok(Some(why));
    }
    let Some(goal) = rule.goal_id else {
        return Ok(None);
    };
    let goal = goal.to_string();
    // The Task that it goes on with is no other one that is open.
    let item = match rule.action {
        Action::Continue { task_id } => task_id.to_string(),
        _ => goal.clone(),
    };
    routes::past(db, (&item, &goal), &project, on, true)
}

/// Why this version may not do this now, if so: what was approved, and what its Bot, the project, its
/// Goal and all above that leave of it at this moment.
pub(super) fn lacks(
    db: &Connection,
    id: TriggerId,
    version: u32,
    deed: Deed,
    object: Option<&str>,
) -> Result<Option<String>> {
    let rule = rule(db, id, version)?;
    if let Some(why) = stands(db, id, version, &rule)? {
        return Ok(Some(why));
    }
    let Some((_, scope)) = approved(db, id)? else {
        return Err(StoreError::Reconcile);
    };
    let (allowed, of) = match &deed {
        Deed::Read(of) => (scope.reads.contains(of), "to read this"),
        Deed::Create(of) | Deed::Begin(of, _) => {
            (scope.creates.contains(of), "to make Tasks in this project")
        }
        Deed::Run(of, _) => (scope.runs.contains(of), "to run anything in this project"),
        Deed::Send(to) => (scope.sends.contains(to), "to send anything there"),
        Deed::Wake(_) => (
            matches!(rule.action, Action::Discover { .. }),
            "to have its Bot look",
        ),
    };
    if !allowed {
        return Ok(Some(format!("the rule was not approved {of}")));
    }
    if let Some(only) = &scope.objects {
        match object {
            Some(object) if only.contains(object) => {}
            // It has to look before it knows which ones there are.
            None if matches!(deed, Deed::Read(_) | Deed::Wake(_)) => {}
            _ => return Ok(Some("the rule was approved for other objects only".into())),
        }
    }
    let why = match &deed {
        Deed::Read(Source::Channel(of)) | Deed::Send(of) => channel(db, &rule, &of.to_string())?,
        Deed::Read(Source::Project(of)) => in_reach(db, &rule, &of.to_string())?,
        Deed::Create(of) => in_project(db, &rule, *of, None)?,
        Deed::Run(of, on) | Deed::Begin(of, on) => in_project(db, &rule, *of, Some(&on.choice))?,
        Deed::Wake(_) => None,
    };
    if why.is_some() {
        return Ok(why);
    }
    match &deed {
        Deed::Run(of, on) => off(db, id, Some(*of), on),
        Deed::Wake(on) => off(db, id, None, on),
        Deed::Begin(of, on) => match off(db, id, Some(*of), on)? {
            None => signed(db, id, version, &rule, *of, on),
            why => Ok(why),
        },
        _ => Ok(None),
    }
}

/// What only reads goes as far as its Bot does.
fn in_reach(db: &Connection, rule: &Rule, project: &str) -> Result<Option<String>> {
    Ok(match bots::allows(db, &rule.bot_id.to_string(), project)? {
        true => None,
        false => Some("its Bot does not work in this project".into()),
    })
}

fn channel(db: &Connection, rule: &Rule, id: &str) -> Result<Option<String>> {
    type Row = (Option<String>, bool, bool, bool);
    let of: Option<Row> = db
        .prepare_cached(
            "SELECT filter_config_json->>'$.project',coalesce(filter_config_json->>'$.off',0),
               status='connected' AND NOT EXISTS(SELECT 1 FROM agents a WHERE a.id=owner_bot_id AND a.bot_role='space_coordinator'),
               owner_bot_id IS NOT NULL AND owner_bot_id<>?2 FROM connectors WHERE id=?1",
        )?
        .query_row([id, &rule.bot_id.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let why = match of {
        None | Some((_, true, ..)) => "this channel was removed",
        Some((_, _, false, _)) => "this channel is not connected now",
        Some((.., true)) => "this channel is there for another Bot",
        // One that is there for nobody by name is there for all.
        Some((None, ..)) => return Ok(None),
        Some((Some(project), ..)) => return in_reach(db, rule, &project),
    };
    Ok(Some(why.into()))
}

/// Why the user did not let this very version begin what it suggests on this, if so.
fn signed(
    db: &Connection,
    id: TriggerId,
    version: u32,
    rule: &Rule,
    project: ProjectId,
    on: &Route,
) -> Result<Option<String>> {
    let (bot, project) = (rule.bot_id.to_string(), project.to_string());
    // That rests on what was said of the Goals above, and not only within it.
    if let Some(goal) = rule.goal_id
        && let goal = goal.to_string()
        && let Some(why) = routes::past(db, (&goal, &goal), &project, Some(&on.choice), false)?
    {
        return Ok(Some(why));
    }
    let this = format!("g.policy_json->>'$.version'={version}");
    let none = "nobody allowed this version to begin what it suggests without asking";
    let given = routes::granted(db, (&bot, &project), &id.to_string(), &on.choice, &this)?;
    let Some((_, policy)) = given else {
        return Ok(Some(none.into()));
    };
    let all = routes::listed(&serde_json::from_str(&policy)?)?;
    let what = (on.choice.provider.as_str(), on.choice.model.as_deref());
    Ok(routes::off(&all, what, &on.to, none).map(Into::into))
}

/// Whether the rule makes sense by itself. What may have changed since is looked at each time.
fn fits(db: &Connection, rule: &Rule) -> Result<()> {
    let no = |why| Err(StoreError::CannotRun(why));
    if rule.name.trim().is_empty() || rule.name.len() > 200 {
        return no("give the rule a name of at most 200 bytes");
    }
    if serde_json::to_vec(rule)?.len() > WHOLE {
        return no("a rule has room for 256 KiB, its precheck included");
    }
    let mut parts = 0;
    let mut left = vec![&rule.when];
    while let Some(when) = left.pop() {
        parts += 1;
        if parts > MOST_PARTS {
            return no("the condition has too many parts");
        }
        let heard = match when {
            When::All(of) | When::Any(of) if of.is_empty() => {
                return no("a part of the condition is empty");
            }
            When::All(of) | When::Any(of) => {
                left.extend(of);
                continue;
            }
            When::Not(of) => {
                left.push(of);
                continue;
            }
            When::At(timing) => {
                schedule::valid(timing)?;
                match timing {
                    Timing::Event { channel, .. } => channel
                        .parse()
                        .map_err(|_| StoreError::CannotRun("there is no such channel"))?,
                    _ => continue,
                }
            }
            When::Asked { channel, .. } => *channel,
        };
        if !rule.scope.reads.contains(&Source::Channel(heard)) {
            return no("the condition asks a channel that the rule does not say it reads");
        }
    }
    if let Some(calendar) = &rule.calendar {
        schedule::zone(&calendar.zone)?;
    }
    if let Some(each) = &rule.each {
        if each.object.trim().is_empty() || each.most == 0 {
            return no("say what it acts for one by one, and for how many at most");
        }
        if each.hours.is_some() == rule.calendar.is_some() || each.hours == Some(0) {
            return no("count the objects by the calendar or by a number of hours, one of the two");
        }
    }
    if let Some(precheck) = &rule.precheck
        && (precheck.script.trim().is_empty()
            || (precheck.needs.values())
                .any(|sha| sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit())))
    {
        return no("a precheck has a script, and the SHA-256 of all that this one runs");
    }
    let wakes = matches!(rule.action, Action::Discover { .. });
    if rule.on.is_empty() && (wakes || !rule.scope.runs.is_empty()) {
        return no("say what it may run on");
    }
    let said = |text: &str| !text.trim().is_empty();
    match &rule.action {
        Action::Observe {} => {}
        Action::Notify { channel, text } => {
            if !said(text) || !rule.scope.sends.contains(channel) {
                return no("say what it sends, and name the channel among those that it sends to");
            }
        }
        Action::Run {
            project_id,
            objective,
            ..
        } => {
            if !said(objective) || !rule.scope.runs.contains(project_id) {
                return no("say what it does, and name the project among those that it runs in");
            }
        }
        Action::Continue { task_id } => {
            let project: Option<String> = db
                .query_row(
                    "SELECT project_id FROM work_items WHERE id=?",
                    [task_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let project: Option<ProjectId> = project.and_then(|id| id.parse().ok());
            if !project.is_some_and(|id| rule.scope.runs.contains(&id)) {
                return no("name the project of its Task among those that it runs in");
            }
        }
        Action::Discover { question } => {
            if !said(question) {
                return no("say what it looks for");
            }
        }
    }
    match hinders(db, rule)? {
        Some(why) => Err(StoreError::Refused(why)),
        None => Ok(()),
    }
}

fn write(tx: &Transaction<'_>, id: TriggerId, version: u32, rule: &Rule, by: &str) -> Result<()> {
    tx.execute(
        &format!("INSERT INTO automation_versions(automation_id,version,rule_json,written_by,created_at) VALUES(?,?,?,?,{NOW})"),
        (id.to_string(), version, serde_json::to_string(rule)?, by),
    )?;
    tx.execute(
        &format!("UPDATE automations SET draft=?,updated_at={NOW} WHERE id=?"),
        (version, id.to_string()),
    )?;
    Ok(())
}

fn add(tx: &Transaction<'_>, from: Option<(TriggerId, u32)>) -> Result<TriggerId> {
    let id: TriggerId = new_id("trg_");
    let (from, version) = from.map(|(id, version)| (id.to_string(), version)).unzip();
    tx.execute(
        &format!("INSERT INTO automations(id,copied_from,copied_version,created_at,updated_at) VALUES(?,?,?,{NOW},{NOW})"),
        (id.to_string(), from, version),
    )?;
    Ok(id)
}

/// Where all that the rule may run on sends what it is told now, in each project and for its Bot.
fn reach(db: &Connection, lanes: &[Lane], rule: &Rule) -> Result<Vec<RuleRoute>> {
    let mut all = Vec::new();
    let mut add = |project_id, routes: Vec<Route>| {
        all.extend(routes.into_iter().map(|route| RuleRoute {
            project_id,
            route,
            revoked_at: None,
        }));
    };
    if matches!(rule.action, Action::Discover { .. }) {
        let own = (rule.on.iter()).map(|choice| routes::own(db, "", choice));
        add(None, own.collect::<Result<_>>()?);
    }
    for project in rule.scope.runs.union(&rule.scope.creates) {
        let on = routes::of(db, lanes, &project.to_string(), &rule.on)?;
        add(Some(*project), on);
    }
    Ok(all)
}

/// One card for the draft, in place of any for an older one.
fn ask(
    tx: &Transaction<'_>,
    (id, version): (TriggerId, u32),
    rule: &Rule,
    lanes: &[Lane],
) -> Result<()> {
    withdraw(tx, id)?;
    let on = reach(tx, lanes, rule)?;
    let what = json!({ "automation": { "id": id, "version": version, "on": on } });
    upkeep::ask(
        tx,
        &rule.bot_id.to_string(),
        "A rule waits for you to approve it",
        what,
    )?;
    Ok(())
}

/// Somebody approved this version on the card `gate`. That card is withdrawn with the draft.
pub(super) fn approve(
    tx: &Transaction<'_>,
    gate: GateId,
    what: &Value,
    device: Option<DeviceId>,
) -> Result<()> {
    let (id, version) = named(what)?;
    if open(tx, id)?.draft != Some(version) {
        return Err(CHANGED);
    }
    let rule = rule(tx, id, version)?;
    fits(tx, &rule)?;
    let (member, device) = bots::giver(tx, device)?;
    end(tx, "automation_id=?1", &id.to_string(), "replaced")?;
    tx.execute(
        &format!("INSERT INTO automation_approvals(gate_id,automation_id,version,scope_json,goal_id,lead_of,member,device,approved_at)
         VALUES(?,?,?,?,?,?,?,?,{NOW})"),
        (gate.to_string(), id.to_string(), version, serde_json::to_string(&rule.scope)?,
         rule.goal_id.map(|id| id.to_string()), lead_of(tx, &rule)?, member, device),
    )?;
    // What the card showed, and not what it would be by now.
    let on: Vec<RuleRoute> = serde_json::from_value(what["on"].clone())?;
    for one in on {
        tx.execute(
            "INSERT INTO automation_routes(gate_id,project_id,route_json) VALUES(?,?,?)",
            (
                gate.to_string(),
                one.project_id.map(|id| id.to_string()),
                serde_json::to_string(&one.route)?,
            ),
        )?;
    }
    dropped(tx, id)
}

/// Somebody said no. The version stays in its history.
pub(super) fn deny(tx: &Transaction<'_>, what: &Value) -> Result<()> {
    dropped(tx, named(what)?.0)
}

fn dropped(tx: &Transaction<'_>, id: TriggerId) -> Result<()> {
    tx.execute(
        &format!("UPDATE automations SET draft=NULL,updated_at={NOW} WHERE id=?"),
        [id.to_string()],
    )?;
    Ok(())
}

fn named(what: &Value) -> Result<(TriggerId, u32)> {
    let id = what["id"].as_str().and_then(|id| id.parse().ok());
    let version = what["version"].as_u64().and_then(|n| n.try_into().ok());
    id.zip(version).ok_or(StoreError::Reconcile)
}

/// What a card shows of the version that it asks about, and the one that counts until then.
pub(super) fn card(db: &Connection, what: &Value) -> Result<Value> {
    let (id, version) = named(what)?;
    let now = match approved(db, id)? {
        Some((now, _)) => Some(json!({ "version": now, "rule": rule(db, id, now)? })),
        None => None,
    };
    Ok(
        json!({ "id": id, "version": version, "rule": rule(db, id, version)?, "on": what["on"], "approved": now }),
    )
}

fn let_begin(
    tx: &Transaction<'_>,
    (id, version): (TriggerId, u32),
    days: Option<u32>,
    device: Option<DeviceId>,
) -> Result<()> {
    if approved(tx, id)?.map(|(now, _)| now) != Some(version) {
        return Err(CHANGED);
    }
    let name = id.to_string();
    super::patrols::revoke(
        tx,
        &name,
        if days.is_some() {
            "replaced"
        } else {
            "withdrawn"
        },
    )?;
    let Some(days) = days else { return Ok(()) };
    if days == 0 || days > bots::MOST_DAYS {
        return Err(StoreError::CannotRun("it holds for 1 to 90 days"));
    }
    let rule = rule(tx, id, version)?;
    if !matches!(rule.action, Action::Discover { .. }) || rule.scope.creates.is_empty() {
        return Err(StoreError::CannotRun(
            "only a rule that looks for work and may make Tasks suggests anything",
        ));
    }
    if let Some(why) = hinders(tx, &rule)? {
        return Err(StoreError::Refused(why));
    }
    let bot = rule.bot_id.to_string();
    let choice = bots::choice(tx, &bot)?.ok_or(StoreError::Conflict)?;
    let (member, device) = bots::giver(tx, device)?;
    for project in &rule.scope.creates {
        let mut on = approved_on(tx, id, Some(*project))?;
        on.retain(|route| route.choice == choice);
        if on.is_empty() {
            return Err(StoreError::CannotRun(
                "the rule was not approved for what its Bot runs on now",
            ));
        }
        let project = project.to_string();
        tx.execute(
            &format!("INSERT INTO standing_grants(id,bot_id,project_id,scope,model,grant_kind,policy_json,granted_by_member,granted_by_device,expires_at,created_at)
             VALUES(?,?,?,?,?,'auto_dispatch',?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?||' days'),{NOW})"),
            (format!("grt_{}", ulid::Ulid::generate()), &bot, &project, &name, bots::runs_on(&choice),
             json!({ "on": on, "version": version }).to_string(), &member, &device, days),
        )?;
    }
    Ok(())
}

fn change(
    tx: &Transaction<'_>,
    (caller, acting): (&StoreCaller, Option<DeviceId>),
    key: &str,
    change: &AutomationChange,
    lanes: &[Lane],
) -> Result<AutomationChanged> {
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let device = match caller {
        StoreCaller::Local { .. } => return Err(StoreError::Forbidden),
        StoreCaller::Host => acting,
        StoreCaller::Device { id, member_id } => {
            authorization::device_authority(tx, *id, member_id)?;
            Some(*id)
        }
    };
    if let Some(device) = device {
        let (auth, _) = authorization::authority_of(tx, device)?;
        auth.require(Permission::AutomationManage, GrantTarget::Space(auth.space))?;
    }
    let by = device.map_or("host".into(), |id| id.to_string());
    let digest = canonical_content_sha256(&json!(change))?;
    if let Some(prior) = session::prior_receipt(tx, &by, key, METHOD, &digest)? {
        return Ok(serde_json::from_str(&prior)?);
    }
    let set = |id: TriggerId, what: &str| {
        tx.execute(
            &format!("UPDATE automations SET {what},updated_at={NOW} WHERE id=?"),
            [id.to_string()],
        )
    };
    let id = match change {
        AutomationChange::Write {
            id,
            seen,
            rule: new,
        } => {
            fits(tx, new)?;
            let (id, last) = match id {
                Some(id) => (*id, open(tx, *id)?.last),
                None => (add(tx, None)?, 0),
            };
            if last != *seen {
                return Err(CHANGED);
            }
            let current = approved(tx, id)?.map(|(version, _)| version) == Some(last);
            if last == 0 || rule(tx, id, last)? != **new {
                write(tx, id, last + 1, new, &by)?;
                ask(tx, (id, last + 1), new, lanes)?;
            } else if !current {
                set(id, &format!("draft={last}"))?;
                ask(tx, (id, last), new, lanes)?;
            }
            id
        }
        AutomationChange::Copy { id, version } => {
            let what = rule(tx, *id, *version)?;
            let new = add(tx, Some((*id, *version)))?;
            write(tx, new, 1, &what, &by)?;
            new
        }
        AutomationChange::Ask { id, version } => {
            if open(tx, *id)?.draft != Some(*version) {
                return Err(CHANGED);
            }
            let what = rule(tx, *id, *version)?;
            fits(tx, &what)?;
            ask(tx, (*id, *version), &what, lanes)?;
            *id
        }
        AutomationChange::Revoke { id, version, on } => {
            if approved(tx, *id)?.map(|(now, _)| now) != Some(*version) {
                return Err(CHANGED);
            }
            let name = id.to_string();
            let its = "gate_id=(SELECT gate_id FROM automation_approvals WHERE automation_id=?3 AND revoked_at IS NULL)";
            match on {
                None => end(tx, "automation_id=?1", &name, "withdrawn")?,
                // What it was let begin without asking goes with it: that was for this one only.
                Some(on) if unroute(tx, on, its, &[&name])? => {
                    tx.execute(
                        &format!("UPDATE standing_grants AS g SET revoked_at={NOW},revoked_reason='withdrawn' WHERE scope=?1 AND revoked_at IS NULL
                           AND EXISTS(SELECT 1 FROM json_each(g.policy_json,'$.on') o WHERE o.value->>'$.provider'=?2 AND o.value->>'$.model' IS ?3)"),
                        (&name, &on.provider, &on.model),
                    )?;
                }
                Some(_) => {
                    return Err(StoreError::CannotRun(
                        "the rule was not approved to run on this",
                    ));
                }
            }
            *id
        }
        AutomationChange::Pause { id } => {
            open(tx, *id)?;
            set(*id, &format!("paused_at=coalesce(paused_at,{NOW})"))?;
            *id
        }
        AutomationChange::Resume { id } => {
            open(tx, *id)?;
            set(*id, "paused_at=NULL")?;
            *id
        }
        AutomationChange::Archive { id } => {
            withdraw(tx, *id)?;
            end(tx, "automation_id=?1", &id.to_string(), "archived")?;
            row(tx, *id)?;
            set(
                *id,
                &format!("draft=NULL,archived_at=coalesce(archived_at,{NOW})"),
            )?;
            *id
        }
        AutomationChange::Let { id, version, days } => {
            let_begin(tx, (*id, *version), *days, device)?;
            *id
        }
    };
    let done = AutomationChanged {
        id,
        version: row(tx, id)?.last,
        gate_id: asked(tx, id)?,
    };
    session::receipt(tx, &by, key, METHOD, &digest, &done)?;
    Ok(done)
}

fn versions(db: &Connection, id: TriggerId, only: Option<u32>) -> Result<Vec<AutomationVersion>> {
    let name = id.to_string();
    let mut found = db.prepare_cached(
        "SELECT version,rule_json,written_by,created_at FROM automation_versions
         WHERE automation_id=?1 AND (?2 IS NULL OR version=?2) ORDER BY version DESC",
    )?;
    let mut given = db.prepare_cached(
        "SELECT gate_id,scope_json,member,device,approved_at,revoked_at,revoked_reason,lead_of,
           (SELECT json_group_array(json_patch(json_patch(r.route_json,json_object('project_id',r.project_id)),json_object('revoked_at',r.revoked_at)))
            FROM (SELECT * FROM automation_routes WHERE gate_id=p.gate_id ORDER BY id) r)
         FROM automation_approvals p WHERE automation_id=? AND version=? ORDER BY rowid DESC",
    )?;
    type Of = (u32, String, String, String);
    let rows: Vec<Of> = found
        .query_map((&name, only), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(version, rule, written_by, created_at)| {
            let mut approvals = Vec::new();
            let mut rows = given.query((&name, version))?;
            while let Some(r) = rows.next()? {
                approvals.push(Approval {
                    gate_id: (r.get::<_, String>(0)?.parse()).map_err(|_| StoreError::Reconcile)?,
                    scope: serde_json::from_str(&r.get::<_, String>(1)?)?,
                    member: r.get(2)?,
                    device: r.get(3)?,
                    approved_at: r.get(4)?,
                    revoked_at: r.get(5)?,
                    revoked_reason: r.get(6)?,
                    lead_of: (r
                        .get::<_, Option<String>>(7)?
                        .map(|id| id.parse())
                        .transpose())
                    .map_err(|_| StoreError::Reconcile)?,
                    on: serde_json::from_str(&r.get::<_, String>(8)?)?,
                });
            }
            Ok(AutomationVersion {
                version,
                rule: serde_json::from_str(&rule)?,
                written_by,
                created_at,
                approvals,
            })
        })
        .collect()
}

fn view(db: &Connection, id: TriggerId) -> Result<AutomationView> {
    let row = row(db, id)?;
    let one = |version: Option<u32>| -> Result<Option<AutomationVersion>> {
        Ok(match version {
            Some(version) => versions(db, id, Some(version))?.pop(),
            None => None,
        })
    };
    let approved = one(approved(db, id)?.map(|(version, _)| version))?;
    let lacks = match &approved {
        Some(now) => stands(db, id, now.version, &now.rule)?,
        None if row.archived_at.is_some() => Some("the rule is archived".into()),
        None => Some("nobody approved this rule yet, or that was taken back".into()),
    };
    let mut begins = Vec::new();
    if let Some(now) = &approved {
        for project in &now.rule.scope.creates {
            let until: Option<String> = db
                .prepare_cached(&format!(
                    "SELECT expires_at FROM standing_grants WHERE scope=? AND project_id=? AND revoked_at IS NULL AND expires_at>{NOW}"
                ))?
                .query_row((id.to_string(), project.to_string()), |r| r.get(0))
                .optional()?;
            let choice = bots::choice(db, &now.rule.bot_id.to_string())?;
            let on = (approved_on(db, id, Some(*project))?.into_iter())
                .find(|route| Some(&route.choice) == choice.as_ref());
            let (Some(until), Some(on)) = (until, on) else {
                continue;
            };
            if self::lacks(db, id, now.version, Deed::Begin(*project, on), None)?.is_none() {
                begins.push((*project, until));
            }
        }
    }
    Ok(AutomationView {
        id,
        approved,
        draft: one(row.draft)?,
        gate_id: asked(db, id)?,
        copied_from: match row.copied_from {
            Some((id, version)) => Some((id.parse().map_err(|_| StoreError::Reconcile)?, version)),
            None => None,
        },
        paused_at: row.paused_at,
        archived_at: row.archived_at,
        lacks,
        begins,
    })
}

impl AutomationStore for StorePool {
    async fn change_automation(
        &self,
        caller: &StoreCaller,
        key: &str,
        what: &AutomationChange,
        lanes: &[Lane],
    ) -> StoreResult<AutomationChanged> {
        let (caller, key, what, lanes) =
            (caller.clone(), key.to_owned(), what.clone(), lanes.to_vec());
        let acting = self.writer.acting.map(|acting| acting.device);
        self.queued(move |tx| change(tx, (&caller, acting), &key, &what, &lanes))
            .await
    }

    async fn automations(&self) -> StoreResult<Vec<AutomationView>> {
        self.reading(|db| {
            let ids: Vec<String> = db
                .prepare("SELECT id FROM automations ORDER BY id DESC")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            ids.iter()
                .map(|id| view(db, id.parse().map_err(|_| StoreError::Reconcile)?))
                .collect()
        })
        .await
    }

    async fn automation_versions(&self, id: TriggerId) -> StoreResult<Vec<AutomationVersion>> {
        self.reading(move |db| versions(db, id, None)).await
    }

    async fn automation_lacks(
        &self,
        id: TriggerId,
        version: u32,
        deed: Deed,
        object: Option<&str>,
    ) -> StoreResult<Option<String>> {
        let object = object.map(str::to_owned);
        self.reading(move |db| lacks(db, id, version, deed, object.as_deref()))
            .await
    }
}
