//! What Tasks, Goals and paid accounts may use, and what holds a Session whose model keeps taking
//! too long. Nothing is reserved: a turn that started goes on, and the next one is not sent.
use super::{Result, StoreError, StorePool, attention, handed, project::NOW, race, runs, session};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    policy::{Budget, SpendingLimit},
    store::{BudgetView, DelegatedSession, Limit, Refused, StoreResult},
};

/// After so many turns in a row that the model took too long in, somebody has to look at it.
const TIMEOUTS: i64 = 2;

fn microusd(limit: SpendingLimit) -> i64 {
    (limit.usd() * 1_000_000.0).round() as i64
}

/// Open the ledger of a scope, or set its limit, counting what `used` selects of all usage.
fn open(
    tx: &Transaction<'_>,
    (kind, id, window): (&str, &str, &str),
    limit: i64,
    used: &str,
) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO budget_ledgers(scope_kind,scope_id,window_key,limit_microusd,spent_microusd,has_unknown,updated_at)
             SELECT ?1,?2,?3,?4,coalesce(sum(cost_microusd),0),coalesce(max(cost_microusd IS NULL),0),{NOW}
             FROM usage_attempts WHERE {used}
             ON CONFLICT DO UPDATE SET limit_microusd=excluded.limit_microusd,spent_microusd=excluded.spent_microusd,
               has_unknown=excluded.has_unknown,updated_at=excluded.updated_at"
        ),
        (kind, id, window, limit),
    )?;
    Ok(())
}

/// The turns of a Task, of the candidates of a race, or of every Task of a Goal.
const ITS_OWN: &str = "work_item_id=?2 OR work_item_id IN (SELECT id FROM work_items WHERE goal_id=?2 OR parent_id=?2)";

/// Change the limits given in `asked`, or take all of them away if it names none.
pub(super) fn set(tx: &Transaction<'_>, id: &str, asked: &Budget) -> Result<()> {
    if asked.max_usd_per_day.is_some()
        || asked.on_exceed.is_some()
        || asked
            .max_tokens_per_task
            .is_some_and(|n| i64::try_from(n).is_err())
    {
        return Err(StoreError::CannotRun("a Task has no such limit"));
    }
    let split = &format!(
        "w.kind='task' AND NOT {} AND EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id)",
        race::IS.0
    );
    let why = "this Task is split up and uses nothing itself; limit its parts or its Goal";
    if let Some(why) = runs::against(tx, id, &[(split.as_str(), why)])? {
        return Err(StoreError::CannotRun(why));
    }
    let kept: Option<String> =
        tx.query_row("SELECT budget_json FROM work_items WHERE id=?", [id], |r| {
            r.get(0)
        })?;
    let (usd, tokens) = (asked.max_usd_per_task_estimated, asked.max_tokens_per_task);
    let mut budget = Budget::default();
    if let Some(kept) = kept.filter(|_| usd.is_some() || tokens.is_some()) {
        budget = serde_json::from_str(&kept)?;
    }
    budget.max_usd_per_task_estimated = usd.or(budget.max_usd_per_task_estimated);
    budget.max_tokens_per_task = tokens.or(budget.max_tokens_per_task);
    let limited =
        budget.max_usd_per_task_estimated.is_some() || budget.max_tokens_per_task.is_some();
    let json = limited
        .then(|| serde_json::to_string(&budget))
        .transpose()?;
    tx.execute(
        &format!("UPDATE work_items SET budget_json=?,updated_at={NOW} WHERE id=?"),
        (json, id),
    )?;
    match budget.max_usd_per_task_estimated {
        Some(limit) => open(tx, ("work_item", id, "lifetime"), microusd(limit), ITS_OWN),
        None => {
            tx.execute(
                "DELETE FROM budget_ledgers WHERE scope_kind='work_item' AND scope_id=?",
                [id],
            )?;
            Ok(())
        }
    }
}

/// Count again what a Goal used: a Task that already had runs works towards it now.
pub(super) fn recount(tx: &Transaction<'_>, goal: &str) -> Result<()> {
    let limit: Option<i64> = tx
        .query_row(
            "SELECT limit_microusd FROM budget_ledgers WHERE scope_kind='work_item' AND scope_id=? AND window_key='lifetime'",
            [goal],
            |r| r.get(0),
        )
        .optional()?;
    limit.map_or(Ok(()), |limit| {
        open(tx, ("work_item", goal, "lifetime"), limit, ITS_OWN)
    })
}

