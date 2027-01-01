//! What waits for a person. A card is read from what is there and never stored, so it can neither
//! outlive what it stands for nor miss it.
use super::{
    Result, StoreError, StorePool, authorization, automations, bots, budget, channels, deliveries,
    dispatch, duties, estop, evidence, gates, graph, limits,
    project::{NOW, new_id},
    race, results, review,
    session::{self, OBSERVED},
    tools, upkeep,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{DeviceId, GateId, PhysicalSessionId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{
        ADD_REPOSITORY, AFTER_LIMIT, CardOption, ConflictSide, FeedCard, FeedStore, MutualWait,
        QUESTION, StoreResult, WorkItemChange,
    },
};
use serde_json::{Value, json};

const REPORT: &str = "feed.report_conflict";
const ANSWER: &str = "feed.respond";
/// What still runs this long after its turn is no longer expected to end by itself.
const BACKGROUND_HOURS: i64 = 1;
/// A question names what it holds up, one by one.
const TASKS: usize = 20;
const DEMAND: usize = 2000;
/// Whoever took a Task over is reminded of it after this long. Nothing else comes of it.
const HELD_MINUTES: i64 = 30;
/// A card that has waited this long counts as if one more Task waited for it.
const AGES_HOURS: i64 = 4;

pub(super) fn option(id: &str, label: &str, refused: Option<&str>) -> CardOption {
    CardOption {
        id: id.into(),
        label: label.into(),
        refused: refused.map(str::to_owned),
    }
}

/// A time that a Task was to run at passed, and nothing ran since. One that repeats only mentions it,
/// and not over a run that needs somebody.
const MISSED: &str = "(w.trigger_config_json->>'$.missed.last'>coalesce(r.admitted_at,'')
  AND (w.next_run_at IS NULL AND w.trigger_kind<>'webhook' OR r.id IS NULL OR r.outcome NOT IN ('failed','faulted')))";

/// Fills in the version: a change of what is asked makes an earlier answer worthless. Who is in
/// charge is not a part of it, because the answer goes to whoever that is by then.
fn versioned(mut card: FeedCard) -> Result<FeedCard> {
    let asked = json!([card.card_id, card.kind, card.title, card.details]);
    card.version = canonical_content_sha256(&asked)?;
    Ok(card)
}

