//! What is done for a Bot that cannot go on, and what `@sei` may do about it. Only what the host
//! saw by itself lets anything happen here. What a model says about it goes to the owner.
use super::{
    Result, StoreError, bots, branch, estop,
    project::{NOW, new_id},
    purge,
    repos::governance,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, DeviceId, GateId, PhysicalSessionId},
    schema::GateStatus,
    store::{BotPlan, BotView, ContextReset, LookInto, RestartGrant, StoreCaller},
};
use serde_json::json;

/// What a permission to start a Bot over is kept as. It is a row of the Bot that it is about.
const RESTART: &str = "restart";
/// What `@sei` asked that nobody has answered or looked into yet, of either kind.
const OPEN: i64 = 5;
/// Longest question, in bytes.
const QUESTION: usize = 2000;
/// Longest answer that is kept, in bytes.
const ANSWER: usize = 16 * 1024;

/// The latest say about whether this Bot may be started over, also when it holds no longer.
pub(super) fn permission(db: &Connection, bot: &str) -> Result<Option<RestartGrant>> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT id,model,expires_at,CASE WHEN revoked_at IS NOT NULL THEN coalesce(revoked_reason,'withdrawn')
               WHEN expires_at<={NOW} THEN 'expired' WHEN suspended_at IS NOT NULL THEN 'suspended' END
             FROM standing_grants WHERE bot_id=? AND scope='{RESTART}' ORDER BY rowid DESC LIMIT 1"
        ))?
        .query_row([bot], |r| {
            Ok(RestartGrant {
                id: r.get(0)?,
                model: r.get(1)?,
                expires_at: r.get(2)?,
                revoked_reason: r.get(3)?,
            })
        })
        .optional()?)
}

/// The owner lets Sei start this Bot over for `days`, or with none, no longer.
pub(super) fn permit(
    tx: &Transaction<'_>,
    device: Option<DeviceId>,
    bot: &BotView,
    days: Option<u32>,
) -> Result<()> {
    let id = bot.id.to_string();
    if days.is_some() {
        estop::refuse_new(tx, None)?;
    }
    if bot.role == sei_types::schema::BotRole::SpaceCoordinator {
        return Err(StoreError::CannotRun(
            "@sei never starts itself over; `sei bot reset sei` does",
        ));
    }
    let end = |why: &str| {
        tx.execute(
            &format!(
                "UPDATE standing_grants SET revoked_at={NOW},revoked_reason=?
                 WHERE bot_id=? AND scope='{RESTART}' AND revoked_at IS NULL"
            ),
            (why, &id),
        )
    };
    let Some(days) = days else {
        end("withdrawn")?;
        return Ok(());
    };
    if days == 0 || days > bots::MOST_DAYS {
        return Err(StoreError::CannotRun("it holds for 1 to 90 days"));
    }
    let choice = bot.choice.as_ref().ok_or(StoreError::CannotRun(
        "choose what the Bot runs on first; the permission holds for that model only",
    ))?;
    let (member, device) = bots::giver(tx, device)?;
    end("replaced")?;
    tx.execute(
        &format!("INSERT INTO standing_grants(id,bot_id,scope,model,grant_kind,policy_json,granted_by_member,granted_by_device,expires_at,created_at)
         VALUES(?,?,'{RESTART}',?,'auto_dispatch','{{}}',?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?||' days'),{NOW})"),
        (format!("grt_{}", ulid::Ulid::generate()), &id, bots::runs_on(choice), member, device, days),
    )?;
    Ok(())
}

