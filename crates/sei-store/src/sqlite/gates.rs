//! What a run waits for a person to answer. The question, the run's rest and the answer are each
//! one transaction, so neither a restart nor a second answer can lose or repeat anything.
use super::{
    Result, StoreError, StorePool, authorization, automations, branch, channels, duties, graph,
    project::{NOW, new_id},
    repos::governance,
    runs, session, steps, upkeep,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, GateId, PhysicalSessionId, WorkItemId},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, GateStatus, GrantTarget, Permission},
    store::{
        ADD_REPOSITORY, AFTER_LIMIT, Asked, ContextReset, GateAnswer, GateAnswered, GateView,
        QUESTION, StoreCaller, StoreResult,
    },
};
use serde_json::{Value, json};

const METHOD: &str = "gate.resolve";
const UNDECIDED: &str = "say which of the two Goals counts, by its ID, or `both`";

/// Ask for all of `asked` at once, for the run whose turn wanted it. What is asked stays out of
/// the history, where a harness has reported it already.
pub(super) fn open(
    tx: &Transaction<'_>,
    run: &str,
    agent: &str,
    turn: PhysicalSessionId,
    asked: &[Asked],
) -> Result<GateId> {
    let id: GateId = new_id("gat_");
    let payload = json!({ "run_id": run, "turn": turn, "requests": asked });
    let (kind, title, yes) = match asked.first().map(|a| a.tool.as_str()) {
        Some(QUESTION) => ("question", "A run asks you something", "Answer"),
        Some(AFTER_LIMIT) => (
            "approval",
            "The usage limit is over. Is this run to go on?",
            "Go on",
        ),
        Some(ADD_REPOSITORY) => (
            "approval",
            "A run asks for a repository that its project does not have",
            "Add it to the project",
        ),
        _ => (
            "approval",
            "A run wants to do what nobody could approve",
            "Approve once",
        ),
    };
    tx.execute(
        &format!("INSERT INTO gates(id,workspace_id,work_item_id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
         SELECT ?1,a.workspace_id,w.id,a.id,?5,w.origin_role,?6,?2,{NOW}
         FROM runs r JOIN work_items w ON w.id=r.task_id JOIN agents a ON a.id=?3 WHERE r.id=?4"),
        (id.to_string(), payload.to_string(), agent, run, kind, title),
    )?;
    let card = json!({ "gate_id": id, "run_id": run, "target_env": place(tx, agent)?, "options": [
        { "id": "approve", "label": yes, "persistence_scope": "once" },
        { "id": "deny", "label": "Deny" },
    ] });
    say(tx, agent, "gate.opened", card)?;
    Ok(id)
}

/// Where the Session works, if it has a place of its own.
pub(super) fn place(db: &Connection, agent: &str) -> Result<Option<Value>> {
    db.query_row(
        "SELECT k.host_id,c.kind,c.id FROM agents a JOIN workspaces k ON k.id=a.workspace_id
         JOIN checkouts c ON c.id=k.checkout_id WHERE a.id=?",
        [agent],
        |r| {
            let (host, kind, checkout): (String, String, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?);
            Ok(json!({ "host_id": host, "isolation": kind, "checkout_id": checkout }))
        },
    )
    .optional()
    .map_err(Into::into)
}

fn say(tx: &Transaction<'_>, agent: &str, kind: &str, payload: Value) -> Result<()> {
    let agent: AgentId = agent.parse().map_err(|_| StoreError::Reconcile)?;
    let what = json!({ "kind": kind, "payload_json": payload });
    let head = session::head(tx, agent)?;
    session::append(
        tx,
        head,
        vec![branch::fact(new_id("evt_"), ActorKind::System, what)?],
    )?;
    Ok(())
}

/// This many turns of a Bot in a row that ended its native session, for no reason that waiting or signing in
/// helps with, and a person is asked whether to start it over.
const STUCK: i64 = 2;

/// A turn of `agent` failed and took its native session with it, as the event `settled` says. The Bot cannot
/// help itself then: whatever makes the model fail may be in what it is given each time.
pub(super) fn stuck(tx: &Transaction<'_>, agent: &str, settled: &str) -> Result<()> {
    let observed = session::OBSERVED;
    let bot: Option<(i64, i64)> = tx
        .query_row(
            &format!(
                "SELECT a.context_reset_seq,s.seq FROM agents a JOIN timeline_events s ON s.id=?2
                 WHERE a.id=?1 AND a.kind='bot'
                   AND NOT EXISTS(SELECT 1 FROM gates g WHERE g.agent_id=a.id AND g.status='pending' AND g.payload_json->'$.stuck' IS NOT NULL)
                   AND (SELECT count(*) FILTER (WHERE status='failed' AND outcome='failed') FROM (
                     SELECT p.status,{observed}->>'$.outcome' outcome FROM timeline_events e JOIN physical_sessions p ON p.id=e.physical_session_id
                     WHERE p.agent_id=a.id AND e.kind='execution.observed' AND e.actor_kind='system' AND e.codec=0
                       AND {observed}->>'$.scope'='turn' AND {observed}->>'$.phase' IN ('settled','observation_lost')
                       AND {observed}->>'$.outcome'<>'not_run'
                       AND e.seq>max(a.context_reset_seq,coalesce((SELECT max(g.payload_json->>'$.stuck.seq') FROM gates g WHERE g.agent_id=a.id),0))
                     ORDER BY e.seq DESC LIMIT {STUCK}))={STUCK}"
            ),
            (agent, settled),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((previous_seq, seq)) = bot else {
        return Ok(());
    };
    let id: GateId = new_id("gat_");
    let stuck = json!({ "previous_seq": previous_seq, "seq": seq });
    tx.execute(
        &format!(
            "INSERT INTO gates(id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
             VALUES(?,?,'question','owner','A Bot fails each time. Start its conversation over?',?,{NOW})"
        ),
        (id.to_string(), agent, json!({ "stuck": stuck }).to_string()),
    )?;
    Ok(())
}

/// It works again, or somebody started it over already.
pub(super) fn unstuck(tx: &Transaction<'_>, agent: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE gates SET status='cancelled',resolved_at={NOW}
             WHERE agent_id=? AND status='pending' AND payload_json->'$.stuck' IS NOT NULL"
        ),
        [agent],
    )?;
    Ok(())
}

