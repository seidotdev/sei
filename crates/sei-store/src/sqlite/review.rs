//! What a model says about work that it had no part in. It counts for exactly what it looked at:
//! when a Task runs again, or a Goal gets another one, it says nothing any more.
use super::{
    Result, StoreError, StorePool, budget, evidence, feed, graph, patrols, project::NOW, race,
    results, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::WorkItemId,
    sanitize::canonical_content_sha256,
    store::{
        Choice, Left, Part, Review, ReviewStore, ReviewSubject, ReviewView, StoreResult, Verdict,
    },
};
use serde_json::{Value, json};

const MISSING: &str =
    "a model that had no part in it has to say first that it is done; `sei tasks review` asks one";
/// So many are kept of each Task.
const KEPT: usize = 20;

/// The Task `w` cannot be accepted without a review.
pub(super) const REQUIRED: &str = "coalesce(w.plan_artifact_json->>'$.review',0)=1";

struct Of {
    goal: bool,
    split: bool,
    criteria: Value,
}

fn of(db: &Connection, id: &str) -> Result<Of> {
    db.prepare_cached(
        "SELECT w.kind='goal',EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id),w.title,w.objective_md,w.done_when_md,w.verifier_json->>'$.command'
         FROM work_items w WHERE w.id=?",
    )?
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
        true => {
            "w.goal_id=?1 AND w.parent_id IS NULL AND w.execution_mode<>'wake_bot' AND w.plan_status='ready'"
        }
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
    let left = if of.goal || of.split {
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
    let required = format!("(w.kind='goal' OR {REQUIRED})");
    if super::runs::against(db, id, &[(&required, MISSING)])?.is_none() {
        return Ok(None);
    }
    Ok((!done(db, id)?).then_some(MISSING))
}

fn open(db: &Connection, goal: &str) -> Result<bool> {
    let open = "SELECT lifecycle='open' FROM work_items WHERE id=?";
    Ok(db.query_row(open, [goal], |r| r.get(0))?)
}

/// All that the Goal was for is done, and nothing new begins for it.
pub(super) fn complete_goal(tx: &Transaction<'_>, goal: &str) -> Result<()> {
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
            "WITH RECURSIVE up(id,parent_id,goal_id) AS (
               SELECT id,parent_id,goal_id FROM work_items WHERE bound_agent_id=?
               UNION SELECT w.id,w.parent_id,w.goal_id FROM work_items w JOIN up ON w.id IN (up.parent_id,up.goal_id))
             SELECT w.id FROM up JOIN work_items w ON w.id=up.id WHERE w.plan_artifact_json->'$.reviews' IS NOT NULL",
        )?
        .query_map([session], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in about {
        let mut kept = race::load(tx, &id)?;
        kept.reviews.clear();
        race::store(tx, &id, &kept)?;
    }
    Ok(())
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
               SELECT w.id FROM work_items w JOIN tree ON w.parent_id=tree.id OR w.goal_id=tree.id)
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
               SELECT w.id FROM work_items w JOIN tree ON w.parent_id=tree.id OR w.goal_id=tree.id)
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
    Ok(ReviewView {
        task_id: id.to_owned(),
        required: kept.review || of(db, id)?.goal,
        earlier: kept.reviews.len() - usize::from(current.is_some()),
        current,
    })
}

/// Whether one begins by itself, so that nobody has to do anything yet.
pub(super) fn coming(db: &Connection, id: &str) -> Result<bool> {
    Ok(due(db)?.iter().any(|due| due == id))
}

fn due(db: &Connection) -> Result<Vec<String>> {
    let waiting: Vec<String> = db
        .prepare_cached(&format!(
            "SELECT w.id FROM work_items w WHERE w.plan_artifact_json IS NOT NULL AND {REQUIRED} AND w.kind='task' AND w.lifecycle='open'
               AND w.cancel_at IS NULL AND w.held_by_member_id IS NULL AND NOT {} AND NOT {}
               AND coalesce((SELECT outcome FROM runs r WHERE r.task_id=w.id ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1),'completed')='completed'
             ORDER BY w.id",
            feed::HELD.0,
            race::IS.0
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut due = Vec::new();
    for id in waiting {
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
            view(tx, &id)
        })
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
