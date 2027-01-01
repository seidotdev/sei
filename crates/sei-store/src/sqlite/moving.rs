//! What it would bring to give work another place, or to make a Goal of it, for all that goes along. A
//! person looks at that first, and agrees to exactly that.
use super::{Result, StoreError, StorePool, graph, project::NOW, routes};
use rusqlite::{Connection, Transaction};
use sei_types::{
    id::{DeviceId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{Lane, Moved, Moving, Standing, StoreResult, WorkItemChange},
};
use serde_json::{Value, json};

/// Each open part with how it stands, and all else that somebody decides by.
// shortcut: each part asks for what is above it by itself, under the writer's lock; gather that once if trees of thousands come up.
fn stand(db: &Connection, root: &str) -> Result<Vec<(Moved, Value)>> {
    const UP: &str = "WITH RECURSIVE up(id) AS (SELECT w.id UNION SELECT coalesce(x.parent_id,x.goal_id) FROM work_items x
        JOIN up ON x.id=up.id WHERE coalesce(x.parent_id,x.goal_id) IS NOT NULL)";
    let closed = graph::over_is("p.visibility<>'project_shared'");
    let mut query = db.prepare_cached(&format!(
        "WITH RECURSIVE down(id,deep) AS (SELECT ?1,0 UNION SELECT c.id,deep+1 FROM work_items c
           JOIN down ON c.parent_id=down.id OR (c.goal_id=down.id AND c.execution_mode='wake_bot'))
         SELECT w.id,w.title,w.project_id,w.revision,w.kind,w.parent_id,w.goal_id,w.owner_agent_id,
           w.visibility='project_shared' AND NOT {closed},
           ({UP} SELECT json_group_object(id,json(budget_json)) FROM (SELECT p.id,p.budget_json FROM up JOIN work_items p ON p.id=up.id
              WHERE p.budget_json IS NOT NULL ORDER BY p.id)),
           ({UP} SELECT json_group_array(id) FROM (SELECT g.id FROM up JOIN standing_grants g ON g.scope=up.id
              WHERE g.grant_kind='auto_dispatch' AND g.revoked_at IS NULL AND g.suspended_at IS NULL AND g.expires_at>{NOW} ORDER BY g.id)),
           ({UP} SELECT json_group_array(id||'/'||revision) FROM (SELECT p.id,p.revision FROM up JOIN work_items p ON p.id=up.id
              WHERE p.id<>w.id ORDER BY p.id)),
           w.execution_mode='wake_bot'
         FROM (SELECT id,min(deep) AS deep FROM down GROUP BY id) down JOIN work_items w ON w.id=down.id
         WHERE w.lifecycle IN ('open','completing','parked') AND w.cancel_at IS NULL ORDER BY down.deep,w.id"
    ))?;
    let mut rows = query.query([root])?;
    let mut all = Vec::new();
    while let Some(r) = rows.next()? {
        let (id, project): (String, Option<String>) = (r.get(0)?, r.get(2)?);
        let lead: Option<String> = r.get(7)?;
        let begins = match (&lead, &project) {
            (Some(lead), Some(project)) => routes::begins(db, (&id, r.get(12)?), (lead, project))?,
            _ => Vec::new(),
        };
        let stands = Standing {
            kind: r.get(4)?,
            parent_id: r.get(5)?,
            goal_id: r.get(6)?,
            bot_id: lead,
            shared: r.get(8)?,
            budgets: serde_json::from_str(&r.get::<_, String>(9)?)?,
            begins,
        };
        let moved = Moved {
            id,
            title: r.get(1)?,
            project_id: project,
            revision: r.get(3)?,
            now: stands.clone(),
            then: stands,
        };
        all.push((
            moved,
            json!([r.get::<_, String>(10)?, r.get::<_, String>(11)?]),
        ));
    }
    Ok(all)
}

/// It is done, looked at and taken back, so that what a person sees is what there will be.
pub(super) fn look(
    tx: &Transaction<'_>,
    id: WorkItemId,
    change: &WorkItemChange,
    device: Option<DeviceId>,
    lanes: &[Lane],
) -> Result<Moving> {
    let root = id.to_string();
    let before = stand(tx, &root)?;
    tx.execute_batch("SAVEPOINT looked")?;
    let after = graph::change(tx, ("", device), "look", id, change, None, lanes)
        .and_then(|_| stand(tx, &root));
    tx.execute_batch("ROLLBACK TO looked; RELEASE looked")?;
    let mut after = after?;
    let mut seen = canonical_content_sha256(&json!([change, before, after]))?;
    seen.truncate(12);
    let work = before.into_iter().filter_map(|(mut one, _)| {
        let at = after.iter().position(|(then, _)| then.id == one.id)?;
        one.then = after.swap_remove(at).0.then;
        Some(one)
    });
    Ok(Moving {
        work: work.collect(),
        seen,
    })
}

/// Whether this is what the person was shown.
pub(super) fn agreed(now: &Moving, seen: &str) -> Result<()> {
    // It was done, and the answer got lost.
    if now.seen == seen || now.work.iter().all(|one| one.now == one.then) {
        return Ok(());
    }
    Err(StoreError::CannotRun(
        "this has changed since you looked at it; look again at what it would bring",
    ))
}

impl StorePool {
    pub(super) async fn would_move(
        &self,
        id: WorkItemId,
        change: WorkItemChange,
    ) -> StoreResult<Moving> {
        let device = self.writer.acting.map(|acting| acting.device);
        let lanes = self.accounts_set().lanes;
        self.queued(move |tx| look(tx, id, &change, device, &lanes))
            .await
    }
}