/// The run ended some other way, so there is nothing left to answer.
pub(super) fn withdraw(tx: &Transaction<'_>, run: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE gates SET status='cancelled',resolved_at={NOW}
         WHERE status='pending' AND payload_json->>'$.run_id'=?"
        ),
        [run],
    )?;
    Ok(())
}

/// `turn` lost part of its text, or with `None` all of the Session's did. A question that quotes
/// it goes the same way, and a run that waits for it ends.
pub(super) fn forget(tx: &Transaction<'_>, agent: &str, turn: Option<&str>) -> Result<()> {
    const QUOTES: &str = "agent_id=?1 AND (?2 IS NULL OR payload_json->>'$.turn'=?2)";
    let waits: bool = tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM gates WHERE status='pending' AND payload_json->>'$.run_id' IS NOT NULL AND {QUOTES})"),
        (agent, turn),
        |r| r.get(0),
    )?;
    if waits {
        steps::abandon(tx, agent, "failed", "what it waited for was purged")?;
    }
    upkeep::forget(tx, agent, turn)?;
    // One for a single action does not tell which turn asked.
    tx.execute(
        &format!("UPDATE gates SET status='cancelled',resolved_at={NOW}
         WHERE status='pending' AND ?2 IS NULL AND agent_id=?1 AND payload_json->>'$.request_sha256' IS NOT NULL"),
        (agent, turn),
    )?;
    tx.execute(
        &format!("UPDATE gates SET resolution_json=json_remove(resolution_json,'$.note'),
           payload_json=json_set(json_remove(payload_json,'$.requests','$.request_sha256'),'$.purged',json('true')) WHERE {QUOTES}"),
        (agent, turn),
    )?;
    Ok(())
}

fn answer(tx: &Transaction<'_>, caller: &StoreCaller, said: &GateAnswer) -> Result<GateAnswered> {
    if said.idempotency_key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let id = said.gate_id.to_string();
    let device = match caller {
        StoreCaller::Local { .. } => return Err(StoreError::Forbidden),
        StoreCaller::Host => None,
        StoreCaller::Device { id, member_id } => {
            let auth = authorization::device_authority(tx, *id, member_id)?;
            auth.gate(said.gate_id)?;
            if said.approve {
                let agent = authorization::gate_agent(tx, said.gate_id)?;
                auth.may_run(GrantTarget::Agent(agent.ok_or(StoreError::Forbidden)?))?;
            }
            Some(id.to_string())
        }
    };
    let key = device.as_deref().unwrap_or("host");
    let digest = canonical_content_sha256(&json!(said))?;
    if let Some(prior) = session::prior_receipt(tx, key, &said.idempotency_key, METHOD, &digest)? {
        return Ok(serde_json::from_str(&prior)?);
    }
    type Row = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
        bool,
        Option<i64>,
        Option<String>,
        bool,
        bool,
        Option<String>,
    );
    let (status, run, duty, agent, task, action, conflict, question, stuck, plan, look, adds, rule): Row = tx
        .query_row(
            "SELECT status,payload_json->>'$.run_id',payload_json->>'$.duty_id',agent_id,work_item_id,
               payload_json->>'$.request_sha256' IS NOT NULL,payload_json->'$.conflict',
               COALESCE(payload_json->>'$.requests[0].tool'='question',0),payload_json->>'$.stuck.previous_seq',
               payload_json->'$.plan',payload_json->'$.look' IS NOT NULL,
               COALESCE(payload_json->>'$.requests[0].tool'='sei_add_repository',0),
               payload_json->'$.automation' FROM gates WHERE id=?",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?)),
        )
        .optional()?
        .ok_or(StoreError::CannotRun("there is no such gate"))?;
    if status != "pending" {
        return Err(StoreError::GateClosed(status));
    }
    let nothing = StoreError::CannotRun("nothing waits for this gate");
    let Some(agent) = agent else {
        return Err(nothing);
    };
    let conflict: Option<Value> = conflict
        .map(|json| serde_json::from_str(&json))
        .transpose()?;
    let mut loses = Vec::new();
    match (&conflict, said.choice.as_deref()) {
        (None, None) => {}
        (Some(conflict), Some(choice)) if said.approve => {
            let sides = conflict["sides"].as_array().ok_or(StoreError::Reconcile)?;
            if choice != "both" {
                if !sides.iter().any(|side| side["goal_id"] == choice) {
                    return Err(StoreError::CannotRun(UNDECIDED));
                }
                let others = sides.iter().filter(|side| side["goal_id"] != choice);
                loses = (others.flat_map(|side| side["tasks"].as_array().into_iter().flatten()))
                    .filter_map(|task| task.as_str().map(str::to_owned))
                    .collect();
            }
        }
        (Some(_), _) => return Err(StoreError::CannotRun(UNDECIDED)),
        (None, Some(_)) => return Err(StoreError::CannotRun("this is approved or denied")),
    }
    let waiting = [
        run.is_some(),
        duty.is_some(),
        action,
        conflict.is_some(),
        stuck.is_some(),
        plan.is_some(),
        look,
        rule.is_some(),
    ];
    if waiting.into_iter().filter(|w| *w).count() != 1
        || (task.is_none() && (run.is_some() || duty.is_some()))
    {
        return Err(nothing);
    }
    if said.approve && question && said.note.as_deref().is_none_or(|n| n.trim().is_empty()) {
        return Err(StoreError::CannotRun(
            "it is a question, so it needs an answer in words, as the note",
        ));
    }
    if said.approve
        && run.is_some()
        && let Some(task) = task
    {
        // Much may have changed since it was asked. The gate stays open for a later answer.
        let task: WorkItemId = task.parse().map_err(|_| StoreError::Reconcile)?;
        runs::refused(tx, task, runs::Check::GoOn)?;
    }
    let status = match said.approve {
        true => GateStatus::Approved,
        false => GateStatus::Denied,
    };
    let mut kept = json!({ "device_id": device });
    // One that goes with an approval is in the prompt that follows, if one does.
    if let Some(note) = (said.note.as_ref()).filter(|_| !said.approve || run.is_none()) {
        kept["note"] = json!(note);
    }
    if let Some(choice) = &said.choice {
        kept["choice"] = json!(choice);
    }
    governance::resolve(tx, said.gate_id, GateStatus::Pending, status, kept)?;
    if said.approve && action {
        channels::approved(tx, &id)?;
    }
    if said.approve
        && adds
        && let StoreCaller::Device { id, member_id } = caller
    {
        // It takes what it takes to add one without being asked.
        let auth = authorization::device_authority(tx, *id, member_id)?;
        auth.require(Permission::WorkspaceManage, GrantTarget::Space(auth.space))?;
    }
    if said.approve && (stuck.is_some() || plan.is_some() || rule.is_some()) {
        // It takes what the same takes by name.
        if let StoreCaller::Device { id, member_id } = caller {
            let auth = authorization::device_authority(tx, *id, member_id)?;
            auth.require(Permission::AutomationManage, GrantTarget::Space(auth.space))?;
        }
    }
    if let Some(plan) = plan.filter(|_| said.approve) {
        upkeep::carry_out(tx, &id, serde_json::from_str(&plan)?)?;
    }
    if let Some(rule) = rule {
        let rule = serde_json::from_str(&rule)?;
        let by = match caller {
            StoreCaller::Device { id, .. } => Some(*id),
            _ => None,
        };
        match said.approve {
            true => automations::approve(tx, said.gate_id, &rule, by)?,
            false => automations::deny(tx, &rule)?,
        }
    }
    if let Some(previous_seq) = stuck.filter(|_| said.approve) {
        let request = ContextReset {
            idempotency_key: id.clone(),
            agent_id: agent.parse().map_err(|_| StoreError::Reconcile)?,
            task: None,
            previous_seq,
            reason: "it failed each time, and somebody agreed to this in Feed".into(),
        };
        branch::reset(tx, &StoreCaller::Host, &request).map_err(|e| match e {
            StoreError::Conflict => {
                StoreError::CannotRun("a turn of this Bot is still open; stop it first")
            }
            e => e,
        })?;
    }
    let mut ran = None;
    if let Some(run) = &run {
        ran = Some(steps::answered(
            tx,
            &agent,
            run,
            said.approve,
            said.note.as_deref(),
        )?);
        say(
            tx,
            &agent,
            "gate.resolved",
            json!({ "gate_id": id, "status": status, "device_id": device }),
        )?;
    }
    if let Some(duty) = &duty {
        duties::answered(tx, duty, said.approve)?;
    }
    let mut cancelled: Vec<WorkItemId> = Vec::new();
    for task in loses {
        // It may have been closed since.
        let open = tx.prepare_cached(
            "SELECT 1 FROM work_items WHERE id=? AND lifecycle='open' AND plan_status<>'rejected' AND cancel_at IS NULL",
        )?.exists([&task])?;
        if open {
            graph::cancel(tx, &task)?;
            cancelled.push(task.parse().map_err(|_| StoreError::Reconcile)?);
        }
    }
    let done = GateAnswered {
        cancelled,
        gate_id: said.gate_id,
        status: if said.approve { "approved" } else { "denied" }.into(),
        session_id: session::of(&agent)?,
        run: ran,
    };
    session::receipt(tx, key, &said.idempotency_key, METHOD, &digest, &done)?;
    Ok(done)
}