fn questions(db: &Connection, cards: &mut Vec<FeedCard>) -> Result<()> {
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
        Option<String>,
    );
    let rows: Vec<Row> = db
        .prepare(
            "SELECT q.id,q.title,q.work_item_id,q.agent_id,
               coalesce(w.owner_agent_id,CASE a.kind WHEN 'bot' THEN a.id END),q.payload_json,q.created_at,
               coalesce(w.project_id,k.project_id)
             FROM gates q LEFT JOIN work_items w ON w.id=q.work_item_id LEFT JOIN agents a ON a.id=q.agent_id
             LEFT JOIN workspaces k ON k.id=a.workspace_id WHERE q.status='pending'",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, title, task, agent, lead, payload, created_at, project_id) in rows {
        let mut asked: Value = serde_json::from_str(&payload)?;
        let conflict = asked["conflict"].take();
        let (options, details, blocks) = if conflict.is_object() {
            let mut options: Vec<_> = (conflict["sides"].as_array().into_iter().flatten())
                .map(|side| {
                    let goal = side["goal_id"].as_str().unwrap_or_default();
                    let title = side["title"].as_str().unwrap_or_default();
                    option(
                        goal,
                        &format!("Keep “{title}”, cancel the other Tasks"),
                        None,
                    )
                })
                .collect();
            options.push(option("both", "They fit together: go on with both", None));
            let holds = conflict["holds"].as_array().map_or(0, Vec::len);
            (options, conflict, holds as i64)
        } else if let Some(seq) = asked["stuck"]["seq"].as_i64() {
            // Read each time, so that what was purged is gone from here too.
            let reason: Option<String> = db
                .query_row(
                    &format!("SELECT {OBSERVED}->>'$.reason' FROM timeline_events e WHERE e.seq=? AND e.codec=0"),
                    [seq],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let options = vec![
                option("approve", "Start it over", None),
                option("deny", "Leave it as it is", None),
            ];
            let again = match &agent {
                Some(bot) => upkeep::again(db, bot)?,
                None => false,
            };
            (
                options,
                json!({ "stuck": true, "reason": reason, "again": again }),
                0,
            )
        } else if asked["plan"].is_object() {
            let options = vec![option("approve", "Do it", None), option("deny", "No", None)];
            (options, json!({ "plan": asked["plan"] }), 0)
        } else if asked["automation"].is_object() {
            let options = vec![
                option("approve", "Approve this version", None),
                option("deny", "No", None),
            ];
            let rule = automations::card(db, &asked["automation"])?;
            (options, json!({ "automation": rule }), 0)
        } else if asked["look"].is_object() {
            let options = vec![option("deny", "Put it away", None)];
            (options, json!({ "look": asked["look"] }), 0)
        } else {
            let place = match &agent {
                Some(agent) => gates::place(db, agent)?,
                None => None,
            };
            let about: Option<String> = match asked["duty_id"].as_str() {
                Some(duty) => db
                    .query_row(
                        "SELECT watch_json->>'$.about' FROM coordination_duties WHERE id=?",
                        [duty],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten(),
                None => None,
            };
            let details = json!({ "requests": asked["requests"], "run_id": asked["run_id"],
                "duty_id": asked["duty_id"], "target_env": place, "about": about });
            let (yes, no) = match () {
                () if asked["duty_id"].is_string() => ("Have it looked at again", "Let it be"),
                () if asked["requests"][0]["tool"] == QUESTION => ("Answer, in the note", "Deny"),
                () if asked["requests"][0]["tool"] == AFTER_LIMIT => ("Go on", "End the run"),
                () if asked["requests"][0]["tool"] == ADD_REPOSITORY => {
                    ("Add it to the project", "Deny")
                }
                () => ("Approve once", "Deny"),
            };
            let options = vec![option("approve", yes, None), option("deny", no, None)];
            (options, details, waiting_for(db, task.as_deref())?)
        };
        // One that is still looked into has nothing to read yet.
        let look = &details["look"];
        let needs_you =
            !look.is_object() || look["answer"].is_string() || look["failed"].is_string();
        cards.push(versioned(FeedCard {
            card_id: id,
            kind: "gate".into(),
            version: String::new(),
            needs_you,
            title,
            project_id,
            work_item_id: task,
            session_id: agent.as_deref().and_then(session::named),
            lead,
            options,
            details,
            blocks,
            created_at,
        })?);
    }
    Ok(())
}

/// Whether approved work waits for this Task, however many Tasks that are.
pub(super) const HOLDS_UP: &str =
    "EXISTS(SELECT 1 FROM work_item_edges e JOIN work_items d ON d.id=e.task_id
    WHERE e.depends_on_id=w.id AND d.lifecycle='open' AND d.plan_status='ready')";

/// How many open Tasks wait for this one.
fn waiting_for(db: &Connection, task: Option<&str>) -> Result<i64> {
    Ok(db
        .prepare_cached(
            "SELECT count(*) FROM work_item_edges e JOIN work_items d ON d.id=e.task_id
             WHERE e.depends_on_id=? AND d.lifecycle='open'",
        )?
        .query_row([task], |r| r.get(0))?)
}

/// Whether a person is asked about this Task now, and can answer.
// shortcut: it makes the cards of all Tasks; look for the one alone if a failed run takes long to
// follow up on in a large Space.
pub(super) fn answerable(db: &Connection, task: &str) -> Result<bool> {
    let mut cards = Vec::new();
    questions(db, &mut cards)?;
    tasks(db, &mut cards)?;
    let its = |card: &&FeedCard| card.work_item_id.as_deref() == Some(task) || card.card_id == task;
    let can = |card: &FeedCard| card.needs_you && card.options.iter().any(|o| o.refused.is_none());
    Ok(cards.iter().filter(its).any(can))
}

