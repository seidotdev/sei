//! What turns used. One row per turn, under the ID of its vendor session, so settling a turn
//! again counts nothing twice.
use super::{
    Result, StoreError, StorePool, budget, handoff,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId, WorkItemId},
    store::{
        ContextUse, DelegatedSession, Opened, StoreResult, Usage, UsageBy, UsageQuery, UsageTotal,
    },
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
               input_tokens,output_tokens,cached_tokens,cost_microusd,usage_status,occurred_at,context_tokens,context_window,model_ms,run_id,subscription,
               calls,calls_failed,calls_waited_ms)
             SELECT id,agent_id,(SELECT id FROM work_items WHERE active_agent_id=?2),provider,coalesce(model,'unknown'),coalesce('key:'||lane,account_ref),
               ?3,?4,?5,?6,?7,{NOW},?8,?9,?10,(SELECT id FROM runs WHERE agent_id=?2 AND outcome IS NULL),subscription,?11,?12,?13 FROM physical_sessions WHERE id=?1"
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
            usage.calls.map(|calls| calls.count),
            usage.calls.map(|calls| calls.failed),
            n(usage.calls.map(|calls| calls.waited_ms)),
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
        purpose: &'static str,
        provider: String,
        opened: Opened,
        usage: Usage,
    ) -> StoreResult<()> {
        self.queued(move |tx| {
            tx.execute(
                &format!(
                    "INSERT INTO usage_attempts(attempt_id,agent_id,work_item_id,provider,model,account_fingerprint,input_tokens,output_tokens,
                       cached_tokens,cost_microusd,usage_status,occurred_at,model_ms,subscription,purpose)
                     VALUES(?,?,?,?,coalesce(?,'unknown'),?,?,?,?,?,?,{NOW},?,?,?)"
                ),
                (
                    new_id::<PhysicalSessionId>("psn_").to_string(),
                    agent.to_string(),
                    work_item.map(|id| id.to_string()),
                    provider,
                    opened.model,
                    opened.account_ref,
                    n(usage.input_tokens),
                    n(usage.output_tokens),
                    n(usage.cached_tokens),
                    n(usage.cost_microusd),
                    status(&usage),
                    n(usage.model_ms),
                    opened.subscription,
                    purpose,
                ),
            )?;
            Ok(())
        })
        .await
    }
}

/// The project of what was used. A Bot works for the one that its turn was about, and that of several
/// cannot be shared out.
const PROJECT: &str = "CASE WHEN a.bot_role='specialist' OR a.bot_role='space_coordinator'
      THEN coalesce(w.project_id,(SELECT s.scope_json->>0 FROM physical_sessions s WHERE s.id=u.attempt_id AND json_array_length(s.scope_json)=1))
    ELSE a.project_id END";

