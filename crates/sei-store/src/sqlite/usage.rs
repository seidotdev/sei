//! What turns used. One row per turn, under the ID of its vendor session, so settling a turn
//! again counts nothing twice.
use super::{
    Result, StoreError, StorePool, budget, handoff,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId, WorkItemId},
    store::{ContextUse, DelegatedSession, Opened, StoreResult, Usage, UsageTotal},
};

/// A turn that reached its harness is recorded even if nobody said what it used.
pub(super) fn record(
    tx: &Transaction<'_>,
    session: AgentId,
    turn: PhysicalSessionId,
    usage: Option<&Usage>,
) -> Result<()> {
    let usage = usage.cloned().unwrap_or_default();
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO usage_attempts(attempt_id,agent_id,work_item_id,provider,model,account_fingerprint,
               input_tokens,output_tokens,cached_tokens,cost_microusd,usage_status,occurred_at,context_tokens,context_window,model_ms,run_id,subscription)
             SELECT id,agent_id,(SELECT id FROM work_items WHERE active_agent_id=?2),provider,coalesce(model,'unknown'),coalesce('key:'||lane,account_ref),
               ?3,?4,?5,?6,?7,{NOW},?8,?9,?10,(SELECT id FROM runs WHERE agent_id=?2 AND outcome IS NULL),subscription FROM physical_sessions WHERE id=?1"
        ),
        (
            turn.to_string(),
            session.to_string(),
            n(usage.input_tokens),
            n(usage.output_tokens),
            n(usage.cached_tokens),
            n(usage.cost_microusd),
            status(&usage),
            n(usage.context_tokens),
            n(usage.context_window).filter(|w| *w > 0),
            n(usage.model_ms),
        ),
    )?;
    // The ledger of a race is not told of its candidates.
    let race: Option<String> = tx
        .query_row(
            "SELECT parent_id FROM work_items WHERE active_agent_id=? AND parent_id IS NOT NULL",
            [session.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    race.map_or(Ok(()), |race| budget::recount(tx, &race))
}

/// A figure no turn can reach is a mistake of whoever sent it, and must not stop the settlement.
fn n(figure: Option<u64>) -> Option<i64> {
    figure
        .and_then(|f| i64::try_from(f).ok())
        .filter(|f| *f < 1 << 40)
}

fn status(usage: &Usage) -> &'static str {
    match usage.input_tokens.is_some() || usage.output_tokens.is_some() {
        true => "reported",
        false => "missing",
    }
}

impl StorePool {
    /// What a question about `agent` used that left no other trace.
    pub async fn record_aside(
        &self,
        agent: AgentId,
        work_item: Option<WorkItemId>,
        provider: String,
        model: Option<String>,
        opened: Opened,
        usage: Usage,
    ) -> StoreResult<()> {
        self.queued(move |tx| {
            tx.execute(
                &format!(
                    "INSERT INTO usage_attempts(attempt_id,agent_id,work_item_id,provider,model,account_fingerprint,input_tokens,output_tokens,
                       cached_tokens,cost_microusd,usage_status,occurred_at,model_ms,subscription)
                     VALUES(?,?,?,?,coalesce(?,'unknown'),?,?,?,?,?,?,{NOW},?,?)"
                ),
                (
                    new_id::<PhysicalSessionId>("psn_").to_string(),
                    agent.to_string(),
                    work_item.map(|id| id.to_string()),
                    provider,
                    model.or(opened.model),
                    opened.account_ref,
                    n(usage.input_tokens),
                    n(usage.output_tokens),
                    n(usage.cached_tokens),
                    n(usage.cost_microusd),
                    status(&usage),
                    n(usage.model_ms),
                    opened.subscription,
                ),
            )?;
            Ok(())
        })
        .await
    }
}

pub(super) fn totals(
    db: &Connection,
    agent: Option<AgentId>,
    provider: Option<&str>,
) -> Result<Vec<UsageTotal>> {
    let mut query = db.prepare_cached(
        "SELECT provider,model,count(*),sum(usage_status='missing'),sum(cost_microusd IS NULL),
           coalesce(sum(input_tokens),0),coalesce(sum(cached_tokens),0),coalesce(sum(output_tokens),0),sum(cost_microusd),
           sum(output_tokens) FILTER (WHERE model_ms>0),sum(model_ms) FILTER (WHERE output_tokens IS NOT NULL)
         FROM usage_attempts WHERE (?1 IS NULL OR agent_id=?1) AND (?2 IS NULL OR provider=?2)
         GROUP BY provider,model ORDER BY provider,model",
    )?;
    let rows = query.query_map((agent.map(|a| a.to_string()), provider), |r| {
        let (tokens, ms): (Option<i64>, Option<i64>) = (r.get(9)?, r.get(10)?);
        Ok(UsageTotal {
            provider: r.get(0)?,
            model: r.get(1)?,
            turns: r.get(2)?,
            without_tokens: r.get(3)?,
            without_cost: r.get(4)?,
            input_tokens: r.get(5)?,
            cached_tokens: r.get(6)?,
            output_tokens: r.get(7)?,
            cost_microusd: r.get(8)?,
            output_tokens_per_second: tokens
                .zip(ms.filter(|ms| *ms > 0))
                .map(|(tokens, ms)| tokens as f64 * 1000.0 / ms as f64),
        })
    })?;
    rows.map(|row| row.map_err(StoreError::from)).collect()
}

pub(super) fn context(db: &Connection, session: AgentId) -> Result<Option<ContextUse>> {
    let last: Option<(Option<i64>, Option<i64>)> = db
        .query_row(
            "SELECT u.context_tokens,u.context_window FROM usage_attempts u JOIN physical_sessions p ON p.id=u.attempt_id
             WHERE p.agent_id=?1 AND p.status='closed' AND p.ordinal=(SELECT max(q.ordinal) FROM physical_sessions q
               JOIN usage_attempts v ON v.attempt_id=q.id WHERE q.agent_id=?1)",
            [session.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(last.and_then(|(tokens, window)| {
        let tokens = tokens?;
        Some(ContextUse {
            tokens,
            window,
            ratio: window.map(|window| tokens as f64 / window as f64),
        })
    }))
}

pub(super) fn over(
    tx: &Transaction<'_>,
    turn: &DelegatedSession,
    limit: Option<i64>,
) -> Result<Option<bool>> {
    // A Bot's Task moves to a new thread only through a reset or a new run.
    match handoff::controlled(tx, &turn.session_id.to_string()) {
        Ok(()) => {}
        Err(StoreError::NotHeld) => return Ok(None),
        Err(e) => return Err(e),
    }
    let used: Option<Option<i64>> = tx
        .query_row(
            "SELECT u.context_tokens FROM usage_attempts u JOIN physical_sessions p ON p.id=u.attempt_id
             JOIN physical_sessions now ON now.id=?1 AND p.agent_id=now.agent_id AND p.provider=now.provider
             WHERE p.native_thread_id=?2 ORDER BY p.ordinal DESC LIMIT 1",
            (turn.physical_session_id.to_string(), &turn.resume_thread_id),
            |r| r.get(0),
        )
        .optional()?;
    Ok(Some(
        used.flatten()
            .zip(limit)
            .is_some_and(|(used, limit)| used >= limit),
    ))
}
