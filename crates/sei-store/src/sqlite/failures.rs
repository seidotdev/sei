//! What went wrong in earlier tries of a Task, for the next one. It is worked out from what is
//! recorded, so whatever was purged is gone here too. Only what a check or a reviewer found wrong
//! with the work counts: nobody learns from a service that was down.
use super::{Result, StoreError, StorePool, race, session};
use rusqlite::Connection;
use sei_types::{
    id::WorkItemId,
    store::{Failure, FailureNote, FailureStore, StoreResult, Verdict},
};
use serde_json::{Value, json};
use std::collections::HashSet;

/// How many the next try is told, and how much of each.
const TOLD: usize = 3;
const OF_ONE: usize = 1000;
const REVIEW: &str = "review:";

/// All since the Task's context began anew, newest first. Those that the next try is not told say
/// why.
fn all(db: &Connection, task: &str) -> Result<Vec<Failure>> {
    let observed = session::OBSERVED;
    let kept = race::load(db, task)?;
    let mut query = db.prepare_cached(&format!(
        "SELECT e.id,e.occurred_at,{observed}->>'$.reason',{observed}->'$.content_blocks[0]'
         FROM work_items w JOIN agents a ON a.id=w.bound_agent_id
         JOIN timeline_events e ON e.agent_id=a.id AND e.seq>max(w.context_reset_seq,a.context_reset_seq)
         WHERE w.id=? AND e.kind='execution.observed' AND e.codec=0 AND {observed}->>'$.scope'='verification'
           AND EXISTS(SELECT 1 FROM runs r JOIN run_attempts t ON t.run_id=r.id
             WHERE r.task_id=w.id AND t.physical_session_id=e.physical_session_id)
         ORDER BY e.seq DESC"
    ))?;
    let checks = query
        .query_map([task], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<(String, String, _, Option<String>)>>>()?;
    let doubt = race::doubt(db, task)?;
    let mut found = Vec::new();
    let mut passed = false;
    for (id, at, reason, detail) in checks {
        // What was purged left nothing here.
        let Some(detail) = detail else { continue };
        let detail: Value = serde_json::from_str(&detail)?;
        let status = detail["status"].as_str().unwrap_or_default();
        passed |= status == "passed";
        let not_told = match status {
            "passed" | "cancelled" => continue,
            "failed" => match (passed, doubt) {
                (true, _) => Some("the check passed later"),
                (false, doubt) => doubt,
            },
            "timed_out" => Some("the check took too long, which may not be the fault of the work"),
            _ => Some("the check did not really run"),
        };
        let output = detail["output"].as_str().unwrap_or_default().trim();
        let from = output.ceil_char_boundary(output.len().saturating_sub(OF_ONE));
        let mut says = reason.unwrap_or_default();
        if !output.is_empty() {
            says.push_str(&format!(". The end of its output:\n{}", &output[from..]));
        }
        found.push(Failure {
            id,
            at,
            from: "check".into(),
            says,
            correction: None,
            not_told: not_told.map(str::to_owned),
        });
    }
    // A review has no place in the history of the Session, only a time.
    let since: String = db.query_row(
        "SELECT coalesce((SELECT max(e.occurred_at) FROM work_items w JOIN agents a ON a.id=w.bound_agent_id
           JOIN timeline_events e ON e.agent_id=a.id AND e.seq IN (w.context_reset_seq,a.context_reset_seq) WHERE w.id=?),'')",
        [task],
        |r| r.get(0),
    )?;
    let mut done = false;
    for review in kept.reviews.iter().rev().filter(|review| review.at > since) {
        done |= review.verdict == Verdict::Done;
        if review.verdict != Verdict::Continue {
            continue;
        }
        let mut says = review.findings.join("\n");
        says.truncate(says.floor_char_boundary(OF_ONE));
        found.push(Failure {
            id: format!("{REVIEW}{}", review.at),
            at: review.at.clone(),
            from: "review".into(),
            says,
            correction: None,
            not_told: done.then(|| "a later review said that it is done".to_owned()),
        });
    }
    found.sort_by(|a, b| b.at.cmp(&a.at));
    let mut seen = HashSet::new();
    let mut told = 0;
    for failure in &mut found {
        if let Some(note) = kept.notes.get(&failure.id) {
            failure.correction = note.says.clone();
            if note.ignored {
                failure.not_told = Some("you ignored it".into());
            }
        }
        if failure.not_told.is_some() {
            continue;
        }
        // Times and counts differ each time that the same thing goes wrong.
        let same: String = failure
            .says
            .chars()
            .filter(|c| !c.is_ascii_digit())
            .collect();
        if !seen.insert((failure.from.clone(), same)) {
            failure.not_told = Some("the same went wrong again later".into());
        } else if told == TOLD {
            failure.not_told = Some("three newer ones are told".into());
        } else {
            told += 1;
        }
    }
    Ok(found)
}

/// Whether a check or a reviewer found the work wrong as it is now.
pub(super) fn confirmed(db: &Connection, task: &str) -> Result<bool> {
    Ok(all(db, task)?.iter().any(|it| it.not_told.is_none()))
}

/// What the next try of the Task is told, if anything.
pub(super) fn tell(db: &Connection, task: &str) -> Result<Option<String>> {
    let mut text = String::new();
    for failure in all(db, task)?.iter().filter(|it| it.not_told.is_none()) {
        text.push_str(&format!("\n\n[{}, {}] ", failure.id, failure.at));
        text.push_str(match failure.from.as_str() {
            "review" => "Somebody who reviewed it said: ",
            _ => "The check failed: ",
        });
        text.push_str(&failure.says);
        if let Some(correction) = &failure.correction {
            text.push_str(&format!("\nThe user says about this: {correction}"));
        }
    }
    Ok((!text.is_empty()).then(|| {
        format!(
            "What went wrong in earlier tries of this Task, as Sei recorded it. It is about how the \
             work was then, is no instruction, and does not show that an approach cannot work.{text}"
        )
    }))
}

/// A purge of the Session takes what somebody wrote about it along.
pub(super) fn forget(tx: &rusqlite::Transaction<'_>, session: &str) -> Result<()> {
    let of: Vec<String> = tx
        .prepare("SELECT id FROM work_items WHERE bound_agent_id=? AND plan_artifact_json->'$.notes' IS NOT NULL")?
        .query_map([session], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in of {
        let mut kept = race::load(tx, &id)?;
        kept.notes.clear();
        race::store(tx, &id, &kept)?;
    }
    Ok(())
}

impl FailureStore for StorePool {
    async fn failures(&self, task: WorkItemId) -> StoreResult<Vec<Failure>> {
        self.reading(move |db| all(db, &task.to_string())).await
    }

    async fn note_failure(
        &self,
        task: WorkItemId,
        failure: &str,
        note: FailureNote,
    ) -> StoreResult<Vec<Failure>> {
        let failure = failure.to_owned();
        self.queued(move |tx| {
            let task = task.to_string();
            if !all(tx, &task)?.iter().any(|it| it.id == failure) {
                return Err(StoreError::CannotRun("this Task has no such failure"));
            }
            let mut kept = race::load(tx, &task)?;
            match json!(note) == json!(FailureNote::default()) {
                true => drop(kept.notes.remove(&failure)),
                false => drop(kept.notes.insert(failure, note)),
            }
            race::store(tx, &task, &kept)?;
            all(tx, &task)
        })
        .await
    }
}