pub(super) fn totals(db: &Connection, of: &UsageQuery) -> Result<Vec<UsageTotal>> {
    let project = format!("coalesce({PROJECT},'')");
    let (group, title, order) = match of.by {
        UsageBy::Project => (
            &*project,
            "(SELECT p.title FROM projects p WHERE p.id=(PROJECT))",
            "2,1,3",
        ),
        UsageBy::Task => ("coalesce(u.work_item_id,'')", "w.title", "1 DESC"),
        UsageBy::Model => ("NULL", "NULL", "provider,model"),
        // A day of every zone begins at a full or half hour, or 15 minutes from one.
        UsageBy::Day => ("unixepoch(occurred_at)/900*900", "NULL", "1 DESC"),
        UsageBy::Goal => ("coalesce(w.goal_id,'')", "g.title", "1 DESC"),
        UsageBy::Purpose => ("purpose", "NULL", "1"),
    };
    let title = title.replace("(PROJECT)", &format!("({PROJECT})"));
    let since = match &of.since {
        None => None,
        Some(day) => {
            let day: jiff::civil::Date = day.parse().map_err(|_| StoreError::InvalidEvent)?;
            let zone = jiff::tz::TimeZone::get(&of.zone).unwrap_or(jiff::tz::TimeZone::UTC);
            let at = day
                .to_zoned_datetime(zone)
                .map_err(|_| StoreError::InvalidEvent)?;
            Some(at.timestamp().as_second())
        }
    };
    let by = match of.by {
        UsageBy::Project => "1,3",
        UsageBy::Model => "u.provider,u.model",
        _ => "1",
    };
    let mut query = db.prepare_cached(&format!(
        "SELECT CAST({group} AS TEXT),{title},CASE a.kind WHEN 'bot' THEN 'coordination' ELSE 'execution' END,provider,model,count(*),sum(usage_status='missing'),sum(cost_microusd IS NULL),
           coalesce(sum(input_tokens),0),coalesce(sum(cached_tokens),0),coalesce(sum(output_tokens),0),sum(cost_microusd),
           sum(output_tokens) FILTER (WHERE model_ms>0),sum(model_ms) FILTER (WHERE output_tokens IS NOT NULL)
         FROM usage_attempts u LEFT JOIN agents a ON a.id=u.agent_id LEFT JOIN work_items w ON w.id=u.work_item_id LEFT JOIN work_items g ON g.id=w.goal_id
         WHERE (?1 IS NULL OR u.agent_id=?1) AND (?2 IS NULL OR provider=?2)
           AND (?3 IS NULL OR {PROJECT}=?3) AND (?4 IS NULL OR unixepoch(occurred_at)>=?4)
         GROUP BY {by} ORDER BY {order}"
    ))?;
    let agent = of.agent.map(|a| a.to_string());
    let project = of.project.map(|p| p.to_string());
    let rows = query.query_map((agent, of.provider.as_deref(), project, since), |r| {
        let speed: (Option<i64>, Option<i64>) = (r.get(12)?, r.get(13)?);
        let named = |i| match of.by {
            UsageBy::Model => r.get(i),
            _ => Ok(String::new()),
        };
        let total = UsageTotal {
            group: r.get(0)?,
            title: r.get(1)?,
            part: match of.by {
                UsageBy::Project => r.get(2)?,
                _ => None,
            },
            provider: named(3)?,
            model: named(4)?,
            turns: r.get(5)?,
            without_tokens: r.get(6)?,
            without_cost: r.get(7)?,
            input_tokens: r.get(8)?,
            cached_tokens: r.get(9)?,
            output_tokens: r.get(10)?,
            cost_microusd: r.get(11)?,
            output_tokens_per_second: None,
        };
        Ok((total, speed))
    })?;
    let zone = jiff::tz::TimeZone::get(&of.zone).unwrap_or(jiff::tz::TimeZone::UTC);
    let mut all: Vec<(UsageTotal, (_, _))> = Vec::new();
    for row in rows {
        let (mut total, speed) = row?;
        if of.by == UsageBy::Day {
            let at = total.group.as_deref().and_then(|at| at.parse().ok());
            let at = at.and_then(|at| jiff::Timestamp::from_second(at).ok());
            let at = at.ok_or(StoreError::Reconcile)?;
            total.group = Some(zone.to_datetime(at).date().to_string());
        }
        match all
            .last_mut()
            .filter(|(last, _)| of.by == UsageBy::Day && last.group == total.group)
        {
            Some((last, (tokens, ms))) => {
                last.turns += total.turns;
                last.without_tokens += total.without_tokens;
                last.without_cost += total.without_cost;
                last.input_tokens += total.input_tokens;
                last.cached_tokens += total.cached_tokens;
                last.output_tokens += total.output_tokens;
                last.cost_microusd = either(last.cost_microusd, total.cost_microusd);
                (*tokens, *ms) = (either(*tokens, speed.0), either(*ms, speed.1));
            }
            None => all.push((total, speed)),
        }
    }
    Ok(all
        .into_iter()
        .map(|(total, (tokens, ms))| UsageTotal {
            output_tokens_per_second: tokens
                .zip(ms.filter(|ms| *ms > 0))
                .map(|(tokens, ms)| tokens as f64 * 1000.0 / ms as f64),
            ..total
        })
        .collect())
}

/// Nothing is known only if neither is.
fn either(one: Option<i64>, other: Option<i64>) -> Option<i64> {
    match (one, other) {
        (None, None) => None,
        _ => Some(one.unwrap_or(0) + other.unwrap_or(0)),
    }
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
    // A Bot's Task moves to a new native session only through a reset or a new run.
    match handoff::controlled(tx, &turn.session_id.agent().to_string()) {
        Ok(()) => {}
        Err(StoreError::NotHeld) => return Ok(None),
        Err(e) => return Err(e),
    }
    let used: Option<Option<i64>> = tx
        .query_row(
            "SELECT u.context_tokens FROM usage_attempts u JOIN physical_sessions p ON p.id=u.attempt_id
             JOIN physical_sessions now ON now.id=?1 AND p.agent_id=now.agent_id AND p.provider=now.provider
             WHERE p.native_session_id=?2 ORDER BY p.ordinal DESC LIMIT 1",
            (turn.physical_session_id.to_string(), &turn.resume_native_session_id),
            |r| r.get(0),
        )
        .optional()?;
    Ok(Some(
        used.flatten()
            .zip(limit)
            .is_some_and(|(used, limit)| used >= limit),
    ))
}
