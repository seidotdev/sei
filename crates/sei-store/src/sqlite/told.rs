//! What the conversation that asked for some work hears of how it ended. Its Bot tells that when the
//! work comes back to it. Where no Bot will, Sei says it in a line of its own, which no model reads.
//! Such a line names work and results by their IDs only, so erasing one leaves no copy here.
use super::{Result, StoreError, StorePool, feed, origins, project::NOW, purge};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::AgentId,
    store::{Outcome, OutcomeStore, Still, StoreResult},
};
use serde_json::Value;
use std::time::Duration;

/// What ends within this time is told in one line.
// shortcut: a guess; measure how close together such ends are in real use before it is changed.
const TOGETHER: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now','+30 seconds')";

/// No Bot is about to tell what `t` is about.
const OURS: &str = "t.told_at IS NULL AND (t.what='wrong' OR NOT EXISTS(SELECT 1 FROM coordination_duties d
    WHERE d.lead_agent_id=t.agent_id AND (d.work_item_id=t.work_item_id OR d.trigger_item_id=t.work_item_id
        OR EXISTS(SELECT 1 FROM json_each(d.members_json) WHERE value=t.work_item_id))
      AND ((d.duty_kind='batch_fanin' AND d.status='watching_batch') OR (d.status='awaiting_fulfillment'
        AND (d.duty_kind IN ('batch_fanin','exception') OR d.origin_kind IN ('owner','device'))))))";

/// The newest report of the Task `w`.
const REPORT: &str = "(SELECT x.value FROM json_each(w.artifacts_json) x WHERE x.value->>'$.kind'='report' ORDER BY x.key DESC LIMIT 1)";

fn soon(agent: &str) -> String {
    format!(
        "coalesce((SELECT min(p.due_at) FROM told_results p WHERE p.agent_id={agent} AND p.told_at IS NULL AND p.due_at>{NOW}),{TOGETHER})"
    )
}

/// The work is done. The conversation in which it was asked for is told of it.
pub(super) fn done(tx: &Transaction<'_>, item: &str) -> Result<()> {
    let from = (origins::of(tx, item)?.into_iter())
        .find(|one| one.began && one.kind == "message" && !one.erased)
        .and_then(|one| one.session_id);
    let Some(from) = from else { return Ok(()) };
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO told_results(work_item_id,agent_id,what,result,due_at)
             SELECT w.id,a.id,'done',{REPORT}->>'$.artifact_id'||'@'||({REPORT}->>'$.version'),{}
             FROM work_items w,agents a WHERE w.id=? AND a.id=? AND a.kind='bot' AND a.deleted_at IS NULL",
            soon("a.id")
        ),
        (item, from.agent().to_string()),
    )?;
    Ok(())
}

/// The Bot said in the message `by` what came of the duty, and with it of all the work in there that
/// is done.
pub(super) fn by_bot(tx: &Transaction<'_>, duty: &str, by: &str) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO told_results(work_item_id,agent_id,what,result,due_at,told_at,event_id)
             SELECT w.id,d.lead_agent_id,'done',{REPORT}->>'$.artifact_id'||'@'||({REPORT}->>'$.version'),{NOW},{NOW},?2
             FROM coordination_duties d JOIN work_items w ON w.lifecycle='completed' AND (w.id IN (d.work_item_id,d.trigger_item_id)
               OR EXISTS(SELECT 1 FROM json_each(d.members_json) WHERE value=w.id))
             WHERE d.id=?1 AND d.duty_kind<>'patrol'
             ON CONFLICT(agent_id,work_item_id,what) DO UPDATE SET told_at=excluded.told_at,event_id=excluded.event_id WHERE told_at IS NULL"
        ),
        (duty, by),
    )?;
    Ok(())
}