/// Start `bot` over as its owner allowed beforehand. Only if Sei saw it fail again and again, and
/// once: one that fails again after that is the owner's to look at.
fn restart(tx: &Transaction<'_>, bot: &str) -> Result<()> {
    let no = |why| Err(StoreError::CannotRun(why));
    estop::refuse_new(tx, None)?;
    let (role, paused): (Option<String>, bool) = tx.query_row(
        "SELECT bot_role,paused_at IS NOT NULL FROM agents WHERE id=? AND kind='bot'",
        [bot],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if role.as_deref() == Some("space_coordinator") {
        return no("@sei is started over by the user only");
    }
    if paused {
        return no("the user paused this Bot");
    }
    let asked: Option<(String, i64)> = tx
        .query_row(
            "SELECT id,payload_json->>'$.stuck.previous_seq' FROM gates
             WHERE agent_id=? AND status='pending' AND payload_json->'$.stuck' IS NOT NULL",
            [bot],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((gate, previous_seq)) = asked else {
        return no(
            "Sei has not seen its turns fail one after the other, and starts no Bot over for any other reason",
        );
    };
    let grant = permission(tx, bot)?.filter(|grant| grant.revoked_reason.is_none());
    let Some(grant) = grant else {
        return no("the user did not allow that for this Bot, and has a card about it");
    };
    if again(tx, bot)? {
        return no(
            "it was started over by itself already and failed again, so the user has to look at it",
        );
    }
    let gate: GateId = gate.parse().map_err(|_| StoreError::Reconcile)?;
    governance::resolve(
        tx,
        gate,
        GateStatus::Pending,
        GateStatus::Approved,
        json!({ "grant_id": grant.id }),
    )?;
    let request = ContextReset {
        idempotency_key: gate.to_string(),
        agent_id: bot.parse().map_err(|_| StoreError::Reconcile)?,
        task: None,
        previous_seq,
        reason: format!("it failed each time, and {} allows this", grant.id),
    };
    branch::reset(tx, &StoreCaller::Host, &request)?;
    Ok(())
}

/// Whether it was started over by itself, and no turn of it ended well since.
pub(super) fn again(db: &Connection, bot: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM gates WHERE agent_id=? AND resolution_json->>'$.grant_id' IS NOT NULL
           AND resolution_json->'$.works' IS NULL)",
        [bot],
        |r| r.get(0),
    )?)
}

/// A turn of `agent` is over, and `well` if it ended as it should.
pub(super) fn turn_ended(tx: &Transaction<'_>, agent: &str, well: bool) -> Result<()> {
    if well {
        tx.execute(
            "UPDATE gates SET resolution_json=json_set(resolution_json,'$.works',json('true'))
             WHERE agent_id=? AND resolution_json->>'$.grant_id' IS NOT NULL AND resolution_json->'$.works' IS NULL",
            [agent],
        )?;
    } else {
        let asked: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM gates WHERE agent_id=? AND status='pending' AND payload_json->'$.stuck' IS NOT NULL)",
            [agent],
            |r| r.get(0),
        )?;
        if asked {
            // All or nothing: what stands in the way leaves the card for the owner.
            tx.execute_batch("SAVEPOINT restart")?;
            match restart(tx, agent) {
                Ok(()) => tx.execute_batch("RELEASE restart")?,
                Err(StoreError::CannotRun(_) | StoreError::Conflict | StoreError::Reconcile) => {
                    tx.execute_batch("ROLLBACK TO restart; RELEASE restart")?;
                }
                Err(e) => return Err(e),
            }
        }
    }
    tell(tx)
}

/// Say in the owner's conversation with `@sei` what was done without asking, and whether it helped.
/// The words are the host's own: what the vendor said stays with the Bot. Not in the middle of a
/// turn, which then says it at its end.
fn tell(tx: &Transaction<'_>) -> Result<()> {
    type Row = (String, String, String, bool, bool, i64);
    let rows: Vec<Row> = tx
        .prepare_cached(
            "SELECT g.id,s.id,b.slug,g.resolution_json->'$.works' IS NOT NULL,g.resolution_json->'$.told' IS NOT NULL,
               (SELECT count(*) FROM agent_queue_items q WHERE q.agent_id=b.id AND q.status='paused')
             FROM gates g JOIN agents b ON b.id=g.agent_id JOIN agents s ON s.bot_role='space_coordinator'
             WHERE g.resolution_json->>'$.grant_id' IS NOT NULL
               AND (g.resolution_json->>'$.told' IS NULL OR g.resolution_json->>'$.told'='started' AND g.resolution_json->'$.works' IS NOT NULL)
               AND NOT EXISTS(SELECT 1 FROM physical_sessions p WHERE p.agent_id=s.id AND p.status='delivering')
             ORDER BY g.resolved_at,g.id",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (gate, sei, slug, works, told, held) in rows {
        let held = match held {
            0 => "No message waits for it.".to_owned(),
            n => format!(
                "{n} of its messages are held until you let them go: `sei session queue list @{slug}`."
            ),
        };
        let helped = match works {
            true => format!("@{slug} works again: a turn of it ended well since it was started over."),
            false => "It has not been seen to work since. That is said here once it does, and a card asks you if it fails again.".into(),
        };
        let said = match told {
            true => format!("{helped} {held}"),
            false => format!(
                "Sei started @{slug} over, as you allowed: two turns of it in a row failed and ended \
                 its native session. {helped} Its history, notes and Tasks are as they were. Its model no longer \
                 has what was only said in the conversation, so say again what still counts. {held} \
                 All that was said: `sei logs @{slug}`. Why it was done: {gate}."
            ),
        };
        let sei: AgentId = sei.parse().map_err(|_| StoreError::Reconcile)?;
        purge::leave_trace(tx, &sei, &said)?;
        tx.execute(
            "UPDATE gates SET resolution_json=json_set(resolution_json,'$.told',?) WHERE id=?",
            (if works { "works" } else { "started" }, gate),
        )?;
    }
    Ok(())
}

