//! Which projects the context of a specialist may hold. It is one Bot with one conversation for its
//! owner, but what it reads in one project does not go along into another. So each of its turns has a
//! scope from before anything is loaded: no project, one, or all of a Goal that it leads. A turn is
//! given only what was said in turns whose scope is within its own, and goes on only in a native session of
//! exactly its own. What a Bot may only see handed in for a Goal is marked as that, so a turn for the Goal
//! never gets what was said in one that held all of that project.
use super::{Result, StoreError, StorePool, bots, memory, queue};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, EventId, PhysicalSessionId, ProjectId, WorkItemId},
    store::{About, Held, QueueEntry, QueueInput, ScopeStore, StoreResult, Within},
};
use std::collections::BTreeSet;

/// Marks in `sender_ref` that a Bot sent itself from a Goal into one of its projects.
pub(super) const GO: &str = "go";
const OTHER: StoreError = StoreError::CannotRun(
    "that is of another project than this turn is about; the user can ask about it with `sei bot send --project`",
);

/// Whether the turn `turn` held nothing that is outside of `within`. Both are SQL; without `within`
/// there is no limit.
pub(super) fn held(turn: &str, within: &str) -> String {
    format!(
        "({within} IS NULL OR EXISTS(SELECT 1 FROM physical_sessions sc WHERE sc.id={turn} AND sc.scope_json IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM json_each(sc.scope_json) sj WHERE sj.value NOT IN (SELECT value FROM json_each({within})))))"
    )
}

pub(super) fn text(within: &Within) -> Result<Option<String>> {
    Ok(match within {
        Some(all) => Some(serde_json::to_string(
            &all.iter().copied().collect::<BTreeSet<_>>(),
        )?),
        None => None,
    })
}

pub(super) fn read(text: Option<&str>) -> Result<Within> {
    Ok(text.map(serde_json::from_str).transpose()?)
}

fn limited(db: &Connection, agent: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM agents WHERE id=? AND bot_role='specialist'")?
        .exists([agent])?)
}

