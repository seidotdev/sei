//! Bots: who they are, where they may work, and the Tasks they suggest. A Bot starts nothing by
//! itself unless rules that the model has no say in allow exactly that.
use super::{
    Result, StoreError, StorePool, authorization, budget, diary, duties, estop, graph, handed,
    handoff, inputs, memory, origins, patrols,
    project::{NOW, new_id, root_segment},
    race, routes,
    runs::against,
    session, upkeep, ways,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, DeviceId, GateId, PhysicalSessionId, ProjectId, WorkItemId},
    policy::{AGENT, DiaryReadGrant},
    sanitize::canonical_content_sha256,
    store::{
        BotChange, BotDraft, BotPlan, BotStore, BotView, Choice, DispatchGrant, Finding, Lane,
        LedElsewhere, LookInto, Proposal, Proposed, RunReport, StoreCaller, StoreResult, Within,
    },
};
use serde_json::{Value, json};

const CREATE: &str = "bot.create";
const CHANGE: &str = "bot.change";
const PROPOSE: &str = "bot.propose";
/// What a Bot may do by itself in a project: start single Tasks, and have paused work of plugins
/// tried again. One says nothing about the other.
pub(super) const START: &str = "leaf_task";
const RETRY: &str = "plugin_retry";
/// Suggestions of one Bot that may wait for an answer at the same time.
const WAITING: i64 = 20;
/// Longest a Bot may start work by itself before somebody has to say so again.
pub(super) const MOST_DAYS: u32 = 90;
/// The title of the Task `w` as a Bot gets it: what strangers wrote never enters its conversation.
pub(super) const TITLE_FOR_BOT: &str =
    "iif(w.origin_role<>'owner','(written by somebody outside)',w.title)";

/// Longest title and longest text of a suggestion, in bytes.
pub(super) const TITLE: usize = 300;
pub(super) const TEXT: usize = 32 * 1024;

/// Whether the Bot `b` may work in the project `p`.
pub(super) const IN_SCOPE: &str =
    "(p.deleted_at IS NULL AND CASE b.bot_role WHEN 'space_coordinator' THEN 1
    WHEN 'project_coordinator' THEN b.project_id=p.id
    ELSE EXISTS(SELECT 1 FROM bot_projects bp WHERE bp.bot_id=b.id AND bp.project_id=p.id) END)";

/// The Task `w` is in the charge of a Bot that somebody paused.
pub(super) const PAUSED: (&str, &str) = (
    "EXISTS(SELECT 1 FROM agents b WHERE b.id=w.owner_agent_id AND b.paused_at IS NOT NULL)",
    "the Bot in charge of this Task is paused; `sei bot resume` lets it go on",
);
/// The Task `w` is in the charge of a Bot that no longer works in its project.
pub(super) const UNBOUND: (&str, &str) = (
    "EXISTS(SELECT 1 FROM agents b WHERE b.id=w.owner_agent_id AND b.bot_role='specialist'
       AND NOT EXISTS(SELECT 1 FROM bot_projects bp WHERE bp.bot_id=b.id AND bp.project_id=w.project_id))",
    "the Bot in charge of this Task no longer works in its project",
);

/// The Task `w` is in the charge of a Bot whose SOUL.md is gone.
pub(super) const ROLELESS: (&str, &str) = (
    "EXISTS(SELECT 1 FROM bot_notes n WHERE n.bot_id=w.owner_agent_id AND n.kind='specialty')
       AND NOT EXISTS(SELECT 1 FROM bot_notes n WHERE n.bot_id=w.owner_agent_id AND n.kind='specialty' AND n.until_version IS NULL)",
    "the Bot in charge of this Task has no SOUL.md any more, so nothing says what it is for; \
     write or restore it with `sei bot files`",
);

pub(super) fn allows(db: &Connection, bot: &str, project: &str) -> Result<bool> {
    Ok(db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM agents b,projects p WHERE b.id=? AND p.id=? AND {IN_SCOPE})"
        ),
        [bot, project],
        |r| r.get(0),
    )?)
}

pub(super) fn scope(db: &Connection, bot: &str) -> Result<Vec<ProjectId>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT p.id FROM projects p JOIN agents b ON b.id=? WHERE {IN_SCOPE} ORDER BY p.id"
    ))?;
    let ids = query.query_map([bot], |r| r.get::<_, String>(0))?;
    ids.map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
        .collect()
}

/// What a grant holds for. Another harness or model is another Bot as far as trust goes.
pub(super) fn runs_on(choice: &Choice) -> String {
    let model = choice.model.as_deref().unwrap_or("default");
    format!("{}/{model}", choice.provider)
}

pub(super) fn choice(db: &Connection, bot: &str) -> Result<Option<Choice>> {
    let config: String = db.query_row(
        "SELECT model_config_json FROM agents WHERE id=?",
        [bot],
        |r| r.get(0),
    )?;
    Ok(match config.as_str() {
        "{}" => None,
        config => Some(serde_json::from_str(config)?),
    })
}