/// The turn is one of `@sei`, and it has not asked for too much already.
fn sei(tx: &Transaction<'_>, turn: PhysicalSessionId) -> Result<String> {
    let bot = bots::speaking(tx, &turn.to_string())?;
    let its: bool = tx.query_row(
        "SELECT bot_role IS 'space_coordinator' FROM agents WHERE id=?",
        [&bot],
        |r| r.get(0),
    )?;
    match its {
        true => Ok(bot),
        false => Err(StoreError::CannotRun("only @sei keeps the Space in order")),
    }
}

fn room(tx: &Transaction<'_>) -> Result<()> {
    let open: i64 = tx.query_row(
        "SELECT count(*) FROM gates WHERE status='pending' AND coalesce(payload_json->'$.look',payload_json->'$.plan') IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    match open < OPEN {
        true => Ok(()),
        false => Err(StoreError::CannotRun(
            "the user has not answered what you asked already",
        )),
    }
}

pub(super) fn restart_asked(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    bot: AgentId,
) -> Result<()> {
    sei(tx, turn)?;
    restart(tx, &bot.to_string()).map_err(|e| match e {
        StoreError::Conflict => StoreError::CannotRun("a turn of this Bot is still open"),
        StoreError::Reconcile => StoreError::CannotRun(
            "nobody knows yet how something ended that it sent, so the user has to look at it",
        ),
        e => e,
    })
}

/// `@sei` suggests a new Bot, or another state of one.
pub(super) fn plan(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    plan: &BotPlan,
) -> Result<GateId> {
    let sei = sei(tx, turn)?;
    estop::refuse_new(tx, None)?;
    room(tx)?;
    let title = match plan {
        BotPlan::Create(draft) => {
            bots::fits(tx, draft)?;
            "@sei suggests a new Bot"
        }
        BotPlan::Choose { bot, .. } | BotPlan::Pause { bot } if bot.to_string() == sei => {
            return Err(StoreError::CannotRun("not for yourself"));
        }
        BotPlan::Choose { bot, .. } => {
            bots::view(tx, &bot.to_string())?;
            "@sei suggests what a Bot runs on"
        }
        BotPlan::Pause { bot } => {
            bots::view(tx, &bot.to_string())?;
            "@sei suggests to pause a Bot"
        }
    };
    ask(tx, &sei, title, json!({ "turn": turn, "plan": plan }))
}

/// The owner agreed to it.
pub(super) fn carry_out(tx: &Transaction<'_>, gate: &str, plan: BotPlan) -> Result<()> {
    let by = StoreCaller::Host;
    match plan {
        BotPlan::Create(mut draft) => {
            draft.idempotency_key = gate.to_owned();
            bots::create(tx, &by, &draft)?;
        }
        BotPlan::Choose { bot, choice } => {
            let change = sei_types::store::BotChange::Choose(choice);
            bots::change(tx, &by, None, gate, bot, &change, &[])?;
        }
        BotPlan::Pause { bot } => {
            let change = sei_types::store::BotChange::Pause;
            bots::change(tx, &by, None, gate, bot, &change, &[])?;
        }
    }
    Ok(())
}