/// The limits of a Task or a Goal and what counts against them, if it has any.
pub(super) fn of(db: &Connection, id: &str) -> Result<Option<BudgetView>> {
    let budget = db
        .query_row(
            "SELECT b.limit_microusd,b.spent_microusd,b.has_unknown,w.budget_json->>'$.maxTokensPerTask',
               (SELECT coalesce(sum(coalesce(u.input_tokens,0)+coalesce(u.output_tokens,0)),0) FROM usage_attempts u
                WHERE u.work_item_id=w.id OR u.work_item_id IN (SELECT id FROM work_items p WHERE p.goal_id=w.id OR p.parent_id=w.id)),
               (SELECT count(*) FROM usage_attempts u WHERE u.usage_status='missing'
                AND (u.work_item_id=w.id OR u.work_item_id IN (SELECT id FROM work_items p WHERE p.goal_id=w.id OR p.parent_id=w.id)))
             FROM work_items w LEFT JOIN budget_ledgers b ON b.scope_kind='work_item' AND b.scope_id=w.id AND b.window_key='lifetime'
             WHERE w.id=? AND w.budget_json IS NOT NULL",
            [id],
            |r| {
                Ok(BudgetView {
                    limit_microusd: r.get(0)?,
                    spent_microusd: r.get(1)?,
                    without_cost: r.get::<_, Option<bool>>(2)?.unwrap_or(false),
                    max_tokens: r.get(3)?,
                    tokens: r.get(4)?,
                    without_tokens: r.get::<_, i64>(5)? > 0,
                })
            },
        )
        .optional()?;
    let Some(mut budget) = budget else {
        return Ok(None);
    };
    // To have others do it is no way around a limit.
    let (cost, tokens) = handed::spent(db, id)?;
    budget.spent_microusd = budget.spent_microusd.map(|spent| spent + cost);
    budget.tokens += tokens;
    Ok(Some(budget))
}

/// What a Goal has left that none of its open Tasks may use up, if it has a limit.
pub(super) fn spare(db: &Connection, goal: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT max(0,b.limit_microusd-b.spent_microusd-coalesce((SELECT sum(max(0,t.limit_microusd-t.spent_microusd))
               FROM work_items w JOIN budget_ledgers t ON t.scope_kind='work_item' AND t.scope_id=w.id AND t.window_key='lifetime'
               WHERE w.goal_id=b.scope_id AND w.lifecycle='open'),0))
             FROM budget_ledgers b JOIN work_items g ON g.id=b.scope_id AND g.budget_json IS NOT NULL
             WHERE b.scope_kind='work_item' AND b.scope_id=? AND b.window_key='lifetime' AND b.limit_microusd IS NOT NULL",
            [goal],
            |r| r.get(0),
        )
        .optional()?)
}

/// Which budget leaves nothing for another turn of the Task, if one does.
pub(super) fn used_up(db: &Connection, task: &str) -> Result<Option<String>> {
    leaves(db, task, (0, 0))
}