/// What this turn's context may hold. One of which nobody knows it holds no project.
pub(super) fn of_turn(db: &Connection, turn: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT iif(a.bot_role='specialist',coalesce(p.scope_json,'[]'),NULL) FROM physical_sessions p JOIN agents a ON a.id=p.agent_id WHERE p.id=?",
            [turn],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// The projects that a context for this work holds: for a Goal all that its parts are in. A Task is of its
/// own project, also where a part of it goes further, so whoever leads it can still be told of it.
pub(super) fn of_work(db: &Connection, item: &str) -> Result<BTreeSet<String>> {
    let (goal, own): (bool, Option<String>) = db
        .prepare_cached("SELECT kind='goal',project_id FROM work_items WHERE id=?")?
        .query_row([item], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .unwrap_or_default();
    match goal {
        true => of_parts(db, item),
        false => Ok(own.into_iter().collect()),
    }
}

/// The projects that the work and all below it are in, which is what a review of it goes through.
pub(super) fn of_parts(db: &Connection, item: &str) -> Result<BTreeSet<String>> {
    let mut query = db.prepare_cached(
        "SELECT project_id FROM work_items WHERE id=?1 AND project_id IS NOT NULL
         UNION SELECT t.project_id FROM work_items t WHERE t.project_id IS NOT NULL AND t.plan_status='ready' AND t.id IN (
           WITH RECURSIVE down(id) AS (SELECT ?1
             UNION SELECT c.id FROM work_items c JOIN down ON c.parent_id=down.id) SELECT id FROM down)",
    )?;
    let all = query.query_map([item], |r| r.get(0))?;
    Ok(all.collect::<rusqlite::Result<_>>()?)
}

/// Whether a context of `within` may hold this work.
pub(super) fn shows(db: &Connection, within: Option<&str>, item: &str) -> Result<bool> {
    let Some(within) = within else {
        return Ok(true);
    };
    let within: BTreeSet<Held> = serde_json::from_str(within)?;
    let own: Option<String> = db
        .query_row(
            "SELECT project_id FROM work_items WHERE id=?",
            [item],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(own) = own
        && !within.contains(&all_of(&own)?)
    {
        return Ok(false);
    }
    Ok(of_work(db, item)?.is_subset(&projects(&within)))
}

fn all_of(project: &str) -> Result<Held> {
    Ok(Held::All(
        project.parse().map_err(|_| StoreError::Reconcile)?,
    ))
}

fn projects(within: &BTreeSet<Held>) -> BTreeSet<String> {
    (within.iter())
        .map(|held| held.project().to_string())
        .collect()
}

/// What `lead` may read together for this Goal: all of its projects, if it leads the Goal and works in
/// every one of them or may read what is handed in there.
fn of_goal(db: &Connection, lead: &str, goal: &str) -> Result<Option<BTreeSet<Held>>> {
    let leads = db
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND kind='goal' AND lifecycle='open' AND owner_agent_id=?")?
        .exists((goal, lead))?;
    let mut all = BTreeSet::new();
    for project in of_work(db, goal)? {
        if !leads || !reads(db, lead, &project)? {
            return Ok(None);
        }
        let held = all_of(&project)?;
        all.insert(match bots::allows(db, lead, &project)? {
            true => held,
            false => Held::HandedIn(held.project()),
        });
    }
    Ok(leads.then_some(all))
}

/// What a turn may hold that `lead` is woken for because of `item`. `None`: it has no such limit.
/// `Some(None)`: it may not read about that now, so it is not woken, and a person is asked in time.
pub(super) fn to_wake(db: &Connection, lead: &str, item: &str) -> Result<Option<Option<String>>> {
    if !limited(db, lead)? {
        return Ok(None);
    }
    let goal: Option<String> = db.query_row(
        "SELECT iif(kind='goal',id,goal_id) FROM work_items WHERE id=?",
        [item],
        |r| r.get(0),
    )?;
    let whole = match goal {
        Some(goal) => of_goal(db, lead, &goal)?,
        None => None,
    };
    let own = match whole {
        Some(whole) => whole,
        None => (of_work(db, item)?.iter())
            .map(|project| all_of(project))
            .collect::<Result<_>>()?,
    };
    let own = serde_json::to_string(&own)?;
    Ok(Some(Some(own).filter(|own| {
        // An error is no permission.
        still(db, lead, own).unwrap_or(false)
    })))
}

/// Whether `bot` may have all of this in one context now.
pub(super) fn still(db: &Connection, bot: &str, scope: &str) -> Result<bool> {
    let all: BTreeSet<Held> = serde_json::from_str(scope)?;
    if !bound(db, bot, &all)? {
        return Ok(false);
    }
    let all = projects(&all);
    if all.len() < 2 {
        return Ok(true);
    }
    // The Goal can have got another project since.
    let mut query = db.prepare_cached(
        "SELECT id FROM work_items WHERE owner_agent_id=? AND kind='goal' AND lifecycle='open'",
    )?;
    let goals = query.query_map([bot], |r| r.get::<_, String>(0))?;
    for goal in goals {
        if all.is_subset(&of_work(db, &goal?)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the Bot may read what work in this project handed in for a Goal that it leads.
pub(super) fn reads(db: &Connection, bot: &str, project: &str) -> Result<bool> {
    Ok(bots::allows(db, bot, project)?
        || db
            .prepare_cached("SELECT 1 FROM bot_evidence e JOIN projects p ON p.id=e.project_id AND p.deleted_at IS NULL WHERE e.bot_id=? AND e.project_id=?")?
            .exists([bot, project])?)
}

/// How much of this project the Bot gets in a context of `within` now: nothing, only what was handed in, or
/// all of it.
pub(super) fn sees(
    db: &Connection,
    bot: &str,
    within: &Within,
    project: &str,
) -> Result<Option<bool>> {
    let held = match within {
        None => Some(true),
        Some(all) => (all
            .iter()
            .filter(|held| held.project().to_string() == project))
        .map(|held| matches!(held, Held::All(_)))
        .max(),
    };
    Ok(match held {
        Some(all) if bots::allows(db, bot, project)? => Some(all),
        Some(_) if reads(db, bot, project)? => Some(false),
        _ => None,
    })
}

/// Whether the Bot gets anything of this work in a context of `within` now.
pub(super) fn sees_work(db: &Connection, bot: &str, within: &Within, item: &str) -> Result<bool> {
    let project: Option<String> = db
        .prepare_cached("SELECT project_id FROM work_items WHERE id=?")?
        .query_row([item], |r| r.get(0))
        .optional()?
        .flatten();
    Ok(match project {
        Some(project) => sees(db, bot, within, &project)?.is_some(),
        None => true,
    })
}

/// Each still as much as it was.
fn bound(db: &Connection, bot: &str, all: &BTreeSet<Held>) -> Result<bool> {
    for held in all {
        let project = held.project().to_string();
        let may = match held {
            Held::All(_) => bots::allows(db, bot, &project)?,
            Held::HandedIn(_) => reads(db, bot, &project)?,
        };
        if !may {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What the person and the Bot last talked about, if it still may.
fn usual(db: &Connection, bot: &str) -> Result<String> {
    let last: Option<String> = db
        .prepare_cached(
            "SELECT scope_json FROM agent_queue_items WHERE agent_id=? AND origin_host=0 AND scope_json IS NOT NULL
               AND status NOT IN ('recalled','cancelled') ORDER BY rowid DESC LIMIT 1",
        )?
        .query_row([bot], |r| r.get(0))
        .optional()?;
    if let Some(last) = last
        && still(db, bot, &last)?
    {
        return Ok(last);
    }
    Ok(match bots::scope(db, bot)?.as_slice() {
        [only] => serde_json::to_string(&[only.to_string()])?,
        _ => "[]".into(),
    })
}

/// What an input from a person is about. `now` is what the turn holds that it goes to, if it goes to
/// a running one.
pub(super) fn asked(
    db: &Connection,
    bot: &str,
    about: &About,
    now: Option<&str>,
) -> Result<Option<String>> {
    if !limited(db, bot)? {
        return match about {
            About::Same | About::Named(_) | About::Turn(_) => Ok(None),
            _ => Err(StoreError::CannotRun(
                "only a specialist keeps its projects apart, so only for one of these you say which it is about",
            )),
        };
    }
    let before = || match now {
        Some(now) => Ok(now.to_owned()),
        None => usual(db, bot),
    };
    let one = |project: &ProjectId| serde_json::to_string(&[project.to_string()]);
    Ok(Some(match about {
        About::Same => before()?,
        About::Turn(turn) => of_turn(db, &turn.to_string())?.ok_or(StoreError::Reconcile)?,
        About::Nothing => "[]".into(),
        About::Project(project) => {
            if !bots::allows(db, bot, &project.to_string())? {
                return Err(StoreError::CannotRun(
                    "this Bot does not work in that project",
                ));
            }
            one(project)?
        }
        About::Goal(goal) => {
            let all = of_goal(db, bot, &goal.to_string())?.ok_or(StoreError::CannotRun(
                "a Bot reads all projects of a Goal together only if it leads that Goal, and works in every one of them or may read what is handed in there",
            ))?;
            serde_json::to_string(&all)?
        }
        About::Named(named) => {
            let mut its = BTreeSet::new();
            for project in named {
                let project = project.to_string();
                if bots::allows(db, bot, &project)? {
                    its.insert(project);
                }
            }
            let before = before()?;
            let held: BTreeSet<String> = serde_json::from_str(&before)?;
            match its.len() {
                _ if its.is_subset(&held) => before,
                1 => serde_json::to_string(&its)?,
                _ => {
                    return Err(StoreError::CannotRun(
                        "this names several projects, and a Bot reads those together only for a Goal that it leads; say \
                         which one it is about with --project, or name the Goal with --goal",
                    ));
                }
            }
        }
    }))
}

/// What the next turn of `agent` holds, if nobody said it.
pub(super) fn next(db: &Connection, agent: &str) -> Result<Option<String>> {
    asked(db, agent, &About::Same, None)
}

/// Nothing that a tool of this turn names may be of a project that it does not hold. What nobody
/// knows is for the tool to refuse. A Task that belongs to a Goal of several is of its own project.
fn within(tx: &Transaction<'_>, turn: &str, named: &[String]) -> Result<Within> {
    let bot = bots::speaking(tx, turn)?;
    let Some(scope) = of_turn(tx, turn)? else {
        return Ok(None);
    };
    let all: BTreeSet<Held> = serde_json::from_str(&scope)?;
    // It was taken away while the turn ran.
    if !bound(tx, &bot, &all)? {
        return Err(StoreError::CannotRun(
            "you no longer work in a project that this turn is about; say so, and do nothing more",
        ));
    }
    for name in named {
        let work: Option<String> = tx
            .prepare_cached(
                "SELECT id FROM work_items WHERE id=?1
                 UNION ALL SELECT work_item_id FROM coordination_duties WHERE id=?1
                 UNION ALL SELECT task_id FROM runs WHERE id=?1
                 UNION ALL SELECT work_item_id FROM gates WHERE id=?1 AND work_item_id IS NOT NULL
                 UNION ALL SELECT w.id FROM work_items w,json_each(w.artifacts_json) e
                   WHERE ?1 LIKE 'art\\_%' ESCAPE '\\' AND e.value->>'$.artifact_id'=substr(?1,1,instr(?1||'@','@')-1) LIMIT 1",
            )?
            .query_row([name], |r| r.get(0))
            .optional()?;
        let of: Option<String> = tx
            .prepare_cached(
                "SELECT id FROM projects WHERE id=?1 UNION ALL SELECT filter_config_json->>'$.project' FROM connectors WHERE id=?1 AND filter_config_json->>'$.project' IS NOT NULL
                 UNION ALL SELECT p.project_id FROM plugin_flows f JOIN plugin_rules r ON r.id=f.rule_id JOIN plugins p ON p.id=r.plugin_id WHERE f.id=?1 LIMIT 1",
            )?
            .query_row([name], |r| r.get(0))
            .optional()?;
        let fine = match (work, of) {
            (Some(work), _) => shows(tx, Some(&scope), &work)?,
            (None, Some(project)) => all.contains(&all_of(&project)?),
            (None, None) => true,
        };
        if !fine {
            return Err(OTHER);
        }
    }
    read(Some(&scope))
}

/// What the Bot is told there. Nothing that it found in the other projects comes along.
const WENT: &str = "Sei: you sent yourself here from a Goal that you lead, to go on with it in this one project. \
What you read and said there is not here, on purpose: whoever works in this project does not see the others. Call \
sei_board: it has what stands in this project. Then write what has to be done here from that alone, and suggest it or \
tell the user.";

/// Queue a turn of the same Bot that holds nothing but this project of the Goal.
fn go(tx: &Transaction<'_>, turn: &str, goal: &str, project: &str) -> Result<()> {
    let bot = bots::speaking(tx, turn)?;
    let scope: BTreeSet<String> = match of_turn(tx, turn)? {
        Some(scope) => serde_json::from_str(&scope)?,
        None => BTreeSet::new(),
    };
    if scope.len() < 2 {
        return Err(StoreError::CannotRun(
            "only a turn for a Goal of several projects can send you into one of them; otherwise ask the user for a \
             message about that project",
        ));
    }
    let there = all_of(project)?;
    if of_goal(tx, &bot, goal)?.is_none_or(|all| !all.contains(&there)) {
        return Err(StoreError::CannotRun(
            "name a Goal that you lead and one of its projects that you work in",
        ));
    }
    let there = serde_json::to_string(&[project])?;
    let waits = tx
        .prepare_cached("SELECT 1 FROM agent_queue_items WHERE agent_id=? AND sender_ref=? AND scope_json=? AND status='pending'")?
        .exists((&bot, GO, &there))?;
    if waits {
        return Ok(());
    }
    queue::check_open(tx, &bot)?;
    let (title, objective, by_bot): (String, Option<String>, bool) = tx.query_row(
        "SELECT title,objective_md,proposed_in IS NOT NULL FROM work_items WHERE id=?",
        [goal],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let what = match by_bot {
        true => "You wrote yourself what it is for, with all of its projects in view, so that is not repeated \
                 here. If the Tasks here do not tell you enough, ask the user."
            .to_owned(),
        false => format!(
            "The user wrote what it is for:\n\n{title}\n\n{}",
            objective.unwrap_or_default()
        ),
    };
    queue::by_host(
        tx,
        &bot,
        GO,
        &format!("{WENT} The Goal is {goal}. {what}"),
        Some(&there),
    )
}

impl ScopeStore for StorePool {
    async fn enqueue_about(&self, input: &QueueInput, about: &About) -> StoreResult<QueueEntry> {
        let (input, about) = (input.clone(), about.clone());
        self.queued(move |tx| queue::enqueue(tx, &input, &about))
            .await
    }

    async fn talks_about(&self, bot: AgentId, about: About) -> StoreResult<Within> {
        self.reading(move |db| read(asked(db, &bot.to_string(), &about, None)?.as_deref()))
            .await
    }

    async fn within(&self, turn: PhysicalSessionId, named: Vec<String>) -> StoreResult<Within> {
        self.queued(move |tx| within(tx, &turn.to_string(), &named))
            .await
    }

    async fn work_within(&self, within: Within, work: Vec<String>) -> StoreResult<Vec<String>> {
        self.reading(move |db| {
            let within = text(&within)?;
            let mut all = Vec::new();
            for item in work {
                if shows(db, within.as_deref(), &item)? {
                    all.push(item);
                }
            }
            Ok(all)
        })
        .await
    }

    async fn said_within(&self, within: Within, events: Vec<EventId>) -> StoreResult<Vec<EventId>> {
        // What is archived is found nowhere else, and only of what has no limit is anything archived.
        if within.is_none() {
            return Ok(events);
        }
        self.reading(move |db| {
            let within = text(&within)?;
            let mut query = db.prepare_cached(&format!(
                "SELECT 1 FROM timeline_events e WHERE e.id=?1 AND {}",
                held("e.physical_session_id", "?2")
            ))?;
            let mut all = Vec::new();
            for event in events {
                if query.exists((event.to_string(), &within))? {
                    all.push(event);
                }
            }
            Ok(all)
        })
        .await
    }

    async fn astray(&self, bot: AgentId) -> StoreResult<Option<PhysicalSessionId>> {
        self.reading(move |db| {
            let bot = bot.to_string();
            let running: Option<(String, String)> = db
                .query_row(
                    "SELECT p.id,p.scope_json FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
                     WHERE a.id=? AND a.status='running' AND p.status='delivering' AND p.scope_json IS NOT NULL",
                    [&bot],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok(match running {
                Some((turn, scope)) if !bound(db, &bot, &serde_json::from_str(&scope)?)? => {
                    Some(turn.parse().map_err(|_| StoreError::Reconcile)?)
                }
                _ => None,
            })
        })
        .await
    }

    async fn go_to_project(
        &self,
        turn: PhysicalSessionId,
        goal: WorkItemId,
        project: ProjectId,
    ) -> StoreResult<()> {
        self.queued(move |tx| {
            go(
                tx,
                &turn.to_string(),
                &goal.to_string(),
                &project.to_string(),
            )
        })
        .await
    }

    async fn wish_for_all(&self, turn: PhysicalSessionId, note: &str) -> StoreResult<()> {
        let note = note.to_owned();
        self.queued(move |tx| memory::wish(tx, &turn.to_string(), &note))
            .await
    }
}