/// `@sei` wants what went wrong with a Bot or a Session looked into. The owner gets the answer.
pub(super) fn look_into(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    about: AgentId,
    question: &str,
) -> Result<GateId> {
    sei(tx, turn)?;
    let question = question.trim();
    if question.is_empty() || question.len() > QUESTION {
        return Err(StoreError::CannotRun(
            "ask one question of at most 2000 bytes",
        ));
    }
    let about = about.to_string();
    let asked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM gates WHERE agent_id=? AND status='pending' AND payload_json->'$.look' IS NOT NULL)",
        [&about],
        |r| r.get(0),
    )?;
    if asked {
        return Err(StoreError::CannotRun(
            "that was asked already, and the user has the card",
        ));
    }
    room(tx)?;
    let look = json!({ "look": { "turn": turn, "question": question } });
    ask(tx, &about, "@sei had something looked into for you", look)
}

pub(super) fn ask(
    tx: &Transaction<'_>,
    agent: &str,
    title: &str,
    payload: serde_json::Value,
) -> Result<GateId> {
    let id: GateId = new_id("gat_");
    tx.execute(
        &format!(
            "INSERT INTO gates(id,agent_id,kind,triggered_by_role,title,payload_json,created_at)
             VALUES(?,?,'question','owner',?,?,{NOW})"
        ),
        (id.to_string(), agent, title, payload.to_string()),
    )?;
    Ok(id)
}

/// What nobody has looked into yet. Nothing during an emergency stop, or while `@sei` is paused.
pub(super) fn looks(db: &Connection) -> Result<Vec<LookInto>> {
    if estop::refuse_new(db, None).is_err() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, String, String)> = db
        .prepare_cached(
            "SELECT g.id,s.id,g.agent_id,g.payload_json->>'$.look.question' FROM gates g
             JOIN agents s ON s.bot_role='space_coordinator' AND s.paused_at IS NULL AND s.model_config_json<>'{}'
             WHERE g.status='pending' AND g.payload_json->>'$.look.question' IS NOT NULL
               AND coalesce(g.payload_json->'$.look.answer',g.payload_json->'$.look.failed') IS NULL ORDER BY g.created_at,g.id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(gate, sei, about, question)| {
            Ok(LookInto {
                gate_id: gate.parse().map_err(|_| StoreError::Reconcile)?,
                sei: sei.parse().map_err(|_| StoreError::Reconcile)?,
                about: about.parse().map_err(|_| StoreError::Reconcile)?,
                question,
            })
        })
        .collect()
}

/// Only the card gets the answer. Whoever erases something of that conversation erases it too.
pub(super) fn looked(
    tx: &Transaction<'_>,
    gate: GateId,
    answer: &std::result::Result<String, String>,
) -> Result<()> {
    let (key, text) = match answer {
        Ok(text) => ("$.look.answer", text),
        Err(why) => ("$.look.failed", why),
    };
    tx.execute(
        "UPDATE gates SET payload_json=json_set(payload_json,?2,?3) WHERE id=?1 AND status='pending' AND payload_json->'$.look' IS NOT NULL",
        (gate.to_string(), key, &text[..text.floor_char_boundary(ANSWER)]),
    )?;
    Ok(())
}

/// What `agent`, or its turn `turn`, said is erased. An answer may quote any part of the
/// conversation that it is about.
pub(super) fn forget(tx: &Transaction<'_>, agent: &str, turn: Option<&str>) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE gates SET status=iif(status='pending','cancelled',status),resolved_at=coalesce(resolved_at,{NOW}),
               payload_json=json_set(json_remove(payload_json,'$.look','$.plan'),'$.purged',json('true'))
             WHERE (payload_json->'$.look' IS NOT NULL AND (agent_id=?1 OR payload_json->>'$.look.turn'=?2))
                OR (payload_json->'$.plan' IS NOT NULL AND agent_id=?1 AND (?2 IS NULL OR payload_json->>'$.turn'=?2))"
        ),
        (agent, turn),
    )?;
    Ok(())
}