/// Somebody rejected this version. Who was told of it, or of work that was made from it, hears that
/// once. Nobody is reminded of what they had erased.
pub(super) fn wrong(tx: &Transaction<'_>, result: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM told_results WHERE told_at IS NULL AND what='done' AND result=?",
        [result],
    )?;
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO told_results(work_item_id,agent_id,what,result,because,due_at)
             SELECT t.work_item_id,t.agent_id,'wrong',t.result,?1,{} FROM told_results t
             WHERE t.what='done' AND t.told_at IS NOT NULL
               AND (t.result=?1 OR t.work_item_id IN (SELECT i.work_item_id FROM work_inputs i WHERE i.artifact_id||'@'||i.version=?1))
               AND EXISTS(SELECT 1 FROM timeline_events e WHERE e.id=t.event_id AND e.codec<>254)",
            soon("t.agent_id")
        ),
        [result],
    )?;
    Ok(())
}

/// They looked again, and it holds after all.
pub(super) fn right(tx: &Transaction<'_>, result: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM told_results WHERE told_at IS NULL AND what='wrong' AND because=?",
        [result],
    )?;
    Ok(())
}

/// Say what is due, one line for each conversation, and when the next is.
fn say(tx: &Transaction<'_>) -> Result<Option<Duration>> {
    type Row = (i64, String, String, String, Option<String>, Option<String>);
    let rows: Vec<Row> = tx
        .prepare_cached(&format!(
            "SELECT t.id,t.agent_id,t.work_item_id,t.what,t.result,t.because FROM told_results t
             WHERE {OURS} AND t.due_at<={NOW} ORDER BY t.agent_id,t.id LIMIT 200"
        ))?
        .query_map([], |r| {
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
    for told in rows.chunk_by(|one, next| one.1 == next.1) {
        let agent: AgentId = told[0].1.parse().map_err(|_| StoreError::Reconcile)?;
        let named = |what: &str| {
            let named = told.iter().filter(|one| one.3 == what);
            let named = named.map(|(_, _, work, _, result, because)| match (result, because) {
                (Some(result), None) => format!("{work} ({result})"),
                (Some(result), Some(why)) if result == why => {
                    format!("{work} ({why} was rejected)")
                }
                (_, Some(why)) => format!("{work} (it was made from {why}, which was rejected)"),
                (None, None) => work.clone(),
            });
            named.collect::<Vec<_>>().join(", ")
        };
        let mut said = Vec::new();
        for (what, text) in [
            ("done", "Done, of what you asked for here"),
            ("wrong", "Said here before, and it does not hold any more"),
        ] {
            let named = named(what);
            if !named.is_empty() {
                said.push(format!("{text}: {named}."));
            }
        }
        if told.iter().any(|one| one.3 == "wrong") {
            said.push("Nothing was started again or taken back because of it.".into());
        }
        let event = purge::leave(tx, &agent, &said.join(" "))?;
        for (id, ..) in told {
            tx.execute(
                &format!("UPDATE told_results SET told_at={NOW},event_id=? WHERE id=?"),
                (&event, id),
            )?;
        }
    }
    let next: Option<f64> = tx.query_row(
        &format!("SELECT (julianday(min(t.due_at))-julianday('now'))*86400 FROM told_results t WHERE {OURS}"),
        [],
        |r| r.get(0),
    )?;
    Ok(next.map(|seconds| Duration::from_secs_f64(seconds.max(0.0)) + Duration::from_millis(5)))
}

/// All work that goes back to what was said in this conversation, as it is now.
fn outcomes(db: &Connection, session: &str) -> Result<Vec<Outcome>> {
    let mut query = db.prepare(&format!(
        "WITH RECURSIVE down(event,id) AS (SELECT ref,work_item_id FROM work_origins WHERE kind='message' AND agent_id=?1
           UNION SELECT down.event,o.work_item_id FROM down JOIN work_origins o ON o.kind='work' AND o.began=1 AND o.ref=down.id)
         SELECT down.event,EXISTS(SELECT 1 FROM timeline_events e WHERE e.id=down.event AND e.codec=254),w.id,w.title,w.project_id,
           CASE WHEN w.lifecycle='completed' THEN 'done' WHEN w.lifecycle='archived' OR w.plan_status='rejected' THEN 'cancelled'
             WHEN w.plan_status='draft' THEN 'suggested'
             ELSE coalesce((SELECT CASE WHEN r.outcome IS NULL THEN 'running' WHEN r.outcome IN ('failed','faulted') THEN 'failed' END
               FROM runs r WHERE r.task_id=w.id ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1),'open') END,
           {REPORT},(SELECT t.event_id FROM told_results t WHERE t.agent_id=?1 AND t.work_item_id=w.id AND t.what='done'),
           (SELECT t.because FROM told_results t WHERE t.agent_id=?1 AND t.work_item_id=w.id AND t.what='wrong')
         FROM down JOIN work_items w ON w.id=down.id ORDER BY w.created_at,w.id"
    ))?;
    let rows = query.query_map([session], |r| {
        let report: Option<String> = r.get(6)?;
        Ok((
            Outcome {
                event_id: r.get(0)?,
                erased: r.get(1)?,
                work_item_id: r.get(2)?,
                title: r.get(3)?,
                project_id: r.get(4)?,
                state: r.get(5)?,
                result: None,
                told_in: r.get(7)?,
                wrong_since: r.get(8)?,
            },
            report,
        ))
    })?;
    let mut all = Vec::new();
    for row in rows {
        let (mut one, report) = row?;
        one.result = report
            .map(|report| super::results::handed(&report))
            .transpose()?;
        all.push(one);
    }
    Ok(all)
}

/// Whether what somebody saw as `id` in this `version` is still that.
fn still(
    db: &Connection,
    cards: &[sei_types::store::FeedCard],
    (id, version): &(String, String),
) -> Result<Still> {
    let same = |same: bool| if same { Still::Same } else { Still::Changed };
    let card = cards.iter().find(|card| card.card_id == *id);
    // As much of it as an answer to a card has to name.
    if card.is_some_and(|card| version.len() >= 8 && card.version.starts_with(version.as_str())) {
        return Ok(Still::Same);
    }
    if id.starts_with("wrk_") {
        let revision: Option<i64> = db
            .query_row("SELECT revision FROM work_items WHERE id=?", [id], |r| {
                r.get(0)
            })
            .optional()?;
        return Ok(revision.map_or(Still::Gone, |now| same(version.parse() == Ok(now))));
    }
    if id.starts_with("art_") {
        let newest: Option<Value> = db
            .query_row(
                "SELECT json_array(max(e.value->>'$.version'),e.value->>'$.state'='rejected',e.value->>'$.gone' IS NOT NULL)
                 FROM work_items w,json_each(w.artifacts_json) e WHERE e.value->>'$.artifact_id'=? HAVING count(*)>0",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|all| serde_json::from_str(&all))
            .transpose()?;
        return Ok(newest.map_or(Still::Gone, |now| match now[2] == 1 {
            true => Still::Gone,
            false => same(now[0].as_i64() == version.parse().ok() && now[1] == 0),
        }));
    }
    Ok(if card.is_some() {
        Still::Changed
    } else {
        Still::Gone
    })
}

impl OutcomeStore for StorePool {
    async fn say_outcomes(&self) -> StoreResult<Option<Duration>> {
        self.queued(say).await
    }

    async fn outcomes(&self, session: AgentId) -> StoreResult<Vec<Outcome>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| outcomes(db, &session.to_string())))
            .await
            .map_err(Into::into)
    }

    async fn still(&self, shown: Vec<(String, String)>) -> StoreResult<Vec<Still>> {
        let pool = self.clone();
        let read = move |db: &Connection| {
            let cards = feed::cards(db)?;
            shown.iter().map(|one| still(db, &cards, one)).collect()
        };
        blocking::unblock(move || pool.read(read))
            .await
            .map_err(Into::into)
    }
}
