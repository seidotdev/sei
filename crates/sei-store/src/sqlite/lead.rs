//! Another Bot takes over what one has led. The work, its Sessions and what each Bot knows stay as
//! they are, and no permission of the one before goes along.
use super::{StoreError, StorePool, bots, duties, patrols, project::NOW};
use rusqlite::{Connection, Transaction};
use sei_types::{
    id::{AgentId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{HandOver, HandedOver, StoreResult},
};
use serde_json::json;

type Result<T> = std::result::Result<T, StoreError>;

fn plan(db: &Connection, id: &str, to: AgentId) -> Result<HandOver> {
    let bot = to.to_string();
    let is = "SELECT 1 FROM agents WHERE id=? AND kind='bot' AND deleted_at IS NULL AND status<>'archived'";
    if !db.prepare(is)?.exists([&bot])? {
        return Err(StoreError::CannotRun("there is no such Bot"));
    }
    bots::listens(db, &bot)?;
    let mut query = db.prepare(
        // `top` is the Task that it is a part of, or it itself.
        "WITH RECURSIVE down(id,top) AS (SELECT ?1,?1
           UNION SELECT c.id,down.top FROM work_items c JOIN down ON c.parent_id=down.id
           UNION SELECT c.id,c.id FROM work_items c JOIN down ON c.goal_id=down.id AND c.parent_id IS NULL)
         SELECT w.id,w.kind,w.title,w.project_id,w.revision,w.bound_agent_id,
           EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL),
           (SELECT count(*) FROM gates q WHERE q.work_item_id=w.id AND q.status='pending'),
           t.owner_agent_id,w.parent_id IS NOT NULL OR w.execution_mode='wake_bot'
         FROM down JOIN work_items w ON w.id=down.id JOIN work_items t ON t.id=down.top WHERE w.lifecycle IN ('open','parked') AND w.cancel_at IS NULL
         ORDER BY w.id<>?1,w.id",
    )?;
    let all: Vec<(HandedOver, Option<String>, bool)> = query
        .query_map([id], |r| {
            let one = HandedOver {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                project_id: r.get(3)?,
                revision: r.get(4)?,
                session_id: r.get(5)?,
                running: r.get(6)?,
                questions: r.get(7)?,
            };
            Ok((one, r.get(8)?, r.get(9)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let from = match all.first() {
        Some((first, from, false)) if first.id == id => from.clone(),
        Some((first, _, true)) if first.id == id => {
            return Err(StoreError::CannotRun(
                "a part goes with its Task, and a check with its Goal; name that one",
            ));
        }
        _ => {
            return Err(StoreError::CannotRun(
                "it is closed, or there is no such Task",
            ));
        }
    };
    // Also in what others lead: whoever leads the Goal looks at all of it.
    for project in all.iter().filter_map(|(one, ..)| one.project_id.as_ref()) {
        if !bots::allows(db, &bot, project)? {
            return Err(StoreError::CannotRun(
                "the Bot does not work in every project of this; `sei bot set <bot> --bind <project-id>` changes that",
            ));
        }
    }
    let (mut moves, mut stays) = (Vec::new(), Vec::new());
    if from.as_ref() != Some(&bot) {
        for (one, lead, _) in all {
            match lead == from {
                true => moves.push(one),
                false => stays.push(one.id),
            }
        }
    }
    let what: Vec<_> = (moves.iter())
        .map(|one| json!([one.id, one.revision, one.session_id]))
        .collect();
    let mut seen = canonical_content_sha256(&json!([from, bot, what, stays]))?;
    seen.truncate(12);
    Ok(HandOver {
        from: (from.map(|id| id.parse()).transpose()).map_err(|_| StoreError::Reconcile)?,
        to,
        moves,
        stays,
        seen,
    })
}

pub(super) fn hand_over(tx: &Transaction<'_>, id: &str, to: AgentId, seen: &str) -> Result<()> {
    let plan = plan(tx, id, to)?;
    // It was done, and the answer got lost.
    if plan.moves.is_empty() {
        return Ok(());
    }
    if plan.seen != seen {
        return Err(StoreError::CannotRun(
            "this has changed since you looked at it; look again at what goes over",
        ));
    }
    let to = to.to_string();
    for one in &plan.moves {
        // What came back to the one before and is not settled goes along by itself.
        tx.execute(
            &format!("UPDATE work_items SET owner_agent_id=?,updated_at={NOW} WHERE id=?"),
            (&to, &one.id),
        )?;
        tx.execute(
            &format!(
                "UPDATE agents SET parent_agent_id=?,updated_at={NOW} WHERE id=? AND kind='session'"
            ),
            (&to, &one.session_id),
        )?;
        patrols::revoke(tx, &one.id, "another Bot leads it")?;
    }
    duties::changed(tx, id, "which Bot leads it")
}

impl StorePool {
    pub(super) async fn handing_over(&self, id: WorkItemId, to: AgentId) -> StoreResult<HandOver> {
        self.reading(move |db| plan(db, &id.to_string(), to)).await
    }
}