fn views(db: &Connection, only: Option<&str>) -> Result<Vec<BotView>> {
    let only = only.map(|name| name.strip_prefix('@').unwrap_or(name));
    let mut query = db.prepare(
        "SELECT id,slug,title,bot_role,
           (SELECT text FROM bot_notes n WHERE n.bot_id=agents.id AND n.kind='specialty' AND n.until_version IS NULL),status,paused_at,context_reset_seq FROM agents
         WHERE kind='bot' AND bot_role IS NOT NULL AND deleted_at IS NULL AND status<>'archived'
           AND (?1 IS NULL OR id=?1 OR slug=?1) ORDER BY bot_role<>'space_coordinator',bot_role<>'project_coordinator',slug",
    )?;
    type Row = (
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        i64,
    );
    let rows: Vec<Row> = query
        .query_map([only], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(
            |(id, slug, title, role, specialty, status, paused_at, context_reset_seq)| {
                Ok(BotView {
                    projects: scope(db, &id)?,
                    choice: choice(db, &id)?,
                    dispatch: grants(db, &id, START)?,
                    plugin_retry: grants(db, &id, RETRY)?,
                    delegation: grants(db, &id, handed::SCOPE)?,
                    restart: upkeep::permission(db, &id)?,
                    proposals: proposals(db, &id)?,
                    reads: reads(db, &id)?,
                    evidence: evidence(db, &id)?,
                    id: id.parse().map_err(|_| StoreError::Reconcile)?,
                    slug,
                    title,
                    role: serde_json::from_value(json!(role))?,
                    specialty,
                    status,
                    paused_at,
                    context_reset_seq,
                })
            },
        )
        .collect()
}

pub(super) fn view(db: &Connection, id: &str) -> Result<BotView> {
    views(db, Some(id))?.pop().ok_or(StoreError::Conflict)
}

/// The latest say about each project, also when it holds no longer.
fn grants(db: &Connection, bot: &str, what: &str) -> Result<Vec<DispatchGrant>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT id,project_id,model,policy_json,expires_at,
           coalesce(revoked_reason,CASE WHEN expires_at<={NOW} THEN 'expired' WHEN suspended_at IS NOT NULL THEN 'suspended' END)
         FROM standing_grants g WHERE bot_id=? AND grant_kind='auto_dispatch' AND scope=? AND rowid=(SELECT max(rowid)
           FROM standing_grants o WHERE o.bot_id=g.bot_id AND o.project_id=g.project_id AND o.grant_kind='auto_dispatch' AND o.scope=g.scope)
         ORDER BY project_id"
    ))?;
    type Row = (String, String, String, String, String, Option<String>);
    let rows: Vec<Row> = query
        .query_map([bot, what], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(id, project, model, policy, expires_at, revoked_reason)| {
            let policy: Value = serde_json::from_str(&policy)?;
            Ok(DispatchGrant {
                id,
                project_id: project.parse().map_err(|_| StoreError::Reconcile)?,
                model,
                max_open: serde_json::from_value(policy["max_open"].clone())?,
                tries: policy["tries"].as_bool(),
                budget: serde_json::from_value(policy["budget"].clone())?,
                on: routes::listed(&policy)?,
                expires_at,
                revoked_reason,
            })
        })
        .collect()
}

fn proposals(db: &Connection, bot: &str) -> Result<Vec<WorkItemId>> {
    let mut query = db.prepare_cached(
        "SELECT id FROM work_items WHERE owner_agent_id=? AND proposed_in IS NOT NULL
           AND plan_status='draft' AND lifecycle='open' ORDER BY id",
    )?;
    let ids = query.query_map([bot], |r| r.get::<_, String>(0))?;
    ids.map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
        .collect()
}

fn reads(db: &Connection, bot: &str) -> Result<Vec<WorkItemId>> {
    let mut query = db.prepare_cached(
        "SELECT g.value->>'$.taskId' FROM agents a,json_each(a.diary_read_grants_json,'$.diaryReadGrants') g WHERE a.id=?",
    )?;
    let ids = query.query_map([bot], |r| r.get::<_, String>(0))?;
    ids.map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
        .collect()
}

fn evidence(db: &Connection, bot: &str) -> Result<Vec<ProjectId>> {
    let mut query = db.prepare_cached(
        "SELECT e.project_id FROM bot_evidence e JOIN projects p ON p.id=e.project_id AND p.deleted_at IS NULL WHERE e.bot_id=? ORDER BY 1",
    )?;
    let ids = query.query_map([bot], |r| r.get::<_, String>(0))?;
    ids.map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
        .collect()
}

/// The agent somewhere else that this Bot stands for, by its name in the configuration.
pub(super) fn stands_for(db: &Connection, bot: &str) -> Result<Option<String>> {
    let choice: Option<Option<String>> = db
        .query_row(
            "SELECT json_extract(model_config_json,'$.provider') FROM agents WHERE id=? AND kind='bot'",
            [bot],
            |r| r.get(0),
        )
        .optional()?;
    let choice = choice.flatten();
    Ok(choice.and_then(|provider| Some(provider.strip_prefix(AGENT)?.to_owned())))
}

const ONLY_TALKS: StoreError = StoreError::CannotRun(
    "an agent that runs somewhere else is only talked to, so its Bot works in no project",
);

fn slug_ok(slug: &str) -> bool {
    (1..=40).contains(&slug.len())
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && (slug.bytes()).all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(super) fn create(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    new: &BotDraft,
) -> Result<BotView> {
    let caller = session::caller_key(tx, caller)?;
    if new.idempotency_key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&serde_json::to_value(new)?)?;
    if let Some(json) = session::prior_receipt(tx, &caller, &new.idempotency_key, CREATE, &digest)?
    {
        return view(tx, &serde_json::from_str::<String>(&json)?);
    }
    fits(tx, new)?;
    let id: AgentId = new_id("agt_");
    let id = id.to_string();
    let config = match &new.choice {
        Some(choice) => serde_json::to_string(choice)?,
        None => "{}".to_owned(),
    };
    let head = root_segment(tx)?;
    tx.execute(
        &format!("INSERT INTO agents(id,kind,bot_role,head_segment_id,slug,title,model_config_json,created_at,updated_at)
         VALUES(?,'bot','specialist',?,?,?,?,{NOW},{NOW})"),
        (&id, head, &new.slug, new.title.trim(), config),
    )?;
    memory::specialty(tx, &id, new.specialty.trim(), &json!({}))?;
    for project in &new.projects {
        bind(tx, "bot_projects", &id, *project)?;
    }
    session::receipt(tx, &caller, &new.idempotency_key, CREATE, &digest, &id)?;
    view(tx, &id)
}

/// Why there cannot be such a Bot, if there cannot.
pub(super) fn fits(tx: &Transaction<'_>, new: &BotDraft) -> Result<()> {
    if new.title.trim().is_empty()
        || new.title.len() > TITLE
        || new.specialty.len() > TEXT
        || (new.choice.as_ref()).is_some_and(|c| c.provider.trim().is_empty())
    {
        return Err(StoreError::InvalidEvent);
    }
    if !slug_ok(&new.slug) {
        return Err(StoreError::CannotRun(
            "a Bot's name has 1 to 40 small letters, digits and single hyphens between them",
        ));
    }
    if new.slug == "shared" {
        return Err(StoreError::CannotRun(
            "`shared` stands for the files that Bots share",
        ));
    }
    if new.specialty.trim().is_empty() {
        return Err(StoreError::CannotRun(
            "say what the Bot is for with `--specialty`; it turns down everything else",
        ));
    }
    let taken = tx
        .prepare("SELECT 1 FROM agents WHERE slug=?")?
        .exists([&new.slug])?;
    if taken {
        return Err(StoreError::CannotRun(
            "a Bot has this name already; a Bot is the same one everywhere, so add projects to it with `sei bot set --bind`",
        ));
    }
    let elsewhere = |choice: &Choice| choice.provider.starts_with(AGENT);
    if !new.projects.is_empty() && new.choice.as_ref().is_some_and(elsewhere) {
        return Err(ONLY_TALKS);
    }
    Ok(())
}

/// Put the project on one of the lists that a Bot has.
fn bind(tx: &Transaction<'_>, list: &str, bot: &str, project: ProjectId) -> Result<()> {
    let known = tx
        .prepare_cached("SELECT 1 FROM projects WHERE id=? AND deleted_at IS NULL")?
        .exists([project.to_string()])?;
    if !known {
        return Err(StoreError::CannotRun("there is no such project"));
    }
    tx.execute(
        &format!("INSERT OR IGNORE INTO {list}(bot_id,project_id,created_at) VALUES(?,?,{NOW})"),
        (bot, project.to_string()),
    )?;
    Ok(())
}

fn revoke(tx: &Transaction<'_>, bot: &str, project: &str, what: &str, why: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE standing_grants SET revoked_at={NOW},revoked_reason=?
             WHERE bot_id=? AND project_id=? AND grant_kind='auto_dispatch' AND scope=? AND revoked_at IS NULL"
        ),
        (why, bot, project, what),
    )?;
    Ok(())
}

