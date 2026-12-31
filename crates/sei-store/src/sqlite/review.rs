//! What a model says about work that it had no part in. It counts for exactly what it looked at:
//! when a Task runs again, or a Goal gets another one, it says nothing any more.
use super::{
    Result, StoreError, StorePool, bots, budget, duties, estop, evidence, feed, graph, patrols,
    project::NOW, race, results, scope, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{PhysicalSessionId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{
        Choice, Gap, Left, Part, Review, ReviewStore, ReviewSubject, ReviewView, StoreResult,
        Verdict, Whole, Within,
    },
};
use serde_json::{Value, json};

const MISSING: &str =
    "a model that had no part in it has to say first that it is done; `sei tasks review` asks one";
const EARLIER: &str = "a model that had no part in it has to say first that it is done; `sei tasks review` asks one. It is from \
     when every Goal needed that: if you did not count on it, `sei tasks edit --review off` ends it";
/// So many are kept of each Task.
const KEPT: usize = 20;

/// The Task `w` cannot be accepted without a review.
pub(super) const REQUIRED: &str = "coalesce(w.plan_artifact_json->>'$.review',0)=1";

struct Of {
    goal: bool,
    /// It is what its parts are.
    split: bool,
    criteria: Value,
}

fn of(db: &Connection, id: &str) -> Result<Of> {
    db.prepare_cached(
&format!(
        "SELECT w.kind='goal',{} OR {},w.title,w.objective_md,w.done_when_md,w.verifier_json->>'$.command'
         FROM work_items w WHERE w.id=?",
        graph::SPLIT,
        graph::groups()
    ))?
    .query_row([id], |r| {
        let text = |i: usize| r.get::<_, Option<String>>(i);
        Ok(Of { goal: r.get(0)?, split: r.get(1)?, criteria: json!([text(2)?, text(3)?, text(4)?, text(5)?]) })
    })
    .optional()?
    .ok_or(StoreError::CannotRun("no such Task or Goal"))
}

/// The Tasks that it consists of, with how each stands and its last run.
pub(super) fn parts(
    db: &Connection,
    id: &str,
    goal: bool,
) -> Result<Vec<(String, String, Option<String>)>> {
    let which = match goal {
        // A draft is only a suggestion.
        true => "w.parent_id=?1 AND w.plan_status='ready'",
        false => "w.parent_id=?1",
    };
    let mut query = db.prepare(&format!(
        "SELECT w.id,w.lifecycle,(SELECT r.id FROM runs r WHERE r.task_id=w.id ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1)
         FROM work_items w WHERE {which} ORDER BY w.id"
    ))?;
    let parts = query.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(parts.collect::<rusqlite::Result<_>>()?)
}

/// Stands for all that a review is about.
fn version(db: &Connection, id: &str) -> Result<String> {
    let of = of(db, id)?;
    if race::is(db, id)? {
        return Err(StoreError::CannotRun(
            "this is a race; review one of its candidates",
        ));
    }
    let left = if of.split {
        let parts = parts(db, id, of.goal)?;
        if (parts.iter()).any(|(_, state, _)| !matches!(state.as_str(), "completed" | "archived")) {
            return Err(StoreError::CannotRun("one of its Tasks is still open"));
        }
        if !parts.iter().any(|(_, state, _)| state == "completed") {
            return Err(StoreError::CannotRun("none of its Tasks was completed"));
        }
        json!(parts)
    } else {
        let row = race::row(db, id)?;
        match (&row.run, &row.outcome) {
            (None, _) => return Err(StoreError::CannotRun("it has not run yet")),
            (_, None) => return Err(StoreError::CannotRun("a run of it is under way")),
            _ if row.busy => return Err(StoreError::CannotRun("a turn of it is under way")),
            _ => {}
        }
        let Some((snapshot, _)) = &row.snapshot else {
            return Err(StoreError::CannotRun(
                "there is no snapshot of what it left",
            ));
        };
        json!([row.run, row.outcome, snapshot])
    };
    let gone: Vec<String> = (results::gone(db, id)?.into_iter())
        .map(|(of, _)| of)
        .collect();
    // Without any, it is what it always was, so that no review is asked for twice.
    let about = match gone.is_empty() {
        true => json!([of.criteria, left]),
        false => json!([of.criteria, left, gone]),
    };
    Ok(canonical_content_sha256(&about)?)
}

/// The last review of exactly what there is now.
pub(super) fn current(db: &Connection, id: &str) -> Result<Option<Review>> {
    let reviews = race::load(db, id)?.reviews;
    if reviews.is_empty() {
        return Ok(None);
    }
    match version(db, id) {
        Ok(version) => Ok(reviews.into_iter().rfind(|one| one.version == version)),
        Err(StoreError::CannotRun(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether one says that it is done, just as it is now.
pub(super) fn done(db: &Connection, id: &str) -> Result<bool> {
    Ok(current(db, id)?.is_some_and(|review| review.verdict == Verdict::Done))
}

/// Why it cannot be accepted yet, if that is for want of a review.
pub(super) fn missing(db: &Connection, id: &str) -> Result<Option<&'static str>> {
    let kept = race::load(db, id)?;
    if !kept.review || done(db, id)? {
        return Ok(None);
    }
    Ok(Some(match kept.review_from {
        Some(_) => EARLIER,
        None => MISSING,
    }))
}

/// Whether the last review of what there is now found it wanting, also if nobody had to have one.
pub(super) fn against(db: &Connection, id: &str) -> Result<bool> {
    Ok(current(db, id)?.is_some_and(|review| review.verdict != Verdict::Done))
}

/// The Bot that leads it and can look at it as a whole.
fn lead(db: &Connection, id: &str) -> Result<Option<String>> {
    Ok(db
        .prepare_cached(
            "SELECT a.id FROM work_items w JOIN agents a ON a.id=w.owner_agent_id WHERE w.id=? AND w.origin_role='owner'
               AND a.deleted_at IS NULL AND a.model_config_json<>'{}'",
        )?
        .query_row([id], |r| r.get(0))
        .optional()?)
}

/// What the one that leads it now found about exactly what there is now, while all that it named to
/// show that still does.
fn whole(db: &Connection, id: &str) -> Result<Option<Whole>> {
    let Some(whole) = race::load(db, id)?.whole else {
        return Ok(None);
    };
    let same = match version(db, id) {
        Ok(version) => version == whole.version,
        Err(StoreError::CannotRun(_)) => false,
        Err(e) => return Err(e),
    };
    let still =
        same && lead(db, id)?.as_ref() == Some(&whole.by) && show(db, id, &whole.shown_by, None)?;
    Ok(still.then_some(whole))
}

/// Whether each of these is a part of `id` that is done and passed its own check, or the newest
/// version of a result of one that nothing speaks against. `by`: only of those that this Bot gets
/// anything of in such a context now, so that it learns nothing of the others.
fn show(db: &Connection, id: &str, named: &[String], by: Option<(&str, &Within)>) -> Result<bool> {
    if named.is_empty() {
        return Ok(true);
    }
    let done: Vec<String> = db
        .prepare_cached(
            "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION
               SELECT w.id FROM work_items w JOIN tree ON w.parent_id=tree.id)
             SELECT w.id FROM tree JOIN work_items w ON w.id=tree.id WHERE w.id<>?1 AND w.lifecycle='completed'",
        )?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut left: Vec<&String> = named.iter().collect();
    for task in done {
        if let Some((bot, within)) = by
            && !scope::sees_work(db, bot, within, &task)?
        {
            continue;
        }
        let its = results::sound(db, &task)?;
        let passed = left.contains(&&task)
            && evidence::of(db, &task)?.is_some_and(|shown| shown.check == evidence::Check::Passed);
        left.retain(|one| !its.contains(one) && !(passed && **one == task));
    }
    Ok(left.is_empty())
}

/// Keep what whoever leads it found about all of it together.
fn check_whole(tx: &Transaction<'_>, turn: &str, id: &str, found: Whole) -> Result<ReviewView> {
    let by = leads(tx, turn, id)?;
    let within = scope::read(scope::of_turn(tx, turn)?.as_deref())?;
    let of = of(tx, id)?;
    if !of.split {
        return Err(StoreError::CannotRun(
            "it has no parts; its own check and what it reports show how it is",
        ));
    }
    let now = version(tx, id)?;
    if found.version.len() < 12 || !now.starts_with(&found.version) {
        return Err(StoreError::CannotRun(
            "it changed since you looked; read sei_board again, and give the `version` that `review` has there now",
        ));
    }
    match found.done {
        true if !found.missing.is_empty() => {
            return Err(StoreError::CannotRun(
                "it is not done while something is missing",
            ));
        }
        true if found.shown_by.is_empty() => {
            return Err(StoreError::CannotRun(
                "name in `shown_by` what shows that it is done",
            ));
        }
        false if found.missing.is_empty() => {
            return Err(StoreError::CannotRun(
                "say in `missing` what is missing, or what nothing shows",
            ));
        }
        _ => {}
    }
    if !show(tx, id, &found.shown_by, Some((&by, &within)))? {
        return Err(StoreError::CannotRun(
            "name in `shown_by` only the newest versions of results that nobody doubts, and the IDs of Tasks whose own check \
             passed, all from parts of this that are done",
        ));
    }
    let mut kept = race::load(tx, id)?;
    kept.whole = Some(Whole {
        version: now,
        duties: duties::read_about(tx, &by, turn, id)?,
        by: by.clone(),
        turn: turn.into(),
        at: tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?,
        ..found
    });
    race::store(tx, id, &kept)?;
    graph::settle(tx, id)?;
    told(tx, &by, &within, id)
}

/// Whether its lead still has to say what all of it is together.
pub(super) fn awaited(db: &Connection, id: &str) -> Result<bool> {
    Ok(lead(db, id)?.is_some() && whole(db, id)?.is_none())
}

/// If that was the last part that was open, its lead looks at the whole of it, unless it is told of
/// this part anyway.
pub(super) fn over(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let open = tx
        .prepare_cached(
            "SELECT 1 FROM work_items WHERE id=? AND lifecycle='open' AND plan_status='ready' AND cancel_at IS NULL
               AND held_by_member_id IS NULL",
        )?
        .exists([id])?;
    if !open || race::is(tx, id)? || race::load(tx, id)?.ongoing {
        return Ok(());
    }
    match version(tx, id) {
        Ok(_) => {}
        Err(StoreError::CannotRun(_)) => return Ok(()),
        Err(e) => return Err(e),
    }
    match lead(tx, id)? {
        Some(lead) if awaited(tx, id)? && !duties::with_lead(tx, id)? => {
            duties::over(tx, id, &lead)
        }
        _ => Ok(()),
    }
}

/// What does not show that its parts together are what was wanted, although all of them are over.
pub(super) fn gaps(db: &Connection, id: &str, goal: bool) -> Result<Vec<Gap>> {
    let mut gaps = Vec::new();
    let mut query = db.prepare_cached(&format!(
        "SELECT c.title,c.lifecycle='archived',{},c.work_refs_json->'$.unchecked' IS NOT NULL AND c.work_refs_json->>'$.unchecked.run' IS
           (SELECT r.id FROM runs r WHERE r.task_id=c.id ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1)
         FROM work_items c WHERE c.id=? AND c.plan_status<>'rejected'",
        results::rejected("c")
    ))?;
    for (part, ..) in parts(db, id, goal)? {
        let found = query
            .query_row([&part], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        let Some((title, cancelled, rejected, unchecked)) = found else {
            continue;
        };
        let title: String = title;
        for (is, why) in [
            (cancelled, "was cancelled"),
            (rejected, "handed in what was rejected later"),
            (unchecked, "was accepted although its check did not pass"),
        ] {
            if is {
                gaps.push(Gap {
                    task_id: Some(part.clone()),
                    title: Some(title.clone()),
                    why: why.into(),
                });
            }
        }
    }
    if lead(db, id)?.is_some() {
        let why = match whole(db, id)? {
            Some(whole) if whole.done => None,
            Some(whole) => Some(format!("{LEAD_FOUND}{}", whole.missing.join("; "))),
            None => Some(
                "its lead did not say yet whether all of it together is what was wanted".into(),
            ),
        };
        gaps.extend(why.map(|why| Gap {
            task_id: None,
            title: None,
            why,
        }));
    }
    if goal && graph::unchecked(db, id)? {
        gaps.push(Gap {
            task_id: None,
            title: None,
            why: "its own check never ran on all of it together".into(),
        });
    }
    if against(db, id)? {
        gaps.push(Gap {
            task_id: None,
            title: None,
            why: "a model that had no part in it did not find that all is done".into(),
        });
    }
    Ok(gaps)
}

/// Stands for all that somebody saw who accepts a Goal as it is.
pub(super) fn seen(db: &Connection, goal: &str) -> Result<String> {
    Ok(canonical_content_sha256(&json!([
        version(db, goal)?,
        gaps(db, goal, true)?
    ]))?)
}

fn open(db: &Connection, goal: &str) -> Result<bool> {
    let open = "SELECT lifecycle='open' FROM work_items WHERE id=?";
    Ok(db.query_row(open, [goal], |r| r.get(0))?)
}

/// All that the Goal was for is done, and nothing new begins for it. `accepts`: they saw what is missing.
pub(super) fn complete_goal(tx: &Transaction<'_>, goal: &str, accepts: bool) -> Result<()> {
    let closed = [(
        "w.lifecycle NOT IN ('open','completing')",
        "the Goal is closed",
    )];
    if let Some(why) = super::runs::against(tx, goal, &closed)? {
        return Err(StoreError::CannotRun(why));
    }
    if open(tx, goal)? && race::load(tx, goal)?.ongoing {
        return Err(StoreError::CannotRun(
            "this Goal goes on until you end it: `sei tasks end`, or give it an end with `sei tasks edit --ongoing off`",
        ));
    }
    version(tx, goal)?;
    if let Some(why) = missing(tx, goal)? {
        return Err(StoreError::CannotRun(why));
    }
    let gaps = gaps(tx, goal, true)?;
    if !gaps.is_empty() {
        if !accepts {
            let all: Vec<_> = gaps.iter().map(ToString::to_string).collect();
            let seen = seen(tx, goal)?;
            return Err(StoreError::Refused(format!(
                "not all that this Goal was for is shown to be done: {}. Have that done, or accept it as it is with `sei tasks complete {goal} --seen {}`",
                all.join("; "),
                &seen[..12]
            )));
        }
        // It is on record that a person let it pass, and with what.
        let of: Vec<_> = (gaps.iter())
            .map(|gap| json!({ "task": gap.task_id, "why": gap.why }))
            .collect();
        tx.execute(
            &format!("UPDATE work_items SET work_refs_json=json_set(coalesce(work_refs_json,'{{}}'),'$.gaps',json_object('at',{NOW},'all',json(?2))) WHERE id=?1"),
            (goal, json!(of).to_string()),
        )?;
    }
    if open(tx, goal)? {
        patrols::end(tx, goal)?;
    }
    graph::close(tx, goal, "lifecycle='completed'")
}

pub(super) fn require(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let mut kept = race::load(tx, id)?;
    kept.review = true;
    race::store(tx, id, &kept)
}

/// A review tells about the work of the Session, and one of what that was a part of may as well.
pub(super) fn forget(tx: &Transaction<'_>, session: &str) -> Result<()> {
    let about: Vec<String> = tx
        .prepare(
            "WITH RECURSIVE up(id,parent_id) AS (
               SELECT id,parent_id FROM work_items WHERE bound_agent_id=?
               UNION SELECT w.id,w.parent_id FROM work_items w JOIN up ON w.id=up.parent_id)
             SELECT w.id FROM up JOIN work_items w ON w.id=up.id
             WHERE w.plan_artifact_json->'$.reviews' IS NOT NULL OR w.plan_artifact_json->'$.whole' IS NOT NULL",
        )?
        .query_map([session], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in about {
        let mut kept = race::load(tx, &id)?;
        kept.reviews.clear();
        kept.whole = None;
        race::store(tx, &id, &kept)?;
    }
    Ok(())
}

/// What the Bot found about work of its own goes with what it said, all of it or in one `turn`.
pub(super) fn unsay(tx: &Transaction<'_>, bot: &str, turn: Option<&str>) -> Result<()> {
    tx.execute(
        "UPDATE work_items SET plan_artifact_json=json_remove(plan_artifact_json,'$.whole')
         WHERE plan_artifact_json->>'$.whole.by'=?1 AND (?2 IS NULL OR plan_artifact_json->>'$.whole.turn'=?2)",
        (bot, turn),
    )?;
    Ok(())
}

/// The Bot whose turn this is, if the work is open, and it leads it and may see it here.
fn leads(tx: &Transaction<'_>, turn: &str, id: &str) -> Result<String> {
    let bot = bots::speaking(tx, turn)?;
    let its = tx
        .prepare_cached(
            "SELECT project_id FROM work_items WHERE id=? AND owner_agent_id=? AND origin_role='owner' AND execution_mode<>'wake_bot'
               AND plan_status='ready' AND lifecycle='open' AND cancel_at IS NULL AND held_by_member_id IS NULL",
        )?
        .query_row((id, &bot), |r| r.get::<_, Option<String>>(0))
        .optional()?;
    let within = scope::of_turn(tx, turn)?;
    let may = match its {
        Some(Some(project)) => {
            bots::allows(tx, &bot, &project)? && scope::shows(tx, within.as_deref(), id)?
        }
        _ => false,
    };
    if !may {
        return Err(StoreError::CannotRun(
            "no open work that you lead here has this ID",
        ));
    }
    Ok(bot)
}

/// Whoever leads it wants somebody else to look at what there is now. Nobody looks twice at the same.
fn ask(tx: &Transaction<'_>, turn: &str, id: &str) -> Result<ReviewView> {
    estop::refuse_new(tx, None)?;
    let bot = leads(tx, turn, id)?;
    let within = scope::read(scope::of_turn(tx, turn)?.as_deref())?;
    let version = version(tx, id)?;
    if let Some(why) = budget::used_up(tx, id)? {
        return Err(StoreError::OverBudget(why));
    }
    if current(tx, id)?.is_none() {
        let mut kept = race::load(tx, id)?;
        kept.wanted = Some(version);
        race::store(tx, id, &kept)?;
    }
    told(tx, &bot, &within, id)
}

/// What the last run of the Task said at its end, or its parts did.
fn report(db: &Connection, id: &str) -> Result<Option<String>> {
    let own: Option<Option<String>> = db
        .prepare_cached(
            "SELECT (SELECT e.payload_json->>'$.text' FROM timeline_events e
                WHERE e.physical_session_id=t.physical_session_id AND e.seq>w.context_reset_seq
                  AND e.kind='message.assistant' AND e.codec=0 AND e.subagent_key IS NULL ORDER BY e.seq DESC LIMIT 1)
             FROM work_items w JOIN runs r ON r.id=(SELECT id FROM runs WHERE task_id=w.id
                AND outcome IS NOT NULL ORDER BY admitted_at DESC,id DESC LIMIT 1)
             JOIN run_attempts t ON t.run_id=r.id AND t.attempt_no=r.attempt_no WHERE w.id=?",
        )?
        .query_row([id], |r| r.get(0))
        .optional()?;
    if let Some(own) = own.flatten() {
        return Ok(Some(own));
    }
    let mut all = Vec::new();
    for (part, state, _) in parts(db, id, false)? {
        if state == "completed" {
            all.extend(report(db, &part)?);
        }
    }
    Ok((!all.is_empty()).then(|| all.join("\n\n")))
}

/// How the Task's own check ended the last time that it ran after a turn.
fn last_check(db: &Connection, id: &str) -> Result<Option<Value>> {
    let observed = session::OBSERVED;
    let found: Option<(String, String)> = db
        .prepare_cached(&format!(
            "SELECT {observed}->>'$.reason',{observed}->'$.content_blocks[0]' FROM work_items w JOIN timeline_events e ON e.agent_id=w.bound_agent_id
             WHERE w.id=? AND e.seq>w.context_reset_seq AND e.kind='execution.observed' AND e.codec=0
               AND {observed}->>'$.scope'='verification'
               AND EXISTS(SELECT 1 FROM runs r JOIN run_attempts t ON t.run_id=r.id
                 WHERE r.task_id=w.id AND t.physical_session_id=e.physical_session_id) ORDER BY e.seq DESC LIMIT 1"
        ))?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((reason, detail)) = found else {
        return Ok(None);
    };
    let mut detail: Value = serde_json::from_str(&detail)?;
    detail["reason"] = json!(reason);
    Ok(Some(detail))
}

fn part(db: &Connection, id: &str) -> Result<(Part, Option<String>)> {
    let (mut part, objective) = db.query_row(
        "SELECT title,done_when_md,lifecycle,verifier_json->>'$.command',objective_md FROM work_items WHERE id=?",
        [id],
        |r| {
            let part = Part {
                task_id: id.to_owned(),
                title: r.get(0)?,
                done_when: r.get(1)?,
                state: r.get(2)?,
                check: r.get(3)?,
                last_check: None,
                report: None,
            };
            Ok((part, r.get(4)?))
        },
    )?;
    part.last_check = last_check(db, id)?;
    part.report = report(db, id)?;
    Ok((part, objective))
}

fn subject(db: &Connection, id: &str) -> Result<ReviewSubject> {
    let version = version(db, id)?;
    if let Some(why) = budget::used_up(db, id)? {
        return Err(StoreError::OverBudget(why));
    }
    let of = of(db, id)?;
    let bad = || StoreError::Reconcile;
    let (project, root, about): (String, String, String) = db.query_row(
        "SELECT w.project_id,h.root_path,coalesce(w.bound_agent_id,w.owner_agent_id) FROM work_items w
         JOIN project_hosts h ON h.project_id=w.project_id WHERE w.id=?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut all = Vec::new();
    if of.goal || of.split {
        for (task, ..) in parts(db, id, of.goal)? {
            all.push(part(db, &task)?.0);
        }
    }
    let ran: Vec<(String, String)> = db
        .prepare(
            "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION
               SELECT w.id FROM work_items w JOIN tree ON w.parent_id=tree.id)
             SELECT w.id,w.title FROM tree JOIN work_items w ON w.id=tree.id
             WHERE (w.id=?1 OR w.lifecycle='completed') AND w.execution_mode<>'wake_bot'
               AND EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id) ORDER BY w.id",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut left = Vec::new();
    for (task, title) in ran {
        let row = race::row(db, &task)?;
        if let (Some(place), Some(by), Some((snapshot, _))) =
            (row.workspace, row.session, row.snapshot)
        {
            left.push(Left {
                title,
                workspace: place.parse().map_err(|_| bad())?,
                session: by.parse().map_err(|_| bad())?,
                snapshot: snapshot.parse().map_err(|_| bad())?,
            });
        }
    }
    let authors = db
        .prepare(
            "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION
               SELECT w.id FROM work_items w JOIN tree ON w.parent_id=tree.id)
             SELECT DISTINCT p.provider,p.model FROM tree JOIN work_items w ON w.id=tree.id
             JOIN physical_sessions p ON p.agent_id=w.bound_agent_id ORDER BY 1,2",
        )?
        .query_map([id], |r| {
            Ok(Choice {
                provider: r.get(0)?,
                model: r.get(1)?,
                effort: None,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let known = db
        .prepare(
            "SELECT DISTINCT p.provider FROM physical_sessions p JOIN agents a ON a.id=p.agent_id WHERE a.project_id=? ORDER BY 1",
        )?
        .query_map([&project], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (this, objective) = part(db, id)?;
    Ok(ReviewSubject {
        version,
        project: (project.parse().map_err(|_| bad())?, root),
        about: about.parse().map_err(|_| bad())?,
        this,
        objective,
        parts: all,
        authors,
        known,
        left,
        race: race::found(db, id)?,
    })
}

fn view(db: &Connection, id: &str) -> Result<ReviewView> {
    let kept = race::load(db, id)?;
    let current = current(db, id)?;
    let of = of(db, id)?;
    // Until all of it is over there is nothing to look at.
    let over = (of.goal || of.split) && version(db, id).is_ok();
    Ok(ReviewView {
        task_id: id.to_owned(),
        required: kept.review,
        required_from: kept.review_from,
        gaps: match over {
            true => gaps(db, id, of.goal)?,
            false => Vec::new(),
        },
        seen: match over && of.goal {
            true => Some(seen(db, id)?),
            false => None,
        },
        over,
        version: match over {
            true => Some(version(db, id)?),
            false => None,
        },
        whole: match over {
            true => whole(db, id)?,
            false => None,
        },
        earlier: kept.reviews.len() - usize::from(current.is_some()),
        current,
    })
}

/// What there is to say about the reviews of open work that the Bot leads, and about its Goals of which
/// all is over. A context of `within` gets no more than that holds.
pub(super) fn led(
    db: &Connection,
    bot: &str,
    within: &Within,
) -> Result<Vec<(String, ReviewView)>> {
    let all: Vec<String> = db
        .prepare_cached(&format!(
            "SELECT w.id FROM work_items w WHERE w.owner_agent_id=? AND w.origin_role='owner' AND w.lifecycle='open' AND w.plan_status='ready'
               AND w.execution_mode<>'wake_bot' AND (w.kind='goal' OR {REQUIRED} OR w.plan_artifact_json->'$.reviews' IS NOT NULL)"
        ))?
        .query_map([bot], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut led = Vec::new();
    for id in all {
        let view = told(db, bot, within, &id)?;
        if view.required || view.current.is_some() || view.over {
            led.push((id, view));
        }
    }
    Ok(led)
}

/// What the Bot that leads it is told, in a context of `within`. Only a person gets the whole [`view`].
fn told(db: &Connection, bot: &str, within: &Within, id: &str) -> Result<ReviewView> {
    let mut view = view(db, id)?;
    let mut all = true;
    for project in scope::of_parts(db, id)? {
        all &= scope::sees(db, bot, within, &project)? == Some(true);
    }
    if !all {
        limit(db, bot, within, &mut view)?;
    }
    Ok(view)
}

/// Take out what is about a project that the Bot gets nothing of, and all words of somebody who saw every
/// part, as these can quote what the Bot does not read.
fn limit(db: &Connection, bot: &str, within: &Within, view: &mut ReviewView) -> Result<()> {
    let mut gaps = Vec::new();
    for mut gap in std::mem::take(&mut view.gaps) {
        if let Some(task) = &gap.task_id {
            if !scope::sees_work(db, bot, within, task)? {
                continue;
            }
        } else if gap.why.starts_with(LEAD_FOUND) {
            gap.why = "its lead found that something is missing".into();
        }
        gaps.push(gap);
    }
    view.gaps = gaps;
    view.whole = None;
    if let Some(review) = &mut view.current
        && !review.findings.is_empty()
    {
        review.findings = vec![
            "what it found is shown to the user only, as it can quote what you do not read".into(),
        ];
    }
    Ok(())
}

const LEAD_FOUND: &str = "its lead found: ";

/// Whether one begins by itself, so that nobody has to do anything yet.
pub(super) fn coming(db: &Connection, id: &str) -> Result<bool> {
    Ok(due(db)?.iter().any(|due| due == id))
}

fn due(db: &Connection) -> Result<Vec<String>> {
    let waiting: Vec<String> = db
        .prepare_cached(&format!(
            "SELECT w.id FROM work_items w WHERE w.plan_artifact_json IS NOT NULL AND {REQUIRED} AND NOT {} AND w.lifecycle='open'
               AND w.cancel_at IS NULL AND w.held_by_member_id IS NULL AND NOT {} AND NOT {}
               AND coalesce((SELECT outcome FROM runs r WHERE r.task_id=w.id ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1),'completed')='completed'
             ORDER BY w.id",
            graph::groups(),
            feed::HELD.0,
            race::IS.0
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut due = Vec::new();
    let wanted: Vec<String> = db
        .prepare_cached(&format!(
            "SELECT w.id FROM work_items w WHERE w.plan_artifact_json->>'$.wanted' IS NOT NULL AND w.lifecycle='open'
               AND w.cancel_at IS NULL AND w.held_by_member_id IS NULL AND NOT {} ORDER BY w.id",
            feed::HELD.0
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in wanted {
        let wanted = race::load(db, &id)?.wanted;
        // Something happened since, so its lead looks again first.
        if version(db, &id).ok() == wanted
            && current(db, &id)?.is_none()
            && budget::used_up(db, &id)?.is_none()
        {
            due.push(id);
        }
    }
    for id in waiting {
        if due.contains(&id) {
            continue;
        }
        let ready = match race::of(db, &id)? {
            // Nobody pays for a review of one that is not gone on with.
            Some(race) => race::ahead(db, &race)?.as_deref() == Some(id.as_str()),
            // Nor of one that has to run again for its new check.
            None => {
                graph::undeliverable(db, &id)? == Some(MISSING)
                    && evidence::of(db, &id)?.is_none_or(|shown| shown.checked())
            }
        };
        if ready
            && version(db, &id).is_ok()
            && current(db, &id)?.is_none()
            && budget::used_up(db, &id)?.is_none()
        {
            due.push(id);
        }
    }
    Ok(due)
}

impl ReviewStore for StorePool {
    async fn review_subject(&self, id: WorkItemId) -> StoreResult<ReviewSubject> {
        self.reading(move |db| subject(db, &id.to_string())).await
    }

    async fn review(&self, id: WorkItemId) -> StoreResult<ReviewView> {
        self.reading(move |db| view(db, &id.to_string())).await
    }

    async fn reviewed(&self, id: WorkItemId, review: &Review) -> StoreResult<ReviewView> {
        let mut review = review.clone();
        self.queued(move |tx| {
            let id = id.to_string();
            let mut kept = race::load(tx, &id)?;
            let wanted = kept.wanted.take_if(|wanted| *wanted == review.version);
            review.at = tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?;
            kept.reviews.push(review);
            let more = kept.reviews.len().saturating_sub(KEPT);
            kept.reviews.drain(..more);
            race::store(tx, &id, &kept)?;
            if !of(tx, &id)?.goal {
                graph::settle(tx, &id)?;
            }
            if let Some(race) = race::of(tx, &id)? {
                race::decide(tx, &race)?;
            }
            if wanted.is_some() {
                duties::reviewed(tx, &id)?;
            }
            view(tx, &id)
        })
        .await
    }

    async fn ask_review(&self, turn: PhysicalSessionId, id: WorkItemId) -> StoreResult<ReviewView> {
        self.queued(move |tx| ask(tx, &turn.to_string(), &id.to_string()))
            .await
    }

    async fn check_whole(
        &self,
        turn: PhysicalSessionId,
        id: WorkItemId,
        found: &Whole,
    ) -> StoreResult<ReviewView> {
        let found = found.clone();
        self.queued(move |tx| check_whole(tx, &turn.to_string(), &id.to_string(), found))
            .await
    }

    async fn reviews_due(&self) -> StoreResult<Vec<WorkItemId>> {
        self.reading(|db| {
            let due = due(db)?;
            let ids = due.iter().map(|id| id.parse());
            ids.collect::<std::result::Result<_, _>>()
                .map_err(|_| StoreError::Reconcile)
        })
        .await
    }
}