/// What the last review of a Task in the project of `task` took: money and tokens.
pub(super) fn of_a_review(db: &Connection, task: &str) -> Result<(i64, i64)> {
    Ok(db
        .prepare_cached(
            "SELECT coalesce(u.cost_microusd,0),coalesce(u.input_tokens,0)+coalesce(u.output_tokens,0) FROM usage_attempts u
             JOIN work_items w ON w.id=u.work_item_id JOIN work_items o ON o.id=? AND o.project_id=w.project_id
             WHERE u.purpose='review' ORDER BY u.rowid DESC LIMIT 1",
        )?
        .query_row([task], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .unwrap_or_default())
}

/// The same if so much more money and tokens is kept for something else.
pub(super) fn leaves(
    db: &Connection,
    task: &str,
    (cost, tokens): (i64, i64),
) -> Result<Option<String>> {
    let goal: Option<String> =
        db.query_row("SELECT goal_id FROM work_items WHERE id=?", [task], |r| {
            r.get(0)
        })?;
    let race = race::of(db, task)?;
    let above = handed::above(db, task)?;
    let own = [
        ("Task", Some(task)),
        ("race", race.as_deref()),
        ("Goal", goal.as_deref()),
    ];
    let above = (above.iter()).map(|id| ("Task that asked for this", Some(id.as_str())));
    for (whose, id) in own.into_iter().chain(above) {
        let Some(id) = id else { continue };
        let Some(budget) = of(db, id)? else { continue };
        let used = if let (Some(limit), Some(spent)) =
            (budget.limit_microusd, budget.spent_microusd)
            && spent + cost >= limit
        {
            format!("about {} of {}", usd(spent), usd(limit))
        } else if let Some(max) = budget.max_tokens
            && budget.tokens + tokens >= max
        {
            format!("{} of {max} tokens", budget.tokens)
        } else {
            continue;
        };
        return Ok(Some(format!(
            "the budget of the {whose} is used up: {used}. Raise it with `sei tasks update {id}` to go on"
        )));
    }
    Ok(None)
}

pub(super) fn usd(microusd: i64) -> String {
    format!("${:.2}", microusd as f64 / 1_000_000.0)
}

/// Why the prompt of a turn may not be sent, now that it is known who pays for it.
fn refuses(
    tx: &Transaction<'_>,
    turn: &DelegatedSession,
    subscription: bool,
    daily: Option<SpendingLimit>,
) -> Result<Option<Refused>> {
    let (agent, physical) = (
        turn.session_id.agent().to_string(),
        turn.physical_session_id,
    );
    session::fenced(tx, physical, turn.session_id.agent())?;
    tx.execute(
        "UPDATE physical_sessions SET subscription=? WHERE id=?",
        (subscription, physical.to_string()),
    )?;
    let because = |why, reason| Ok(Some(Refused { why, reason }));
    if timeouts(tx, &agent)? >= TIMEOUTS {
        let reason = format!(
            "the model took too long to answer {TIMEOUTS} times in a row in this Session, so nothing \
             more is sent. Check the harness and its service, then go on from a terminal"
        );
        return because(Limit::CircuitOpen, reason);
    }
    let task: Option<String> = tx
        .query_row(
            "SELECT id FROM work_items WHERE active_agent_id=?",
            [&agent],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(reason) = task.map_or(Ok(None), |task| used_up(tx, &task))? {
        return because(Limit::OverBudget, reason);
    }
    if let Some(reason) = attention::used_up(tx)? {
        return because(Limit::OverBudget, reason);
    }
    let spent = paid(tx, subscription, daily)?;
    Ok(spent.map(|reason| Refused {
        why: Limit::OverBudget,
        reason,
    }))
}

/// Why nothing more is sent today that is paid for by use, if so.
fn paid(
    tx: &Transaction<'_>,
    subscription: bool,
    daily: Option<SpendingLimit>,
) -> Result<Option<String>> {
    let Some(daily) = daily.filter(|_| !subscription) else {
        return Ok(None);
    };
    let today: String = tx.query_row("SELECT strftime('%Y-%m-%d','now')", [], |r| r.get(0))?;
    let scope = ("api_key_daily", "all", today.as_str());
    let paid = "subscription=0 AND substr(occurred_at,1,10)=?3 AND ?2='all'";
    open(tx, scope, microusd(daily), paid)?;
    let spent: i64 = tx.query_row(
        "SELECT spent_microusd FROM budget_ledgers WHERE scope_kind=? AND scope_id=? AND window_key=?",
        scope,
        |r| r.get(0),
    )?;
    if spent < microusd(daily) {
        return Ok(None);
    }
    Ok(Some(format!(
        "today's limit for paid use is reached: about {} of {}. It counts again from midnight UTC; \
         `api_usd_per_day` in config.toml sets it",
        usd(spent),
        usd(microusd(daily)),
    )))
}

fn timeouts(db: &Connection, agent: &str) -> Result<i64> {
    Ok(
        db.query_row("SELECT timeouts FROM agents WHERE id=?", [agent], |r| {
            r.get(0)
        })?,
    )
}

impl StorePool {
    /// Whether a question about `agent` that leaves no trace may be sent.
    pub async fn may_ask(
        &self,
        agent: sei_types::id::AgentId,
        subscription: bool,
        daily: Option<SpendingLimit>,
    ) -> StoreResult<Option<Refused>> {
        self.queued(move |tx| {
            super::estop::refuse(tx, &agent.to_string())?;
            let reason = paid(tx, subscription, daily)?;
            Ok(reason.map(|reason| Refused {
                why: Limit::OverBudget,
                reason,
            }))
        })
        .await
    }

    /// Whether the native session that was opened for `turn` may get its prompt.
    pub async fn may_send(
        &self,
        turn: &DelegatedSession,
        subscription: bool,
        daily: Option<SpendingLimit>,
    ) -> StoreResult<Option<Refused>> {
        let turn = turn.clone();
        self.queued(move |tx| refuses(tx, &turn, subscription, daily))
            .await
    }

    /// Whether the next turn of the Session waits for somebody to look at why the last ones ended.
    pub async fn circuit_open(&self, session: sei_types::id::AgentId) -> StoreResult<bool> {
        let pool = self.clone();
        let agent = session.to_string();
        blocking::unblock(move || pool.read(|db| timeouts(db, &agent)))
            .await
            .map(|n| n >= TIMEOUTS)
            .map_err(Into::into)
    }

    /// Somebody looked at it and goes on.
    pub async fn close_circuit(&self, session: sei_types::id::AgentId) -> StoreResult<()> {
        self.queued(move |tx| {
            tx.execute(
                "UPDATE agents SET timeouts=0 WHERE id=? AND timeouts>0",
                [session.to_string()],
            )?;
            Ok(())
        })
        .await
    }
}
