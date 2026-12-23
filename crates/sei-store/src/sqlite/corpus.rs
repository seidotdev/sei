//! Which Sessions may become examples for a model, and why the others may not.
use super::{Result, StoreError, StorePool, race, results};
use rusqlite::Connection;
use sei_types::{
    id::{AgentId, ProjectId},
    store::{Corpus, CorpusStore, StoreResult},
};
use std::collections::HashMap;

/// How many purges there were. While one is under way, nothing may be read.
fn purges(db: &Connection) -> Result<i64> {
    let (all, pending): (i64, bool) = db.query_row(
        "SELECT count(*),coalesce(max(state='pending'),0) FROM rpc_idempotency_receipts
         WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    match pending {
        true => Err(StoreError::Forbidden),
        false => Ok(all),
    }
}

fn corpus(db: &Connection, project: Option<ProjectId>) -> Result<Corpus> {
    let project = project.map(|id| id.to_string());
    let mut all = Corpus {
        purges: purges(db)?,
        ..Corpus::default()
    };
    // Nothing is taken from a fork: its start is already in the Session it came from.
    let mut query = db.prepare(&format!(
        "SELECT a.id,w.id,CASE WHEN w.id IS NULL THEN 'no_task'
             WHEN a.fork_from_agent_id IS NOT NULL OR a.fork_at_seq IS NOT NULL THEN 'fork'
             WHEN {} OR EXISTS(SELECT 1 FROM agent_queue_items q JOIN work_items o ON o.bound_agent_id=replace(q.sender_ref,'/answer','')
                WHERE q.agent_id=a.id AND q.origin_host=1 AND o.origin_role<>'owner') THEN 'written_outside'
             WHEN EXISTS(SELECT 1 FROM session_seals s WHERE s.agent_id=a.id AND s.purged_at IS NOT NULL) THEN 'purged'
             WHEN EXISTS(SELECT 1 FROM runs r WHERE r.agent_id=a.id AND r.outcome IS NULL) THEN 'still_running'
             WHEN (SELECT r.outcome FROM runs r WHERE r.agent_id=a.id ORDER BY r.admitted_at DESC,r.rowid DESC LIMIT 1) IS NOT 'completed' THEN 'not_completed' END
         FROM agents a LEFT JOIN work_items w ON w.bound_agent_id=a.id
         WHERE a.kind='session' AND a.deleted_at IS NULL AND (?1 IS NULL OR coalesce(w.project_id,a.project_id)=?1)
         ORDER BY a.created_at,a.id",
        results::OUTSIDE
    ))?;
    let rows = query.query_map([&project], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut sessions: Vec<(String, Option<String>)> = Vec::new();
    let mut of_task = HashMap::new();
    for row in rows {
        let (session, task, why) = row?;
        of_task.extend(task.map(|task| (task, session.clone())));
        // One that worked on several Tasks has to be fit in each.
        match sessions.last_mut().filter(|(last, _)| *last == session) {
            Some((_, reason)) => *reason = reason.take().or(why),
            None => sessions.push((session, why)),
        }
    }
    let why: HashMap<_, _> = sessions.iter().cloned().collect();
    let id = |text: &str| text.parse::<AgentId>().map_err(|_| StoreError::Reconcile);
    // That it did not get done is just what makes one the worse of two.
    let fit = |task: &String| -> Result<Option<AgentId>> {
        let session = of_task.get(task);
        let session = session.filter(|s| {
            matches!(why.get(*s), Some(None)) || why.get(*s) == Some(&Some("not_completed".into()))
        });
        session.map(|session| id(session)).transpose()
    };
    for (picked, others) in race::decided(db)? {
        // The one that was picked has to be good as well.
        let good = of_task
            .get(&picked)
            .is_some_and(|s| matches!(why.get(s), Some(None)));
        let Some(chosen) = fit(&picked)?.filter(|_| good) else {
            continue;
        };
        for other in others {
            all.pairs.extend(fit(&other)?.map(|other| (chosen, other)));
        }
    }
    for (session, why) in sessions {
        match why {
            Some(why) => *all.left_out.entry(why).or_default() += 1,
            None => all.sessions.push(id(&session)?),
        }
    }
    Ok(all)
}

impl CorpusStore for StorePool {
    async fn corpus(&self, project: Option<ProjectId>) -> StoreResult<Corpus> {
        self.reading(move |db| corpus(db, project)).await
    }

    async fn purges(&self) -> StoreResult<i64> {
        self.reading(purges).await
    }
}