/// Who gives a permission, for its row: the member, and the device if it came from one.
pub(super) fn giver(
    tx: &Transaction<'_>,
    device: Option<DeviceId>,
) -> Result<(String, Option<String>)> {
    match device {
        Some(id) => Ok((authorization::authority_of(tx, id)?.1, Some(id.to_string()))),
        None => Ok((handoff::LOCAL_OWNER.into(), None)),
    }
}

/// The user lets this Bot do something in a project, in place of what was said before. If something
/// runs because of it, that may be `on` these, or else on what the Bot has.
fn grant(
    tx: &Transaction<'_>,
    device: Option<DeviceId>,
    bot: &BotView,
    project: &ProjectId,
    days: u32,
    (what, mut policy): (&str, Value),
    on: Option<(&[Choice], &[Lane])>,
) -> Result<()> {
    estop::refuse_new(tx, None)?;
    let (id, project) = (bot.id.to_string(), project.to_string());
    if !allows(tx, &id, &project)? {
        return Err(StoreError::CannotRun(
            "the Bot does not work in this project",
        ));
    }
    if days == 0 || days > MOST_DAYS {
        return Err(StoreError::CannotRun("it holds for 1 to 90 days"));
    }
    let choice = bot.choice.as_ref().ok_or(StoreError::CannotRun(
        "choose what the Bot runs on first; the permission holds for that model only",
    ))?;
    if let Some((on, lanes)) = on {
        let own = [choice.clone()];
        let on = if on.is_empty() { &own } else { on };
        policy["on"] = json!(routes::of(tx, lanes, &project, on)?);
    }
    let (member, device) = giver(tx, device)?;
    revoke(tx, &id, &project, what, "replaced")?;
    tx.execute(
        &format!("INSERT INTO standing_grants(id,bot_id,project_id,scope,model,grant_kind,policy_json,granted_by_member,granted_by_device,expires_at,created_at)
         VALUES(?,?,?,?,?,'auto_dispatch',?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?||' days'),{NOW})"),
        (format!("grt_{}", ulid::Ulid::generate()), &id, &project, what, runs_on(choice),
         policy.to_string(), member, device, days),
    )?;
    Ok(())
}

/// The permission by which this Bot may have paused work of plugins in a project tried again, or
/// why it may not now.
pub(super) fn may_retry(
    db: &Connection,
    bot: &str,
    project: &str,
) -> Result<std::result::Result<String, &'static str>> {
    if estop::refuse_new(db, None).is_err() {
        return Ok(Err("the user stopped everything"));
    }
    if estop::refuse_in(db, project).is_err() {
        return Ok(Err("the user paused this project"));
    }
    let model = choice(db, bot)?.map(|choice| runs_on(&choice));
    let grant = db
        .prepare_cached(&format!(
            "SELECT g.id FROM standing_grants g JOIN agents b ON b.id=g.bot_id JOIN projects p ON p.id=g.project_id
             WHERE g.bot_id=? AND g.project_id=? AND g.model=? AND g.grant_kind='auto_dispatch' AND g.scope='{RETRY}'
               AND g.revoked_at IS NULL AND g.suspended_at IS NULL AND g.expires_at>{NOW} AND b.paused_at IS NULL AND {IN_SCOPE}
             ORDER BY g.rowid DESC LIMIT 1"
        ))?
        .query_row((bot, project, model), |r| r.get(0))
        .optional()?;
    Ok(grant.ok_or("the user does not let you have work in this project tried again"))
}

/// The user turns down what came of `task`. If a Bot thought of it, nothing of the kind starts
/// without the user again: neither what that Bot suggests in this project, nor what the check that
/// this came from does. Before there is a result, it only is a change of mind.
pub(super) fn turned_down(tx: &Transaction<'_>, task: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE standing_grants AS g SET revoked_at={NOW},revoked_reason='rejected'
             WHERE g.revoked_at IS NULL AND g.grant_kind='auto_dispatch'
               AND EXISTS(SELECT 1 FROM work_items w WHERE w.id=?1 AND w.proposed_in IS NOT NULL
                 AND w.owner_agent_id=g.bot_id AND w.project_id=g.project_id AND w.lifecycle='open'
                 AND (SELECT r.outcome FROM runs r WHERE r.task_id=w.id ORDER BY r.rowid DESC LIMIT 1)='completed')
               AND (g.scope='leaf_task' OR g.scope IN (SELECT d.work_item_id FROM coordination_duties d
                 JOIN json_each(d.members_json) m ON m.value=?1 WHERE d.duty_kind='patrol'))"
        ),
        [task],
    )?;
    tx.execute(
        &format!(
            "UPDATE standing_grants SET revoked_at={NOW},revoked_reason='rejected' WHERE revoked_at IS NULL AND project_id IS NULL
               AND scope=(SELECT g.scope FROM work_items w JOIN standing_grants g ON g.id=w.granted_by AND g.project_id IS NULL
                 WHERE w.id=? AND w.lifecycle='open'
                   AND (SELECT r.outcome FROM runs r WHERE r.task_id=w.id ORDER BY r.rowid DESC LIMIT 1)='completed')"
        ),
        [task],
    )?;
    Ok(())
}

