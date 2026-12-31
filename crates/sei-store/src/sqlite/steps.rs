//! The steps of a run. Each is stored before it is carried out and settled with what it did, so a
//! daemon that starts later goes on where the last one stopped. One that rests costs nothing.
use super::{
    Result, StoreError, StorePool, bots, brief, duties, effects, gates, graph, handed, hosts,
    limits, project::NOW, reach, runs, session, talk,
};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    event::Outcome,
    id::{AgentId, PhysicalSessionId},
    schema::ActorKind,
    store::{
        ADD_REPOSITORY, AFTER_LIMIT, Asked, DelegatedSession, DueStep, Lane, NextStep, RunState,
        StoreResult, TurnSettlement, When,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// What it is about is told along with this.
const CHANGED: &str = "What is noted about the project changed while you worked. Look at whether your \
    work still fits, change what does not, and then say in full what you deliver, and what of it is \
    different because of that.";

/// A daemon is given at most this many steps at once.
const BATCH: usize = 64;

/// What it takes to carry out a step, for as long as it is open.
#[derive(Default, Serialize, Deserialize)]
struct State {
    /// Empty once the step was taken: it is never sent again.
    prompt: String,
    launch: Value,
    /// Its turn, once that is open.
    #[serde(default)]
    turn: Option<DelegatedSession>,
    /// How much of the turn was stored when a daemon last took it over.
    #[serde(default)]
    seen: i64,
    /// It rests because of a usage limit.
    #[serde(default)]
    limited: bool,
    /// What its turn asks the user for, once that has ended.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    asks: Vec<Asked>,
}

struct Step {
    run: String,
    name: String,
    phase: String,
    tried: i64,
    may_try: i64,
    restarts: i64,
    restart_limit: i64,
    leased: bool,
    /// The Task as it was admitted has a check, which must pass.
    checked: bool,
    state: State,
}

impl Step {
    fn is_of(&self, physical: PhysicalSessionId) -> bool {
        (self.state.turn.as_ref()).is_some_and(|turn| turn.physical_session_id == physical)
    }

    fn store(&self, tx: &Transaction<'_>) -> Result<()> {
        tx.execute(
            "UPDATE run_steps SET state_json=?,restart_count=? WHERE run_id=? AND step_name=?",
            (
                serde_json::to_string(&self.state)?,
                self.restarts,
                &self.run,
                &self.name,
            ),
        )?;
        Ok(())
    }
}

/// The step `s` may not go on yet: nobody knows what its run did outside, or its Task was given
/// something to wait for since or waits for an answer, or the Bot in charge of it is paused.
fn held() -> String {
    let unmet = graph::unmet("(SELECT o.task_id FROM runs o WHERE o.id=s.run_id)");
    let paused = format!(
        "EXISTS(SELECT 1 FROM runs o JOIN work_items w ON w.id=o.task_id WHERE o.id=s.run_id AND {})",
        bots::PAUSED.0
    );
    format!(
        "({} OR {} OR {unmet} OR {paused})",
        effects::OPEN,
        talk::OPEN
    )
}

/// The step a run is at. It has one at most.
fn current(tx: &Transaction<'_>, agent: &str) -> Result<Option<Step>> {
    type Row = (Step, String);
    let row: Option<Row> = tx
        .query_row(
            "SELECT s.run_id,s.step_name,s.phase,s.attempts,s.max_attempts,s.restart_count,s.restart_limit,
               s.lease_owner IS NOT NULL,coalesce(json_type(r.definition_snapshot_json,'$.verify')='object',0),s.state_json
             FROM runs r JOIN run_steps s ON s.run_id=r.id AND s.ended_at IS NULL AND s.state_json IS NOT NULL
             WHERE r.agent_id=? AND r.outcome IS NULL",
            [agent],
            |r| {
                let step = Step {
                    run: r.get(0)?,
                    name: r.get(1)?,
                    phase: r.get(2)?,
                    tried: r.get(3)?,
                    may_try: r.get(4)?,
                    restarts: r.get(5)?,
                    restart_limit: r.get(6)?,
                    leased: r.get(7)?,
                    checked: r.get(8)?,
                    state: State::default(),
                };
                Ok((step, r.get(9)?))
            },
        )
        .optional()?;
    let Some((mut step, state)) = row else {
        return Ok(None);
    };
    step.state = serde_json::from_str(&state)?;
    Ok(Some(step))
}

pub(super) fn register(
    tx: &Transaction<'_>,
    run: &str,
    agent: &str,
    prompt: &str,
    launch: &Value,
    turn: Option<&DelegatedSession>,
) -> Result<()> {
    let state = State {
        prompt: prompt.to_owned(),
        launch: launch.clone(),
        turn: turn.cloned(),
        ..State::default()
    };
    // Every attempt has one turn; each further step repairs what the check on the last one found.
    tx.execute(
        "INSERT INTO run_steps(run_id,step_name,kind,phase,agent_id,state_json)
         SELECT r.id,r.attempt_no || CASE n WHEN 0 THEN '/turn' ELSE '/repair-' || n END,'agent_turn','pending',?2,?3
         FROM runs r,(SELECT count(*) AS n FROM run_steps s JOIN runs o ON o.id=s.run_id
           WHERE o.id=?1 AND s.step_name LIKE o.attempt_no || '/%') WHERE r.id=?1",
        (run, agent, serde_json::to_string(&state)?),
    )?;
    Ok(())
}

fn close(tx: &Transaction<'_>, step: &Step, phase: &str, said: &Value) -> Result<()> {
    if step.phase == "held" {
        gates::withdraw(tx, &step.run)?;
    }
    // What was sent to the model stays in the Session's history only, and here just where that is.
    let mut said = said.clone();
    if let (Some(turn), Some(said)) = (&step.state.turn, said.as_object_mut()) {
        said.insert("turn".into(), json!(turn.physical_session_id));
    }
    tx.execute(
        &format!("UPDATE run_steps SET phase=?,result_json=?,lease_owner=NULL,next_wake_at=NULL,state_json=NULL,ended_at={NOW}
         WHERE run_id=? AND step_name=?"),
        (phase, said.to_string(), &step.run, &step.name),
    )?;
    Ok(())
}

/// What a turn's end makes of its step. `checked`: a check has to pass as well.
pub(super) fn phase(outcome: Outcome, passed: bool, checked: bool) -> &'static str {
    match outcome {
        Outcome::Succeeded if passed || !checked => "completed",
        Outcome::Cancelled => "cancelled",
        Outcome::Unknown => "faulted",
        _ => "failed",
    }
}

/// Have the user asked for this when the turn has ended.
pub(super) fn ask(
    tx: &Transaction<'_>,
    agent: &str,
    turn: PhysicalSessionId,
    asked: Asked,
) -> Result<()> {
    let mut step = (current(tx, agent)?.filter(|step| step.is_of(turn))).ok_or(
        StoreError::CannotRun("only a run of a Task can wait for the user's answer"),
    )?;
    if !step.state.asks.contains(&asked) {
        step.state.asks.push(asked);
        step.store(tx)?;
    }
    Ok(())
}

/// The step ends with its turn, or rests until it can go on. The run ends with its last step.
/// `outcome` is what the turn's end means for the step.
pub(super) fn settle(
    tx: &Transaction<'_>,
    agent: AgentId,
    physical: PhysicalSessionId,
    end: &TurnSettlement,
    outcome: Outcome,
    next: Option<NextStep>,
) -> Result<Option<RunState>> {
    let agent = agent.to_string();
    let Some(mut step) = current(tx, &agent)?.filter(|step| step.is_of(physical)) else {
        return Ok(None);
    };
    let passed = (end.verification.as_ref()).is_some_and(|v| v.outcome == Outcome::Succeeded);
    let phase = phase(outcome, passed, step.checked);
    // By its ID the snapshot of what it left is found.
    let said = json!({ "outcome": outcome, "reason": end.reason, "turn_id": end.turn_id });
    // A turn whose end nobody saw, or that somebody ended, is never followed by another.
    let next = next.filter(|_| phase == "failed");
    // What came or is asked for goes before a check of work that is not finished.
    let over = matches!(phase, "cancelled" | "faulted");
    let came = reach::came(tx, &agent)?.filter(|_| !over);
    let asks = Some(std::mem::take(&mut step.state.asks)).filter(|asks| !asks.is_empty() && !over);
    let next = match (asks, &came) {
        (Some(asks), _) => Some(NextStep {
            prompt: format!(
                "{}The user agreed that you get what you asked for. Call `{ADD_REPOSITORY}` again exactly as \
                 before.",
                came.map_or(String::new(), |came| format!("{came}\n\n"))
            ),
            launch: step.state.launch.clone(),
            when: When::Approved(asks),
        }),
        (None, Some(came))
            if next
                .as_ref()
                .is_none_or(|next| matches!(next.when, When::Now)) =>
        {
            Some(NextStep {
                prompt: came.clone(),
                launch: step.state.launch.clone(),
                when: When::Now,
            })
        }
        (None, came) => next.map(|mut next| {
            if let Some(came) = came {
                next.prompt = format!("{came}\n\n{}", next.prompt);
            }
            next
        }),
    };
    let how = (outcome, next.is_some());
    let more = next.is_some() && phase == "completed";
    let next = match handed::turn_ended(tx, &step.run, end.turn_id.as_deref(), how)? {
        // What the check says about work that is not finished is of no use.
        true if next
            .as_ref()
            .is_none_or(|next| matches!(next.when, When::Now)) =>
        {
            let told = next
                .map(|next| format!("\n\n{}", next.prompt))
                .filter(|_| more);
            Some(NextStep {
                prompt: format!("{}{}", handed::GO_ON, told.unwrap_or_default()),
                launch: step.state.launch.clone(),
                when: When::Now,
            })
        }
        _ => next,
    };
    let next = match next {
        None if outcome == Outcome::Succeeded && talk::rests(tx, &step.run)? => Some(NextStep {
            prompt: talk::GO_ON.into(),
            launch: step.state.launch.clone(),
            when: When::Now,
        }),
        next => next,
    };
    // Nothing is finished by somebody who goes by what does not count any more.
    let next = match next {
        None if phase == "completed" && brief::stale(tx, &physical.to_string())? => {
            Some(NextStep {
                prompt: CHANGED.into(),
                launch: step.state.launch.clone(),
                when: When::Now,
            })
        }
        next => next,
    };
    let goes_on = |wakes_at, gate_id| RunState {
        run_id: step.run.clone(),
        outcome: None,
        wakes_at,
        gate_id,
    };
    let Some(NextStep {
        prompt,
        launch,
        when,
    }) = next
    else {
        close(tx, &step, phase, &said)?;
        return runs::end(tx, &step.run, phase).map(Some);
    };
    if let When::Now = when {
        close(tx, &step, phase, &said)?;
        register(tx, &step.run, &agent, &prompt, &launch, None)?;
        // It may have to wait.
        let away = hosts::waits(tx, &agent)?;
        let wakes_at = tx
            .query_row(
                &format!("UPDATE run_steps AS s SET phase='sleeping',next_wake_at={NOW} WHERE run_id=? AND ended_at IS NULL AND (? OR {}) RETURNING next_wake_at", held()),
                (&step.run, away),
                |r| r.get(0),
            )
            .optional()?;
        return Ok(Some(goes_on(wakes_at, None)));
    }
    // Getting further makes up for the tries before, and so does somebody who looks at it.
    let worked = (end.usage.as_ref()).is_some_and(|u| u.output_tokens.is_some_and(|n| n > 0))
        || matches!(when, When::Approved(_));
    let tried = if worked { 0 } else { step.tried };
    if tried >= step.may_try {
        close(tx, &step, phase, &said)?;
        return runs::end(tx, &step.run, phase).map(Some);
    }
    step.state = State {
        prompt,
        launch,
        limited: matches!(when, When::At(_)),
        ..State::default()
    };
    step.restarts = 0;
    step.store(tx)?;
    let (phase, at) = match &when {
        When::At(at) => ("sleeping", Some(at)),
        _ => ("held", None),
    };
    let wakes_at = tx.query_row(
        "UPDATE run_steps SET phase=?,attempts=?,result_json=?,lease_owner=NULL,
           next_wake_at=strftime('%Y-%m-%dT%H:%M:%fZ',?) WHERE run_id=? AND step_name=? RETURNING next_wake_at",
        (phase, tried, said.to_string(), at, &step.run, &step.name),
        |r| r.get(0),
    )?;
    let gate = match &when {
        When::Approved(asked) => Some(gates::open(tx, &step.run, &agent, physical, asked)?),
        _ => None,
    };
    Ok(Some(RunState {
        run_id: step.run,
        outcome: None,
        wakes_at,
        gate_id: gate,
    }))
}

/// Somebody answered what the held step of `run` waits for. It goes on, or ends with its run.
pub(super) fn answered(
    tx: &Transaction<'_>,
    agent: &str,
    run: &str,
    approved: bool,
    note: Option<&str>,
) -> Result<RunState> {
    let mut step = current(tx, agent)?
        .filter(|step| step.phase == "held" && step.run == run)
        .ok_or(StoreError::Reconcile)?;
    if !approved {
        close(
            tx,
            &step,
            "failed",
            &json!({ "reason": "what it asked for was denied" }),
        )?;
        return runs::end(tx, run, "failed");
    }
    if let Some(note) = note {
        step.state
            .prompt
            .push_str(&format!("\n\nThe user adds:\n{note}"));
    }
    step.store(tx)?;
    let wakes_at = tx.query_row(
        &format!("UPDATE run_steps SET phase='sleeping',next_wake_at={NOW} WHERE run_id=? AND step_name=? RETURNING next_wake_at"),
        (&step.run, &step.name),
        |r| r.get(0),
    )?;
    Ok(RunState {
        run_id: step.run,
        outcome: None,
        wakes_at,
        gate_id: None,
    })
}

fn claim(tx: &Transaction<'_>, turn: &DelegatedSession, owner: &str) -> Result<()> {
    // Somebody may have ended it just now.
    session::fenced(tx, turn.physical_session_id, turn.session_id)?;
    let Some(mut step) = current(tx, &turn.session_id.to_string())? else {
        return Ok(());
    };
    if step.phase != "pending" || !step.is_of(turn.physical_session_id) {
        return Err(StoreError::Fenced);
    }
    step.state.prompt.clear();
    step.store(tx)?;
    tx.execute(
        &format!("UPDATE run_steps SET phase='running',lease_owner=?,fencing_token=fencing_token+1,attempts=attempts+1,
           started_at=coalesce(started_at,{NOW}) WHERE run_id=? AND step_name=?"),
        (owner, &step.run, &step.name),
    )?;
    Ok(())
}

fn open(tx: &Transaction<'_>, session: AgentId) -> Result<(DelegatedSession, String)> {
    let mut step = current(tx, &session.to_string())?
        .filter(|step| step.phase == "pending")
        .ok_or(StoreError::Conflict)?;
    if let Some(turn) = step.state.turn {
        return Ok((turn, step.state.prompt));
    }
    let mut turn = session::reopen(tx, session, None, None, None)?;
    let physical = turn.physical_session_id;
    if let Some(told) = handed::tell(tx, &step.run)? {
        step.state.prompt.push_str("\n\n");
        step.state.prompt.push_str(&told);
    }
    // It belongs to the attempt that is under way, or on another machine to a new one.
    if let Some(attempt) = runs::moved_to(tx, session, physical)? {
        let name = format!("{attempt}/turn");
        tx.execute(
            "UPDATE run_steps SET step_name=? WHERE run_id=? AND step_name=?",
            (&name, &step.run, &step.name),
        )?;
        step.name = name;
    }
    let input = session::prompt(
        tx,
        session,
        physical,
        &step.state.prompt,
        &[],
        ActorKind::System,
    )?;
    handed::told_in(tx, &step.run, &input.to_string())?;
    turn.prompt_event_id = Some(input);
    step.state.turn = Some(turn.clone());
    step.store(tx)?;
    Ok((turn, step.state.prompt))
}

/// End a step no turn was opened for.
pub(super) fn abandon(
    tx: &Transaction<'_>,
    agent: &str,
    phase: &str,
    reason: &str,
) -> Result<Option<RunState>> {
    let waits = |step: &Step| step.phase != "running" && step.state.turn.is_none();
    let Some(step) = current(tx, agent)?.filter(waits) else {
        return Ok(None);
    };
    close(tx, &step, phase, &json!({ "reason": reason }))?;
    runs::end(tx, &step.run, phase).map(Some)
}

/// End the Session's step if nothing carries it out.
pub(super) fn drop_step(
    tx: &Transaction<'_>,
    agent: &str,
    cancelled: bool,
    reason: &str,
) -> Result<Option<RunState>> {
    let opened = current(tx, agent)?.filter(|step| step.phase != "running");
    if let Some(turn) = opened.and_then(|step| step.state.turn) {
        let how = match cancelled {
            true => Outcome::Cancelled,
            false => Outcome::NotRun,
        };
        return session::settle_unseen(tx, &turn, Outcome::NotRun, how, reason);
    }
    let phase = if cancelled { "cancelled" } else { "failed" };
    abandon(tx, agent, phase, reason)
}

/// The Space goes on somewhere else, where nothing starts by itself.
pub(super) fn drop_all(tx: &Transaction<'_>, reason: &str) -> Result<()> {
    for agent in all(tx)? {
        drop_step(tx, &agent, false, reason)?;
    }
    Ok(())
}

/// Every Session whose run is at a step.
fn all(tx: &Transaction<'_>) -> Result<Vec<String>> {
    let found = tx
        .prepare(
            "SELECT r.agent_id FROM runs r JOIN run_steps s ON s.run_id=r.id AND s.ended_at IS NULL
             WHERE r.outcome IS NULL AND r.agent_id IS NOT NULL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(found)
}

fn recover(
    tx: &Transaction<'_>,
    owner: &str,
    adopted: &[PhysicalSessionId],
) -> Result<Vec<PhysicalSessionId>> {
    const LIMIT: &str = "restart_limit";
    let mut broken = Vec::new();
    for agent in all(tx)? {
        let Some(mut step) = current(tx, &agent)? else {
            continue;
        };
        let turn = step.state.turn.clone();
        let goes_on = (turn.as_ref()).is_some_and(|t| adopted.contains(&t.physical_session_id));
        // One whose Worker is gone is settled as lost.
        if step.phase == "running" && !goes_on {
            continue;
        }
        // A daemon that left on purpose gave its lease back, and one that rests has none.
        if step.leased || step.phase == "pending" {
            let stored: i64 = match &turn {
                Some(turn) => tx.query_row(
                    "SELECT count(*) FROM timeline_events WHERE physical_session_id=?",
                    [turn.physical_session_id.to_string()],
                    |r| r.get(0),
                )?,
                None => 0,
            };
            let further = step.phase == "running" && stored > step.state.seen;
            step.restarts = if further { 1 } else { step.restarts + 1 };
            step.state.seen = stored;
            step.store(tx)?;
        }
        if step.restarts >= step.restart_limit {
            match turn {
                Some(turn) if step.phase == "running" => {
                    broken.push(turn.physical_session_id);
                    session::settle_unseen(tx, &turn, Outcome::Unknown, Outcome::Unknown, LIMIT)?;
                }
                // It was never sent, but nobody knows what keeps killing the daemon.
                Some(turn) => {
                    session::settle_unseen(tx, &turn, Outcome::NotRun, Outcome::Unknown, LIMIT)?;
                }
                None => {
                    abandon(tx, &agent, "faulted", LIMIT)?;
                }
            }
        } else if step.phase == "running" {
            tx.execute(
                "UPDATE run_steps SET lease_owner=?,fencing_token=fencing_token+1 WHERE run_id=? AND step_name=?",
                (owner, &step.run, &step.name),
            )?;
        }
    }
    Ok(broken)
}

fn due(tx: &Transaction<'_>, left: bool, lanes: &[Lane]) -> Result<Vec<DueStep>> {
    duties::overdue(tx)?;
    handed::look(tx)?;
    if left {
        tx.execute(
            &format!("UPDATE run_steps AS s SET phase='sleeping',next_wake_at={NOW} WHERE s.phase='pending' AND s.ended_at IS NULL AND {}", held()),
            [],
        )?;
    }
    let ready: Vec<(String, String, Option<&'static str>)> = {
        let mut query = tx.prepare(&format!(
            "SELECT s.agent_id,s.phase,w.held_by_member_id IS NOT NULL,
               w.lifecycle<>'open' OR EXISTS(SELECT 1 FROM work_items g WHERE g.id=w.goal_id AND g.lifecycle NOT IN ('open','completing')),
               w.estop_at IS NOT NULL OR EXISTS(SELECT 1 FROM work_items g WHERE g.id=w.goal_id AND g.estop_at IS NOT NULL)
                 OR EXISTS(SELECT 1 FROM space_state WHERE estop_at IS NOT NULL) OR {}
             FROM run_steps s JOIN runs r ON r.id=s.run_id AND r.outcome IS NULL JOIN work_items w ON w.id=r.task_id
             WHERE s.ended_at IS NULL AND ((s.phase='sleeping' AND s.next_wake_at<=strftime('%Y-%m-%dT%H:%M:%fZ','now') AND NOT {})
               OR (?1 AND s.phase='pending')) 
             ORDER BY NOT EXISTS(SELECT 1 FROM delegations d WHERE d.by_run=r.id OR d.work_item_id=w.id),s.next_wake_at,s.agent_id LIMIT ?2",
            super::estop::PAUSED.0,
            held()
        ))?;
        let limit = if left { -1 } else { BATCH as i64 };
        query
            .query_map((left, limit), |r| {
                let against = match (r.get(2)?, r.get(3)?, r.get(4)?) {
                    (true, _, _) => Some("somebody took the Task over"),
                    (_, true, _) => Some("the Task or its Goal is closed"),
                    (_, _, true) => Some("an emergency stop or a paused project keeps it"),
                    _ => None,
                };
                Ok((r.get(0)?, r.get(1)?, against))
            })?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut due = Vec::new();
    for (agent, phase, against) in ready {
        // One that rests is looked at again: much may have changed since it was admitted.
        if let Some(why) = against.filter(|_| phase == "sleeping") {
            drop_step(tx, &agent, false, why)?;
            continue;
        }
        let mut step = current(tx, &agent)?.ok_or(StoreError::Reconcile)?;
        if phase == "sleeping"
            && let Some((project, harness, model)) = limits::next_of(tx, &agent)?
            && let Some(until) = limits::waits(
                tx,
                lanes,
                project.as_deref(),
                &harness,
                model.as_deref(),
                None,
            )?
        {
            step.state.limited = true;
            step.store(tx)?;
            tx.execute(
                "UPDATE run_steps SET next_wake_at=strftime('%Y-%m-%dT%H:%M:%fZ',?,'unixepoch') WHERE run_id=? AND step_name=?",
                (until, &step.run, &step.name),
            )?;
            continue;
        }
        if phase == "sleeping" && std::mem::take(&mut step.state.limited) {
            step.store(tx)?;
            if !super::project::goes_on_after_limit(tx, &agent)? {
                tx.execute(
                    "UPDATE run_steps SET phase='held',next_wake_at=NULL WHERE run_id=? AND step_name=?",
                    (&step.run, &step.name),
                )?;
                let turn: String = tx.query_row(
                    "SELECT active_physical_session_id FROM agents WHERE id=?",
                    [&agent],
                    |r| r.get(0),
                )?;
                let asked = Asked {
                    what: "go on now that the usage limit is over".into(),
                    tool: AFTER_LIMIT.into(),
                    params: Value::Null,
                    sha256: String::new(),
                };
                let turn = turn.parse().map_err(|_| StoreError::Reconcile)?;
                gates::open(tx, &step.run, &agent, turn, &[asked])?;
                continue;
            }
        }
        if phase == "sleeping" && hosts::waits(tx, &agent)? {
            // Looked at again at once when a machine connects.
            tx.execute(
                "UPDATE run_steps SET next_wake_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+30 seconds') WHERE run_id=? AND step_name=?",
                (&step.run, &step.name),
            )?;
            continue;
        }
        tx.execute(
            "UPDATE run_steps SET phase='pending',next_wake_at=NULL WHERE run_id=? AND step_name=?",
            (&step.run, &step.name),
        )?;
        due.push(DueStep {
            session_id: agent.parse().map_err(|_| StoreError::Reconcile)?,
            launch: step.state.launch,
        });
    }
    Ok(due)
}

impl StorePool {
    pub(super) async fn step_claimed(
        &self,
        turn: &DelegatedSession,
        owner: &str,
    ) -> StoreResult<()> {
        let (turn, owner) = (turn.clone(), owner.to_owned());
        self.queued(move |tx| claim(tx, &turn, &owner)).await
    }

    pub(super) async fn step_opened(
        &self,
        session: AgentId,
    ) -> StoreResult<(DelegatedSession, String)> {
        self.queued(move |tx| open(tx, session)).await
    }

    pub(super) async fn step_dropped(
        &self,
        session: AgentId,
        cancelled: bool,
        reason: &str,
    ) -> StoreResult<Option<RunState>> {
        let (writer, reason) = (self.writer.clone(), reason.to_owned());
        blocking::unblock(move || {
            writer.ending(move |tx| drop_step(tx, &session.to_string(), cancelled, &reason))
        })
        .await
        .map_err(Into::into)
    }

    pub(super) async fn step_parked(&self, turn: &DelegatedSession) -> StoreResult<()> {
        let turn = turn.clone();
        self.queued(move |tx| {
            let step = current(tx, &turn.session_id.to_string())?;
            if let Some(step) = step.filter(|step| step.is_of(turn.physical_session_id)) {
                tx.execute(
                    "UPDATE run_steps SET lease_owner=NULL WHERE run_id=? AND step_name=?",
                    (&step.run, &step.name),
                )?;
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn steps_recovered(
        &self,
        owner: &str,
        adopted: &[PhysicalSessionId],
    ) -> StoreResult<Vec<PhysicalSessionId>> {
        let (owner, adopted) = (owner.to_owned(), adopted.to_vec());
        self.queued(move |tx| recover(tx, &owner, &adopted)).await
    }

    pub(super) async fn steps_due(&self, left: bool) -> StoreResult<Vec<DueStep>> {
        let lanes = self.accounts_set().lanes;
        self.queued(move |tx| due(tx, left, &lanes)).await
    }

    pub(super) async fn step_wakes(&self) -> StoreResult<Option<i64>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                // One that is held is not due, whatever the time.
                let first: Option<String> = db.query_row(
                    &format!("SELECT min(s.next_wake_at) FROM run_steps s WHERE s.phase='sleeping' AND NOT {}", held()),
                    [],
                    |r| r.get(0),
                )?;
                let Some(first) = (first.into_iter())
                    .chain(duties::next(db)?)
                    .chain(super::schedule::next(db)?)
                    .chain(handed::next(db)?)
                    .chain(talk::next(db)?)
                    .chain(super::flows::next(db)?)
                    .chain(super::pulls::next(db)?)
                    .min() else {
                    return Ok(None);
                };
                let first: jiff::Timestamp = first.parse().map_err(|_| StoreError::Reconcile)?;
                let now = jiff::Timestamp::now();
                // Not a moment too early: it would be found asleep.
                Ok(Some(first.as_millisecond() - now.as_millisecond() + 1))
            })
        })
        .await
        .map_err(Into::into)
    }
}