/// Whether somebody can say yes or no to this suggestion or question, of a person's own accord.
pub(super) fn offered(db: &Connection, id: &str) -> Result<bool> {
    let mut cards = Vec::new();
    questions(db, &mut cards)?;
    tasks(db, &mut cards)?;
    let can = |card: &FeedCard| card.options.iter().any(|o| o.refused.is_none());
    Ok(cards.iter().any(|card| card.card_id == id && can(card)))
}

fn tasks(db: &Connection, cards: &mut Vec<FeedCard>) -> Result<()> {
    struct Row {
        id: String,
        title: String,
        project: Option<String>,
        lead: Option<String>,
        session: Option<String>,
        updated_at: String,
        lifecycle: String,
        plan: String,
        objective: Option<String>,
        done_when: Option<String>,
        run: Option<String>,
        outcome: Option<String>,
        reason: Option<String>,
        split: bool,
        missed: Option<String>,
        goes_on: bool,
        holds_up: bool,
        /// The name that the program gave which asked for it.
        program: Option<String>,
        /// Whom a Bot wants to give it to at the same time.
        race: Option<Value>,
        /// What was set for it, if that was stopped.
        stopped: Option<String>,
        command: Option<String>,
        /// What its Bot says that it is the answer to.
        follows: Value,
        goal: bool,
    }
    // A Task that somebody took over, or that waits for an answer, asks for nothing else.
    let rows: Vec<Row> = db
        .prepare(&format!(
            "SELECT w.id,w.title,w.project_id,w.owner_agent_id,w.bound_agent_id,w.updated_at,w.lifecycle,w.plan_status,
               w.objective_md,w.done_when_md,r.id,r.outcome,
               (SELECT s.result_json->>'$.reason' FROM run_steps s WHERE s.run_id=r.id ORDER BY s.rowid DESC LIMIT 1),
               {split} AS split,
               CASE WHEN {missed} THEN w.trigger_config_json->>'$.missed.why' END,{goes_on},{holds_up},
               iif({submitted},substr(w.event_match_key,5),NULL),w.plan_artifact_json->'$.asked',
               iif({stopped},w.trigger_config_json,NULL),w.verifier_json->>'$.command',
               (SELECT json_group_array(json_object('work_item_id',f.id,'title',f.title)) FROM json_each(w.work_refs_json,'$.follows') x JOIN work_items f ON f.id=x.value),
               w.kind='goal'
             FROM work_items w LEFT JOIN runs r ON r.id=
               (SELECT id FROM runs l WHERE l.task_id=w.id ORDER BY l.admitted_at DESC,l.id DESC LIMIT 1)
             WHERE (w.plan_status='draft' OR NOT {groups}) AND w.execution_mode<>'wake_bot' AND (
               (w.lifecycle='completed' AND w.notify_on_done=1)
               OR (w.lifecycle='open' AND w.cancel_at IS NULL AND w.held_by_member_id IS NULL AND (
                 (w.plan_status='draft' AND (w.proposed_in IS NOT NULL OR {delegated} OR w.origin_role='unknown' OR {from} OR {submitted}
                   OR {holds_up})
                   AND NOT {ended})
                 OR (w.plan_status='ready' AND NOT {race} AND NOT {unpicked}
                   AND NOT EXISTS(SELECT 1 FROM gates q WHERE q.status='pending' AND q.work_item_id=w.id)
                   AND NOT {held}
                   AND ({stopped} OR CASE WHEN {split}
                     THEN NOT EXISTS(SELECT 1 FROM work_items w2 WHERE w2.parent_id=w.id AND {undone})
                     ELSE coalesce(r.outcome,'') IN ('failed','faulted') OR (r.outcome='completed' AND NOT {goes_on}) OR {missed} END)))))",
            groups = graph::groups(),
            split = graph::SPLIT,
            ended = graph::above_is("p.lifecycle<>'open'"),
            held = HELD.0,
            holds_up = HOLDS_UP,
            missed = MISSED,
            goes_on = super::schedule::GOES_ON,
            stopped = super::schedule::STOPPED,
            from = channels::FROM,
            submitted = super::runs::SUBMITTED,
            delegated = super::handed::IS,
            undone = graph::UNDONE.replace("w.", "w2."),
            race = race::IS.0,
            unpicked = race::UNPICKED.0,
        ))?
        .query_map([], |r| {
            Ok(Row {
                id: r.get(0)?,
                title: r.get(1)?,
                project: r.get(2)?,
                lead: r.get(3)?,
                session: r.get(4)?,
                updated_at: r.get(5)?,
                lifecycle: r.get(6)?,
                plan: r.get(7)?,
                objective: r.get(8)?,
                done_when: r.get(9)?,
                run: r.get(10)?,
                outcome: r.get(11)?,
                reason: r.get(12)?,
                split: r.get(13)?,
                missed: r.get(14)?,
                goes_on: r.get(15)?,
                holds_up: r.get(16)?,
                program: r.get(17)?,
                race: r.get::<_, Option<String>>(18)?.and_then(|race| serde_json::from_str(&race).ok()),
                stopped: r.get(19)?,
                command: r.get(20)?,
                follows: r.get::<_, String>(21).map(|all| serde_json::from_str(&all).unwrap_or_default())?,
                goal: r.get(22)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    for row in rows {
        let cancel = option("cancel", "Cancel the Task", None);
        let unchecked = graph::unchecked(db, &row.id)?;
        let accept = |db| {
            let why = graph::undeliverable(db, &row.id)?;
            let label = match unchecked {
                true => "Accept it although its check did not pass on this",
                false => "Accept what it delivered",
            };
            Ok::<_, StoreError>(option("accept", label, why))
        };
        let review = review::current(db, &row.id)?;
        // What its parts show is with them.
        let shown = match row.split {
            true => None,
            false => evidence::of(db, &row.id)?,
        };
        let reworded = shown.is_some_and(|shown| shown.text == evidence::Text::Changed);
        let unseen = row.outcome.as_deref() == Some("faulted");
        let failed = unseen || row.outcome.as_deref() == Some("failed");
        let refused = unseen.then_some(super::runs::UNSEEN);
        let retry = option("retry", "Try the same again", refused);
        let mut schedule = Value::Null;
        let (kind, needs_you, options) = if row.lifecycle == "completed" {
            ("done", false, vec![option("seen", "Seen", None)])
        } else if row.plan == "draft" {
            let label = if row.goal {
                "Approve"
            } else {
                "Approve and start"
            };
            let start = option("approve", label, None);
            (
                "proposal",
                row.holds_up || super::handed::of(db, &row.id)?.is_some(),
                vec![start, option("reject", "Reject", None)],
            )
        } else if let Some(kept) = &row.stopped {
            let (mut options, was) = super::schedule::stopped(db, kept, "Cancel the Task")?;
            schedule = was;
            if failed {
                options.insert(0, retry);
            }
            ("stopped", true, options)
        } else if row.missed.is_some() {
            let run = option("run", "Run it now", None);
            ("missed", !row.goes_on, vec![run, cancel])
        } else if row.split || row.outcome.as_deref() == Some("completed") {
            (
                "review",
                // Its lead looks at the whole of it first.
                match row.split && review::awaited(db, &row.id)? {
                    true => !duties::with_lead(db, &row.id)?,
                    false => review.is_some() || !review::coming(db, &row.id)?,
                },
                // Nobody cancels a Goal. They end it, or add what is still to do.
                match row.goal {
                    true => vec![accept(db)?],
                    false => vec![accept(db)?, cancel],
                },
            )
        } else {
            ("failed", true, vec![retry, cancel])
        };
        let reason = match kind {
            "stopped" if failed => {
                let how = match unseen {
                    true => "Nobody saw how its last run ended",
                    false => "Its last run failed",
                };
                let why = row.reason.map(|why| format!(": {why}"));
                Some(format!(
                    "{}. {how}{}",
                    super::schedule::WHY,
                    why.unwrap_or_default()
                ))
            }
            "stopped" => Some(super::schedule::WHY.into()),
            _ => row.missed.or(row.reason),
        };
        let over_budget = failed
            && matches!(kind, "failed" | "stopped")
            && budget::used_up(db, &row.id)?.is_some();
        let blocks = waiting_for(db, Some(&row.id))?;
        // Whoever accepts it accepts exactly this.
        let proof = match kind {
            "review" | "failed" => {
                json!({ "command": row.command, "gone": results::gone(db, &row.id)?,
                "parts": review::parts(db, &row.id, false)?, "gaps": review::gaps(db, &row.id, false)? })
            }
            _ => Value::Null,
        };
        let refused = match kind {
            "proposal" => super::patrols::refused_before(db, &row.id)?,
            _ => None,
        };
        let inputs = super::inputs::of(db, &row.id)?;
        let how = super::ways::shown(db, &row.id)?;
        let by = super::handed::of(db, &row.id)?;
        let lacks = match kind {
            "proposal" => super::routes::lacks(db, &row.id)?,
            _ => None,
        };
        let mut card = versioned(FeedCard {
            card_id: row.id.clone(),
            kind: kind.into(),
            version: String::new(),
            needs_you,
            title: row.title,
            project_id: row.project,
            work_item_id: Some(row.id),
            session_id: row.session.as_deref().and_then(session::named),
            lead: row.lead,
            options,
            details: json!({ "objective": row.objective, "done_when": row.done_when, "inputs": inputs, "how": how, "delegated": by,
                "reworded": reworded, "evidence": shown, "proof": proof, "unchecked": unchecked, "refused_before": refused, "follows": row.follows, "program": row.program, "race": row.race, "review": review, "run_id": row.run, "outcome": row.outcome, "reason": reason, "schedule": schedule, "over_budget": over_budget }),
            blocks,
            created_at: row.updated_at,
        })?;
        // That changes with other work, and the suggestion stays the same one.
        card.details["lacks"] = json!(lacks);
        cards.push(card);
    }
    Ok(())
}

fn sessions(db: &Connection, cards: &mut Vec<FeedCard>) -> Result<()> {
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        String,
    );
    let read = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Row> {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    };
    let of = format!(
        "coalesce(a.title,a.id),k.project_id,{}",
        super::forest::lead("a")
    );
    let paused: Vec<Row> = db
        .prepare(&format!(
            "SELECT a.id,{of},min(q.created_at),json_object('inputs',json_group_array(q.id ORDER BY q.position))
             FROM agent_queue_items q JOIN agents a ON a.id=q.agent_id LEFT JOIN workspaces k ON k.id=a.workspace_id
             WHERE q.status='paused' AND q.urgency='queued' AND a.deleted_at IS NULL GROUP BY a.id"
        ))?
        .query_map([], read)?
        .collect::<rusqlite::Result<_>>()?;
    let endless: Vec<Row> = db
        .prepare(&format!(
            "SELECT a.id,{of},min(e.occurred_at),json_object('tool_calls',json_group_array({OBSERVED}->>'$.tool_call_id'))
             FROM agents a JOIN timeline_events e ON e.physical_session_id=a.active_physical_session_id
             LEFT JOIN workspaces k ON k.id=a.workspace_id
             WHERE a.deleted_at IS NULL AND e.kind='execution.observed' AND e.codec=0
               AND {OBSERVED}->>'$.scope'='tool' AND {OBSERVED}->>'$.phase'='progress'
               AND julianday(e.occurred_at)<julianday('now','-{BACKGROUND_HOURS} hours')
               AND NOT EXISTS(SELECT 1 FROM timeline_events l WHERE l.physical_session_id=e.physical_session_id
                 AND l.kind='execution.observed' AND l.codec=0 AND l.seq>e.seq AND {later}->>'$.scope'='tool'
                 AND {later}->>'$.phase'<>'progress' AND {later}->>'$.tool_call_id'={OBSERVED}->>'$.tool_call_id')
             GROUP BY a.id",
            later = OBSERVED.replace("e.", "l."),
        ))?
        .query_map([], read)?
        .collect::<rusqlite::Result<_>>()?;
    let both = (paused.into_iter().map(|row| (row, true)))
        .chain(endless.into_iter().map(|row| (row, false)));
    for ((id, title, project_id, lead, created_at, details), queue) in both {
        let session = session::of(&id)?;
        let (kind, options) = if queue {
            let unseen = dispatch::has_unconfirmed(db, &id)?.then_some(
                "nobody saw how the last input ended; check it with `sei session queue list`",
            );
            ("queue", vec![option("resume", "Send what waits", unseen)])
        } else {
            ("background", vec![option("stop", "Stop it", None)])
        };
        cards.push(versioned(FeedCard {
            // A Session can have both.
            card_id: if queue {
                session.to_string()
            } else {
                format!("{session}:background")
            },
            kind: kind.into(),
            version: String::new(),
            needs_you: true,
            title,
            project_id,
            work_item_id: None,
            session_id: Some(session),
            lead,
            options,
            details: serde_json::from_str(&details)?,
            blocks: 0,
            created_at,
        })?);
    }
    Ok(())
}

/// Tasks that somebody took over and seems to have left.
fn held(db: &Connection, cards: &mut Vec<FeedCard>) -> Result<()> {
    let mut query = db.prepare(&format!(
        "SELECT w.held_ref,w.title,w.project_id,w.id,w.bound_agent_id,w.owner_agent_id,w.held_at
         FROM work_items w JOIN agents a ON a.id=w.bound_agent_id
         WHERE w.lifecycle='open' AND w.held_by_member_id IS NOT NULL AND a.status<>'running'
           AND julianday(w.held_at)<julianday('now','-{HELD_MINUTES} minutes')
           AND NOT EXISTS(SELECT 1 FROM agent_events e WHERE e.agent_id=a.id AND e.seq>w.held_seq
             AND julianday(e.occurred_at)>=julianday('now','-{HELD_MINUTES} minutes'))"
    ))?;
    let rows = query.query_map([], |r| {
        Ok(FeedCard {
            card_id: r.get(0)?,
            kind: "held".into(),
            version: String::new(),
            needs_you: false,
            title: r.get(1)?,
            project_id: r.get(2)?,
            work_item_id: r.get(3)?,
            session_id: session::named(&r.get::<_, String>(4)?),
            lead: r.get(5)?,
            options: vec![option("hand_back", "Give it back to its Bot", None)],
            details: json!({}),
            blocks: 0,
            created_at: r.get(6)?,
        })
    })?;
    for card in rows {
        cards.push(versioned(card?)?);
    }
    Ok(())
}

/// What is wrong with the Space's own storage. Nothing can be answered: it goes when it is over.
pub(super) fn storage(problems: &[super::Problem]) -> Result<Vec<FeedCard>> {
    let card = |problem: &super::Problem| {
        versioned(FeedCard {
            card_id: format!("storage:{}", problem.kind),
            kind: "storage".into(),
            version: String::new(),
            needs_you: true,
            title: problem.text.clone(),
            project_id: None,
            work_item_id: None,
            session_id: None,
            lead: None,
            options: Vec::new(),
            details: json!({}),
            blocks: 0,
            created_at: String::new(),
        })
    };
    problems.iter().map(card).collect()
}

/// How much more a card counts because it has waited, so that none waits forever behind others.
fn waited(card: &FeedCard) -> i64 {
    let since: Option<jiff::Timestamp> = card.created_at.parse().ok();
    since.map_or(0, |since| {
        jiff::Timestamp::now().duration_since(since).as_hours() / AGES_HOURS
    })
}

/// What a person has to decide comes first, and of that what stops everything, then what holds up
/// the most.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut all = Vec::new();
    questions(db, &mut all)?;
    tasks(db, &mut all)?;
    sessions(db, &mut all)?;
    held(db, &mut all)?;
    let others = (channels::undelivered(db)?.into_iter())
        .chain(channels::stopped(db)?)
        .chain(deliveries::cards(db)?)
        .chain(tools::cards(db)?)
        .chain(super::flows::cards(db)?)
        .chain(super::requests::cards(db)?)
        .chain(super::pulls::cards(db)?)
        .chain(super::results::cards(db)?)
        .chain(super::files::cards(db)?)
        .chain(super::folder::cards(db)?)
        .chain(super::memory::cards(db)?)
        .chain(super::calls::cards(db)?)
        .chain(super::patrols::cards(db)?);
    for card in others {
        all.push(versioned(card)?);
    }
    all.extend(race::cards(db)?);
    for card in limits::cards(db)? {
        all.push(versioned(card)?);
    }
    all.sort_by_cached_key(|c| {
        let first = (!c.needs_you, !c.urgent(), -c.blocks - waited(c));
        (first, c.created_at.clone(), c.card_id.clone())
    });
    Ok(all)
}

/// Refuse an answer to a card that is gone, or that asks something else by now.
pub(super) fn unchanged(db: &Connection, id: &str, seen: &str) -> Result<()> {
    // Nobody is asked about a Goal, but they can look at what is missing.
    let goal = db
        .prepare_cached(&format!(
            "SELECT 1 FROM work_items w WHERE w.id=? AND w.plan_status<>'draft' AND {}",
            graph::groups()
        ))?
        .exists([id])?;
    let version = match goal {
        true => review::seen(db, id)?,
        false => {
            let card = cards(db)?.into_iter().find(|card| card.card_id == id);
            card.ok_or_else(|| StoreError::GateClosed("closed".into()))?
                .version
        }
    };
    match !seen.is_empty() && version.starts_with(seen) {
        true => Ok(()),
        false => Err(StoreError::CannotRun(
            "this has changed since you looked at it; look at the card again",
        )),
    }
}

/// A question about two Goals keeps the Tasks it names from acting, and nothing else.
pub(super) const HELD: (&str, &str) = (
    "EXISTS(SELECT 1 FROM gates q,json_each(q.payload_json,'$.conflict.holds') h WHERE q.status='pending' AND h.value=w.id)",
    "it may contradict another Goal, and nobody decided yet; see `sei feed list`",
);

/// A Bot noticed that two Goals want what does not go together. Which one counts is not its call.
fn report(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    key: &str,
    sides: &[ConflictSide; 2],
) -> Result<GateId> {
    let turn = turn.to_string();
    let bot = bots::speaking(tx, &turn)?;
    estop::refuse_new(tx, None)?;
    let key = format!("{turn}:{key}");
    let digest = canonical_content_sha256(&serde_json::to_value(sides)?)?;
    if let Some(json) = session::prior_receipt(tx, &bot, &key, REPORT, &digest)? {
        return Ok(serde_json::from_str(&json)?);
    }
    if sides[0].goal_id == sides[1].goal_id {
        return Err(StoreError::CannotRun("name two different Goals"));
    }
    let mut sides: Vec<Value> = (sides.iter())
        .map(|side| {
            let demand = side.demand.trim();
            if demand.is_empty()
                || demand.len() > DEMAND
                || side.tasks.is_empty()
                || side.tasks.len() > TASKS
            {
                return Err(StoreError::InvalidEvent);
            }
            let goal = side.goal_id.to_string();
            graph::open_goal(tx, &goal)?;
            let title: String =
                tx.query_row("SELECT title FROM work_items WHERE id=?", [&goal], |r| {
                    r.get(0)
                })?;
            let mut tasks: Vec<String> = side.tasks.iter().map(ToString::to_string).collect();
            tasks.sort();
            tasks.dedup();
            for task in &tasks {
                let project: Option<String> = tx
                    .query_row(
                        "SELECT project_id FROM work_items WHERE id=? AND goal_id=? AND kind='task'
                           AND lifecycle='open' AND plan_status='ready' AND cancel_at IS NULL",
                        [task, &goal],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                let seen = project
                    .map(|project| bots::allows(tx, &bot, &project))
                    .transpose()?;
                if seen != Some(true) {
                    return Err(StoreError::CannotRun(
                        "name open Tasks of each Goal, in projects this Bot works in",
                    ));
                }
            }
            Ok(json!({ "goal_id": goal, "title": title, "demand": demand, "tasks": tasks }))
        })
        .collect::<Result<_>>()?;
    sides.sort_by(|a, b| a["goal_id"].as_str().cmp(&b["goal_id"].as_str()));
    let pair = json!([sides[0]["goal_id"], sides[1]["goal_id"]]);
    let holds: Vec<Value> = (sides.iter())
        .flat_map(|side| side["tasks"].as_array().cloned().unwrap_or_default())
        .collect();
    let of = canonical_content_sha256(&json!([pair, holds]))?;
    let before: Option<(String, bool)> = tx
        .query_row(
            "SELECT id,status='pending' FROM gates WHERE (status='pending' AND payload_json->'$.conflict.pair'=json(?1))
               OR (status='approved' AND payload_json->>'$.conflict.of'=?2) ORDER BY status='pending' DESC LIMIT 1",
            (pair.to_string(), &of),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let id: GateId = match before {
        // One question for each pair of Goals is enough.
        Some((id, true)) => id.parse().map_err(|_| StoreError::Reconcile)?,
        Some((_, false)) => {
            return Err(StoreError::CannotRun(
                "somebody decided about exactly this before",
            ));
        }
        None => {
            let id: GateId = new_id("gat_");
            let conflict = json!({ "pair": pair, "of": of, "sides": sides, "holds": holds });
            tx.execute(
                &format!("INSERT INTO gates(id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
                 VALUES(?,?,'question','owner','Two Goals contradict each other',?,{NOW})"),
                (id.to_string(), &bot, json!({ "conflict": conflict }).to_string()),
            )?;
            id
        }
    };
    session::receipt(tx, &bot, &key, REPORT, &digest, &id)?;
    Ok(id)
}

/// Apart from what the store keeps under the same key for what the answer did.
fn answering(by: &str, answer: &Value) -> Result<(String, String)> {
    Ok((format!("card/{by}"), canonical_content_sha256(answer)?))
}

impl FeedStore for StorePool {
    async fn told(&self, by: &str, key: &str, answer: &Value) -> StoreResult<Option<Value>> {
        let ((by, digest), key) = (answering(by, answer)?, key.to_owned());
        self.queued(move |tx| {
            let told = session::prior_receipt(tx, &by, &key, ANSWER, &digest)?;
            Ok(told.map(|told| serde_json::from_str(&told)).transpose()?)
        })
        .await
    }

    async fn tell(&self, by: &str, key: &str, answer: &Value, told: &Value) -> StoreResult<()> {
        let ((by, digest), key, told) = (answering(by, answer)?, key.to_owned(), told.clone());
        self.queued(move |tx| session::receipt(tx, &by, &key, ANSWER, &digest, &told))
            .await
    }

    async fn cards(&self, device: Option<DeviceId>) -> StoreResult<Vec<FeedCard>> {
        let pool = self.clone();
        let problems = self.problems();
        let read = move |db: &Connection| {
            let mut all = storage(&problems)?;
            all.extend(cards(db)?);
            match device {
                Some(device) => authorization::may_read(db, device, all, FeedCard::target),
                None => Ok(all),
            }
        };
        blocking::unblock(move || match pool.read(read) {
            // The database says nothing any more, but why can still be said here.
            Err(StoreError::Unknown) if device.is_none() => storage(&pool.problems()),
            cards => cards,
        })
        .await
        .map_err(Into::into)
    }

    async fn answer_task(
        &self,
        device: Option<DeviceId>,
        key: &str,
        id: WorkItemId,
        change: &WorkItemChange,
        seen: &str,
    ) -> StoreResult<Vec<MutualWait>> {
        let (key, change, seen) = (key.to_owned(), change.clone(), seen.to_owned());
        let by = device.map_or("host".to_owned(), |device| device.to_string());
        let lanes = self.accounts_set().lanes;
        self.queued(move |tx| {
            graph::change(tx, (&by, device), &key, id, &change, Some(&seen), &lanes)
        })
        .await
    }

    async fn report_conflict(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        sides: &[ConflictSide; 2],
    ) -> StoreResult<GateId> {
        let (key, sides) = (key.to_owned(), sides.clone());
        self.queued(move |tx| report(tx, turn, &key, &sides)).await
    }
}