pub(super) fn change(
    tx: &Transaction<'_>,
    by: &StoreCaller,
    device: Option<DeviceId>,
    key: &str,
    bot: AgentId,
    change: &BotChange,
    lanes: &[Lane],
) -> Result<BotView> {
    let caller = session::caller_key(tx, by)?;
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&json!({ "bot_id": bot, "change": change }))?;
    let id = bot.to_string();
    let before = view(tx, &id)?;
    // Asked for again: what was changed since stays changed.
    if session::prior_receipt(tx, &caller, key, CHANGE, &digest)?.is_some() {
        return Ok(before);
    }
    match change {
        BotChange::Choose(choice) => {
            if choice.provider.trim().is_empty() {
                return Err(StoreError::InvalidEvent);
            }
            // What was said so far would go to somebody it was not meant for.
            let agent = |choice: &Choice| choice.provider.strip_prefix(AGENT).map(str::to_owned);
            if agent(choice) != before.choice.as_ref().and_then(agent) {
                return Err(StoreError::CannotRun(
                    "a Bot for an agent that runs somewhere else is made for that one; create another Bot",
                ));
            }
            tx.execute(
                &format!("UPDATE agents SET model_config_json=?,updated_at={NOW} WHERE id=?"),
                (serde_json::to_string(choice)?, &id),
            )?;
        }
        BotChange::Projects { bind: to, unbind } => {
            if before.role != sei_types::schema::BotRole::Specialist {
                return Err(StoreError::CannotRun(
                    "a coordinator's projects are given: @sei has all of them, and any other its own",
                ));
            }
            for project in unbind {
                tx.execute(
                    "DELETE FROM bot_projects WHERE bot_id=? AND project_id=?",
                    (&id, project.to_string()),
                )?;
            }
            if !to.is_empty() && stands_for(tx, &id)?.is_some() {
                return Err(ONLY_TALKS);
            }
            for project in to {
                bind(tx, "bot_projects", &id, *project)?;
            }
        }
        BotChange::Evidence { add, remove } => {
            if before.role == sei_types::schema::BotRole::SpaceCoordinator {
                return Err(StoreError::CannotRun("@sei works in all projects anyway"));
            }
            for project in remove {
                tx.execute(
                    "DELETE FROM bot_evidence WHERE bot_id=? AND project_id=?",
                    (&id, project.to_string()),
                )?;
            }
            if !add.is_empty() && stands_for(tx, &id)?.is_some() {
                return Err(ONLY_TALKS);
            }
            for project in add {
                bind(tx, "bot_evidence", &id, *project)?;
            }
        }
        BotChange::AllowDispatch {
            project_id,
            max_open,
            days,
            on,
        } => {
            if *max_open == 0 {
                return Err(StoreError::CannotRun(
                    "it needs a number of open Tasks of at least 1",
                ));
            }
            let policy = json!({ "max_open": max_open });
            let policy = (START, policy);
            grant(
                tx,
                device,
                &before,
                project_id,
                *days,
                policy,
                Some((on, lanes)),
            )?;
        }
        BotChange::AllowPluginRetry { project_id, days } => {
            let policy = (RETRY, json!({}));
            grant(tx, device, &before, project_id, *days, policy, None)?;
        }
        BotChange::AllowDelegation {
            project_id,
            max_open,
            tries,
            budget,
            days,
            on,
        } => {
            if *max_open == 0 || budget.max_usd_per_task_estimated.is_none() {
                return Err(StoreError::CannotRun(
                    "say how many may be open at once, and what each may use",
                ));
            }
            let policy = json!({ "max_open": max_open, "tries": tries, "budget": budget });
            let policy = (handed::SCOPE, policy);
            grant(
                tx,
                device,
                &before,
                project_id,
                *days,
                policy,
                Some((on, lanes)),
            )?;
        }
        BotChange::NotOn { project_id, choice } => {
            routes::not_on(tx, &id, &project_id.to_string(), choice)?;
        }
        BotChange::ProposeFirst { project_id } => {
            for what in [START, RETRY, handed::SCOPE] {
                revoke(tx, &id, &project_id.to_string(), what, "withdrawn")?;
            }
            routes::narrow(tx, Some(&id), &project_id.to_string(), |_| false)?;
        }
        BotChange::Restart { days } => upkeep::permit(tx, device, &before, *days)?,
        BotChange::ReadTask { task_id, allow } => {
            if before.role == sei_types::schema::BotRole::SpaceCoordinator {
                return Err(StoreError::CannotRun(
                    "@sei never reads what was said in a Session; let the Bot of the project do it",
                ));
            }
            let source: Option<Option<String>> = tx
                .query_row(
                    "SELECT bound_agent_id FROM work_items WHERE id=?",
                    [task_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            let policy = diary::policy(tx, bot)?;
            let mut grants = policy.diary_read_grants;
            grants.retain(|grant| grant.task_id != *task_id);
            if *allow {
                let source = source.flatten().ok_or(StoreError::CannotRun(
                    "this Task has no Session yet, so there is nothing to read",
                ))?;
                grants.push(DiaryReadGrant {
                    source_session_id: source.parse().map_err(|_| StoreError::Reconcile)?,
                    task_id: *task_id,
                });
            }
            diary::set_grants(tx, bot, policy.revision, &grants).map_err(|e| match e {
                StoreError::Forbidden => StoreError::CannotRun(
                    "a Bot reads only of Tasks in its own charge, in projects it works in",
                ),
                e => e,
            })?;
        }
        BotChange::Restore { grant_id } => estop::restore(tx, grant_id, Some(&id))?,
        BotChange::Pause => {
            tx.execute(
                &format!("UPDATE agents SET paused_at=coalesce(paused_at,{NOW}),updated_at={NOW} WHERE id=?"),
                [&id],
            )?;
        }
        BotChange::Resume => {
            tx.execute(
                &format!("UPDATE agents SET paused_at=NULL,updated_at={NOW} WHERE id=?"),
                [&id],
            )?;
        }
    }
    session::receipt(tx, &caller, key, CHANGE, &digest, &id)?;
    view(tx, &id)
}

/// Refused if this is a Bot that takes no input now. Anything else is for others to judge.
pub(super) fn listens(db: &Connection, agent: &str) -> Result<()> {
    let why: Option<u8> = db
        .query_row(
            "SELECT CASE WHEN paused_at IS NOT NULL THEN 0 WHEN model_config_json='{}' THEN 1 END
             FROM agents WHERE id=? AND kind='bot'",
            [agent],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    match why {
        None => Ok(()),
        Some(0) => Err(StoreError::CannotRun(
            "this Bot is paused; `sei bot resume` lets it go on",
        )),
        Some(_) => Err(StoreError::CannotRun(
            "choose what this Bot runs on first, with `sei bot set --harness`",
        )),
    }
}

impl StorePool {
    /// The Bot that a Session works for.
    pub async fn lead_of(&self, session: AgentId) -> StoreResult<Option<AgentId>> {
        let pool = self.clone();
        let find = move |db: &Connection| {
            let sql = format!(
                "SELECT {} FROM agents a WHERE a.id=? AND a.kind='session'",
                super::forest::lead("a")
            );
            let lead: Option<Option<String>> =
                (db.query_row(&sql, [session.to_string()], |r| r.get(0))).optional()?;
            let lead = lead
                .flatten()
                .map(|id| id.parse().map_err(|_| StoreError::Reconcile));
            lead.transpose()
        };
        (blocking::unblock(move || pool.read(find)).await).map_err(Into::into)
    }
}

/// The Bot's own turn, and those of the runs it is in charge of.
fn at_work(db: &Connection, bot: &str) -> Result<Vec<AgentId>> {
    let mut query = db.prepare(
        "SELECT id FROM agents WHERE id=?1 AND status='running'
         UNION SELECT a.id FROM runs r JOIN work_items w ON w.id=r.task_id JOIN agents a ON a.id=r.agent_id
           WHERE w.owner_agent_id=?1 AND r.outcome IS NULL AND a.status='running'",
    )?;
    let ids = query.query_map([bot], |r| r.get::<_, String>(0))?;
    ids.map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
        .collect()
}

/// The Bot whose turn this is, while it takes it.
pub(super) fn speaking(tx: &Transaction<'_>, turn: &str) -> Result<String> {
    tx.query_row(
        "SELECT a.id FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
         WHERE p.id=? AND p.status='delivering' AND a.kind='bot' AND a.status='running' AND a.paused_at IS NULL",
        [turn],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(StoreError::Fenced)
}

fn propose(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    key: &str,
    asked: &Proposal,
) -> Result<WorkItemId> {
    let turn = turn.to_string();
    let bot = speaking(tx, &turn)?;
    // Somebody who stopped everything did not ask for more.
    estop::refuse_new(tx, None)?;
    if duties::unread(tx, &bot, &turn)? {
        return Err(StoreError::CannotRun(
            "look at sei_board first: it says what happened to a Task that was given back to you",
        ));
    }
    let long = |text: &Option<String>| text.as_ref().is_some_and(|text| text.len() > TEXT);
    let title = asked.title.trim();
    let objective = origins::with(asked.objective.as_deref(), &asked.quotes)?;
    if key.trim().is_empty()
        || title.is_empty()
        || title.len() > TITLE
        || long(&asked.objective)
        || long(&asked.done_when)
    {
        return Err(StoreError::InvalidEvent);
    }
    // One harness may number its calls anew in each turn.
    let key = format!("{turn}:{key}");
    let digest = canonical_content_sha256(&serde_json::to_value(asked)?)?;
    if let Some(json) = session::prior_receipt(tx, &bot, &key, PROPOSE, &digest)? {
        let id: WorkItemId = serde_json::from_str(&json)?;
        duties::suggested(tx, &bot, &turn, &id.to_string())?;
        return Ok(id);
    }
    let project = asked.project_id.to_string();
    if !asked.race.is_empty() && asked.budget.is_none() {
        return Err(StoreError::CannotRun(
            "say what all candidates together may use, in `budget`",
        ));
    }
    if !asked.how.is_plain() && !asked.race.is_empty() {
        return Err(StoreError::CannotRun(
            "a race is ordinary work for its candidates; name one of the two",
        ));
    }
    if asked.as_goal && !(asked.race.is_empty() && asked.how.is_plain()) {
        return Err(StoreError::CannotRun(
            "a Goal groups work and does none itself, so nobody can be named for it",
        ));
    }
    if let Some((duty, check)) = patrols::of_turn(tx, &bot, &turn, asked.check)? {
        if asked.goal_id.is_some() || asked.as_goal {
            return Err(StoreError::CannotRun(
                "what a check suggests is a Task in the Goal that it watches",
            ));
        }
        if !asked.how.is_plain() {
            return Err(StoreError::CannotRun(
                "what a check suggests is one piece of ordinary work",
            ));
        }
        if !asked.race.is_empty() || asked.budget.is_some() {
            return Err(StoreError::CannotRun(
                "what a check suggests has the budget of its Goal, and is no race",
            ));
        }
        if !asked.quotes.is_empty() {
            return Err(StoreError::CannotRun(
                "nobody asked for what a check found, so there is nothing to quote",
            ));
        }
        if !asked.uses.is_empty() {
            return Err(StoreError::CannotRun(
                "what a check suggests goes by what it found; name results in its objective",
            ));
        }
        let found = Finding {
            title: title.into(),
            objective: asked.objective.clone(),
            done_when: asked.done_when.clone(),
            subject: asked.subject.clone(),
            urgent: false,
        };
        let its: String = tx.query_row(
            "SELECT project_id FROM work_items WHERE id=?",
            [&check],
            |r| r.get(0),
        )?;
        if its != project {
            return Err(StoreError::CannotRun(
                "the check is about another project; suggest something else once you are asked for it",
            ));
        }
        let id = match patrols::suggest(tx, (&duty, &check), Some(&turn), &found)? {
            patrols::Suggested::Held => return Err(StoreError::CannotRun(patrols::QUIET)),
            patrols::Suggested::Known(id) => id,
            patrols::Suggested::New(id) => {
                patrols::approve_new(tx, &check, &id)?;
                id
            }
        };
        duties::suggested(tx, &bot, &turn, &id)?;
        let id: WorkItemId = id.parse().map_err(|_| StoreError::Reconcile)?;
        session::receipt(tx, &bot, &key, PROPOSE, &digest, &id)?;
        return Ok(id);
    }
    if !allows(tx, &bot, &project)? {
        return Err(StoreError::CannotRun(
            "this Bot does not work in that project",
        ));
    }
    let waiting: i64 = tx.query_row(
        "SELECT count(*) FROM work_items WHERE owner_agent_id=? AND proposed_in IS NOT NULL
           AND plan_status='draft' AND lifecycle='open'",
        [&bot],
        |r| r.get(0),
    )?;
    if waiting >= WAITING {
        return Err(StoreError::CannotRun(
            "too many proposals of this Bot wait for an answer already",
        ));
    }
    let goal = asked.goal_id.map(|id| id.to_string());
    if let Some(goal) = &goal {
        graph::open_goal(tx, goal)?;
        let not_its = format!("w.owner_agent_id IS NOT '{bot}'");
        let refused = [
            (
                not_its.as_str(),
                "you do not lead this Goal; tell the Bot that does",
            ),
            (
                graph::RUNNING.0,
                "the Goal has a run of its own under way, so it cannot be split up now",
            ),
        ];
        if let Some(why) = against(tx, goal, &refused)? {
            return Err(StoreError::CannotRun(why));
        }
        graph::has_place(tx, goal, true)?;
    }
    let id: WorkItemId = new_id("wrk_");
    tx.execute(
        &format!("INSERT INTO work_items(id,kind,parent_id,goal_id,lead_named,origin_role,owner_agent_id,project_id,title,objective_md,done_when_md,plan_status,proposed_in,work_fingerprint,created_at,updated_at)
         VALUES(?1,iif(?2,'goal','task'),?3,?3,?3 IS NULL,'owner',?4,?5,?6,?7,?8,'draft',?9,?10,{NOW},{NOW})"),
        (id.to_string(), asked.as_goal, &goal, &bot, &project, title, &objective, &asked.done_when, &turn,
         canonical_content_sha256(&json!([project, title.to_lowercase()]))?),
    )?;
    super::results::begin(tx, &id.to_string())?;
    origins::suggested(tx, &bot, &turn, &id.to_string(), &asked.quotes)?;
    if let Some(goal) = &goal {
        inputs::inherit(tx, &id.to_string(), goal)?;
    }
    let by = inputs::By::Bot(turn.parse().map_err(|_| StoreError::Reconcile)?);
    inputs::choose(tx, &id.to_string(), &asked.uses, by)?;
    ways::set(tx, &id.to_string(), &asked.how, &turn, Some(&bot))?;
    if !asked.race.is_empty() {
        race::ask(tx, &id.to_string(), &asked.race)?;
    }
    if let Some(budget) = &asked.budget {
        budget::set(tx, &id.to_string(), budget)?;
    }
    duties::suggested(tx, &bot, &turn, &id.to_string())?;
    session::receipt(tx, &bot, &key, PROPOSE, &digest, &id)?;
    Ok(id)
}

pub(super) fn may_dispatch(tx: &Transaction<'_>, bot: &str, project: &str) -> Result<bool> {
    Ok(match choice(tx, bot)? {
        Some(choice) => routes::granted(tx, (bot, project), START, &choice, "1")?.is_some(),
        None => false,
    })
}

/// The one suggestion of the turn that may start without asking, if there is such a one, and
/// whether a person said so just now.
fn direct(
    tx: &Transaction<'_>,
    turn: &str,
    named: &[ProjectId],
) -> Result<Option<(WorkItemId, bool)>> {
    type Row = (String, String, String);
    let of_turn: Vec<Row> = tx
        .prepare("SELECT id,owner_agent_id,project_id FROM work_items WHERE proposed_in=?")?
        .query_map([turn], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // Two are a plan, and a plan is somebody's to approve.
    let [(task, bot, project)] = of_turn.as_slice() else {
        return Ok(None);
    };
    let plain: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_items w JOIN agents a ON a.id=w.owner_agent_id
           JOIN physical_sessions p ON p.id=w.proposed_in AND p.agent_id=a.id AND p.status='closed'
           WHERE w.id=? AND w.plan_status='draft' AND w.lifecycle='open' AND w.cancel_at IS NULL
             AND w.parent_id IS NULL AND w.goal_id IS NULL AND a.paused_at IS NULL
             -- Several at once cost more than what somebody allowed for one.
             AND w.plan_artifact_json IS NULL
             AND NOT EXISTS(SELECT 1 FROM space_state WHERE estop_at IS NOT NULL)
             AND NOT EXISTS(SELECT 1 FROM projects z WHERE z.id=w.project_id AND z.paused_at IS NOT NULL)
             AND NOT EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id)
             AND NOT EXISTS(SELECT 1 FROM work_item_edges e WHERE e.task_id=w.id)
             -- Somebody said no to the same before.
             AND NOT EXISTS(SELECT 1 FROM work_items o WHERE o.work_fingerprint=w.work_fingerprint
               AND o.plan_status='rejected'))",
        [task],
        |r| r.get(0),
    )?;
    if !plain || !allows(tx, bot, project)? {
        return Ok(None);
    }
    // All that the turn was told came from the person at the screen.
    let attended: bool = tx.query_row(
        "SELECT coalesce(min(q.attended=1 AND q.origin_local_uid IS NOT NULL),0) FROM agent_queue_items q
         JOIN timeline_events e ON e.id=q.input_event_id WHERE q.agent_id=? AND e.physical_session_id=?",
        [bot.as_str(), turn],
        |r| r.get(0),
    )?;
    let named = match (named, scope(tx, bot)?.as_slice()) {
        ([named], _) => Some(*named),
        ([], [only]) => Some(*only),
        // Which of them is for the person to say.
        _ => None,
    };
    let told = attended && named.is_some_and(|named| named.to_string() == *project);
    let (_, worker, _) = ways::of(tx, task)?;
    let own = choice(tx, bot)?;
    let runs = worker
        .as_ref()
        .map(|worker| &worker.choice)
        .or(own.as_ref());
    let Some(runs) = runs else {
        return Ok(None);
    };
    let granted = routes::granted(
        tx,
        (bot, project),
        START,
        runs,
        "(SELECT count(*) FROM work_items w WHERE w.owner_agent_id=?1 AND w.project_id=?2
           AND w.proposed_in IS NOT NULL AND w.plan_status='ready' AND w.lifecycle NOT IN ('completed','archived'))
           < g.policy_json->>'$.max_open'",
    )?;
    // Another Bot is not its to send.
    if worker.is_some_and(|worker| worker.bot.is_some()) || (!told && granted.is_none()) {
        return Ok(None);
    }
    match graph::approve(tx, task) {
        Ok(()) => {
            let by = granted.filter(|_| !told).map(|(id, _)| id);
            routes::by(tx, task, by.as_deref())?;
            Ok(task.parse().ok().map(|task| (task, told)))
        }
        // It waits for somebody, as any other suggestion does.
        Err(StoreError::CannotRun(_) | StoreError::Seals(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn settle(tx: &Transaction<'_>, turn: PhysicalSessionId, named: &[ProjectId]) -> Result<Proposed> {
    let turn = turn.to_string();
    let direct = direct(tx, &turn, named)?;
    let its = |which: &str| -> Result<Vec<WorkItemId>> {
        let mut query = tx.prepare(&format!(
            "SELECT id FROM work_items w WHERE lifecycle='open' AND {which} ORDER BY id"
        ))?;
        let ids = query.query_map([&turn], |r| r.get::<_, String>(0))?;
        ids.map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
            .collect()
    };
    for task in its("proposed_in=? AND plan_status='draft' AND goal_id IS NOT NULL")? {
        routes::begin_in_goal(tx, &task.to_string())?;
    }
    // What waited for other work since an earlier turn may begin now.
    let mut granted = its(&format!(
        "(proposed_in=?1 OR (owner_agent_id=(SELECT p.agent_id FROM physical_sessions p WHERE p.id=?1)
           AND EXISTS(SELECT 1 FROM standing_grants g WHERE g.id=w.granted_by AND g.project_id IS NULL)))
         AND kind='task' AND plan_status='ready' AND goal_id IS NOT NULL AND next_run_at IS NULL
         AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id) AND NOT {}",
        graph::unmet("w.id")
    ))?;
    let ready = direct.filter(|(_, told)| *told).map(|(task, _)| task);
    granted.extend(direct.filter(|(_, told)| !told).map(|(task, _)| task));
    let waiting = its("proposed_in=? AND plan_status='draft'")?;
    super::duties::shown(tx, Some(&turn))?;
    Ok(Proposed {
        ready,
        granted,
        waiting,
    })
}

impl BotStore for StorePool {
    async fn create_bot(&self, caller: &StoreCaller, draft: &BotDraft) -> StoreResult<BotView> {
        let (caller, draft) = (caller.clone(), draft.clone());
        self.queued(move |tx| create(tx, &caller, &draft)).await
    }

    async fn bots(&self, only: Option<&str>) -> StoreResult<Vec<BotView>> {
        let (pool, only) = (self.clone(), only.map(str::to_owned));
        blocking::unblock(move || pool.read(|db| views(db, only.as_deref())))
            .await
            .map_err(Into::into)
    }

    async fn change_bot(
        &self,
        caller: &StoreCaller,
        key: &str,
        bot: AgentId,
        to: &BotChange,
    ) -> StoreResult<BotView> {
        let (caller, key, to) = (caller.clone(), key.to_owned(), to.clone());
        let device = match &caller {
            StoreCaller::Device { id, .. } => Some(*id),
            _ => self.writer.acting.map(|acting| acting.device),
        };
        let lanes = self.accounts_set().lanes;
        self.queued(move |tx| change(tx, &caller, device, &key, bot, &to, &lanes))
            .await
    }

    async fn remind(&self, turn: PhysicalSessionId, input: &str) -> StoreResult<Option<String>> {
        let input = input.to_owned();
        self.queued(move |tx| super::open_work::remind(tx, turn, &input))
            .await
    }

    async fn restart_bot(&self, turn: PhysicalSessionId, bot: AgentId) -> StoreResult<()> {
        self.queued(move |tx| upkeep::restart_asked(tx, turn, bot))
            .await
    }

    async fn plan_bot(&self, turn: PhysicalSessionId, plan: BotPlan) -> StoreResult<GateId> {
        self.queued(move |tx| upkeep::plan(tx, turn, &plan)).await
    }

    async fn look_into(
        &self,
        turn: PhysicalSessionId,
        about: AgentId,
        question: &str,
    ) -> StoreResult<GateId> {
        let question = question.to_owned();
        self.queued(move |tx| upkeep::look_into(tx, turn, about, &question))
            .await
    }

    async fn to_look_into(&self) -> StoreResult<Vec<LookInto>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(upkeep::looks))
            .await
            .map_err(Into::into)
    }

    async fn looked_into(
        &self,
        gate: GateId,
        answer: std::result::Result<String, String>,
    ) -> StoreResult<()> {
        self.queued(move |tx| upkeep::looked(tx, gate, &answer))
            .await
    }

    async fn led_elsewhere(&self, bot: AgentId, within: Within) -> StoreResult<Vec<LedElsewhere>> {
        self.reading(move |db| super::results::led_elsewhere(db, &bot.to_string(), &within))
            .await
    }

    async fn at_work_for(&self, bot: AgentId) -> StoreResult<Vec<AgentId>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| at_work(db, &bot.to_string())))
            .await
            .map_err(Into::into)
    }

    async fn add_to_task(
        &self,
        turn: PhysicalSessionId,
        task: WorkItemId,
        quotes: Vec<String>,
    ) -> StoreResult<()> {
        self.queued(move |tx| origins::add(tx, turn, task, &quotes))
            .await
    }

    async fn choose_results(
        &self,
        turn: PhysicalSessionId,
        task: WorkItemId,
        uses: Vec<String>,
    ) -> StoreResult<()> {
        self.queued(move |tx| inputs::adopt(tx, turn, task, &uses))
            .await
    }

    async fn doubt_result(
        &self,
        turn: PhysicalSessionId,
        result: String,
        why: Option<String>,
    ) -> StoreResult<()> {
        self.doubted(turn, result, why).await
    }

    async fn propose(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        proposal: &Proposal,
    ) -> StoreResult<WorkItemId> {
        let (key, proposal) = (key.to_owned(), proposal.clone());
        self.queued(move |tx| propose(tx, turn, &key, &proposal))
            .await
    }

    async fn settle_proposals(
        &self,
        turn: PhysicalSessionId,
        named: Vec<ProjectId>,
    ) -> StoreResult<Proposed> {
        self.queued(move |tx| settle(tx, turn, &named)).await
    }

    async fn said_in(&self, turn: PhysicalSessionId) -> StoreResult<Vec<String>> {
        self.reading(move |db| {
            // One that was purged meanwhile has no text, which is an error here: then nobody
            // can tell what was said, and nothing starts by itself.
            let mut query = db.prepare(
                "SELECT e.payload_json->>'$.text' FROM agent_queue_items q
                 JOIN timeline_events e ON e.id=q.input_event_id
                 WHERE e.physical_session_id=? ORDER BY e.seq",
            )?;
            let said = query.query_map([turn.to_string()], |r| r.get(0))?;
            Ok(said.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn reports(
        &self,
        bot: AgentId,
        within: Within,
    ) -> StoreResult<std::collections::HashMap<String, RunReport>> {
        self.reading(move |db| {
            let observed = session::OBSERVED;
            let mut query = db.prepare(&format!(
                "SELECT w.id,(SELECT e.payload_json->>'$.text' FROM timeline_events e
                    WHERE e.physical_session_id=t.physical_session_id AND e.seq>w.context_reset_seq
                      AND e.kind='message.assistant' AND e.codec=0 AND e.subagent_key IS NULL
                    ORDER BY e.seq DESC LIMIT 1),
                   (SELECT {observed}->'$.content_blocks[0]' FROM timeline_events e
                    WHERE e.physical_session_id=t.physical_session_id AND e.seq>w.context_reset_seq
                      AND e.kind='execution.observed' AND e.codec=0 AND {observed}->>'$.scope'='verification'
                    ORDER BY e.seq DESC LIMIT 1)
                 FROM work_items w JOIN runs r ON r.id=(SELECT id FROM runs WHERE task_id=w.id
                    AND outcome IS NOT NULL ORDER BY admitted_at DESC,id DESC LIMIT 1)
                 JOIN run_attempts t ON t.run_id=r.id AND t.attempt_no=r.attempt_no
                 WHERE w.owner_agent_id=? AND w.origin_role='owner'",
            ))?;
            let rows = query.query_map([bot.to_string()], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?))
            })?;
            let mut reports = std::collections::HashMap::new();
            // Whoever leads it could tell the others, who still have to find it by themselves.
            let hidden = super::ways::hidden(db, "")?;
            for row in rows {
                let (task, said, check): (String, Option<String>, _) = row?;
                if hidden.contains(&task) {
                    continue;
                }
                let check: Option<Value> = check.map(|c| serde_json::from_str(&c)).transpose()?;
                let check = check.map(|c| {
                    json!({ "command": c["command"], "status": c["status"], "exit_code": c["exit_code"] })
                });
                if said.is_some() || check.is_some() {
                    let report = RunReport {
                        said,
                        check,
                        ..RunReport::default()
                    };
                    reports.insert(task, report);
                }
            }
            // To write to a Session does not take it over, and wakes nobody. Whoever leads it can
            // read here what was said.
            let mut query = db.prepare(
                "SELECT id,text FROM (SELECT w.id,e.payload_json->>'$.text' AS text,e.seq,
                   row_number() OVER (PARTITION BY w.id ORDER BY e.seq DESC) AS nth
                 FROM work_items w JOIN runs r ON r.id=(SELECT id FROM runs WHERE task_id=w.id ORDER BY admitted_at DESC,id DESC LIMIT 1)
                 JOIN agent_queue_items q ON q.agent_id=r.agent_id AND q.origin_host=0 AND q.created_at>=r.admitted_at
                 JOIN timeline_events e ON e.id=q.input_event_id AND e.codec=0
                 WHERE w.owner_agent_id=? AND w.origin_role='owner' AND w.lifecycle='open') WHERE nth<=3 ORDER BY id,seq",
            )?;
            let rows = query.query_map([bot.to_string()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                if let (task, Some(text)) = row? {
                    reports.entry(task).or_default().told.push(text);
                }
            }
            for (task, one) in super::results::found(db, &bot.to_string())? {
                reports.entry(task).or_default().found.push(one);
            }
            let mut query = db.prepare(
                "SELECT w.id,g.title FROM work_items w JOIN gates g ON g.agent_id=w.active_agent_id AND g.status='pending'
                 WHERE w.owner_agent_id=? AND w.origin_role='owner' AND w.lifecycle='open' ORDER BY g.created_at,g.id",
            )?;
            let rows = query.query_map([bot.to_string()], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?))
            })?;
            for row in rows {
                let (task, title) = row?;
                reports.entry(task).or_default().asks.push(title);
            }
            // What its Tasks wait for or work from can be of a project that it gets nothing of. How that stands
            // is read together with whether it may know.
            let its = bot.to_string();
            let of = |sql: &str| -> Result<Vec<String>> {
                let all = db.prepare(sql)?.query_map([&its], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                Ok(all)
            };
            for task in of(
                "SELECT id FROM work_items WHERE owner_agent_id=? AND (id IN (SELECT task_id FROM work_item_edges)
                   OR id IN (SELECT work_item_id FROM work_refs))",
            )? {
                for need in super::ways::needs(db, &task)? {
                    if super::scope::sees_work(db, &its, &within, &need.work_item_id)? {
                        reports.entry(task.clone()).or_default().needs.push(need);
                    }
                }
            }
            for task in of(
                "SELECT id FROM work_items WHERE owner_agent_id=? AND id IN (SELECT work_item_id FROM work_inputs)",
            )? {
                for (from, input) in super::inputs::from(db, &task)? {
                    if match from {
                        Some(from) => super::scope::sees_work(db, &its, &within, &from)?,
                        None => true,
                    } {
                        reports.entry(task.clone()).or_default().inputs.push(input);
                    }
                }
            }
            for (task, view) in super::review::led(db, &bot.to_string(), &within)? {
                reports.entry(task).or_default().review = Some(view);
            }
            Ok(reports)
        })
        .await
    }
}