fn views(db: &Connection, only: Option<GateId>, open: bool) -> Result<Vec<GateView>> {
    let mut query = db.prepare(
        "SELECT id,status,title,work_item_id,agent_id,payload_json,created_at,resolved_at,resolution_json FROM gates
         WHERE (?1 IS NULL OR id=?1) AND (NOT ?2 OR status='pending') ORDER BY created_at DESC,id DESC",
    )?;
    let found = query
        .query_map((only.map(|id| id.to_string()), open), |r| {
            let mut payload: Value =
                serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default();
            let id: String = r.get(0)?;
            Ok(id.parse().ok().map(|gate_id| GateView {
                gate_id,
                status: r.get(1).unwrap_or_default(),
                title: r.get(2).unwrap_or_default(),
                work_item_id: r.get(3).unwrap_or_default(),
                session_id: r
                    .get::<_, Option<String>>(4)
                    .ok()
                    .flatten()
                    .and_then(|a| session::named(&a)),
                run_id: payload["run_id"].as_str().map(str::to_owned),
                duty_id: payload["duty_id"].as_str().map(str::to_owned),
                requests: serde_json::from_value(payload["requests"].take()).unwrap_or_default(),
                created_at: r.get(6).unwrap_or_default(),
                resolved_at: r.get(7).unwrap_or_default(),
                resolution: r
                    .get::<_, Option<String>>(8)
                    .ok()
                    .flatten()
                    .and_then(|t| serde_json::from_str(&t).ok()),
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(found.into_iter().flatten().collect())
}

impl StorePool {
    pub(super) async fn gate_views(
        &self,
        only: Option<GateId>,
        open: bool,
    ) -> StoreResult<Vec<GateView>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| views(db, only, open)))
            .await
            .map_err(Into::into)
    }

    pub(super) async fn gate_answered(
        &self,
        caller: &StoreCaller,
        said: &GateAnswer,
    ) -> StoreResult<GateAnswered> {
        let (caller, said) = (caller.clone(), said.clone());
        self.queued(move |tx| answer(tx, &caller, &said)).await
    }
}
