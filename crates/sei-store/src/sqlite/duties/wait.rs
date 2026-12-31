//! A lead can give up a duty only once the host can wake its successor.
use super::{
    DutyWait, FAILED, HELD, INCLUDING_WAITS, NOW, Result, StoreError, WaitOrigin, bots,
    canonical_content_sha256, escalate, follow, new_id, origins, session, wake,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sei_types::{
    id::{PhysicalSessionId, WorkItemId},
    store::{LookLater, Looking, StoreCaller, WaitFor, WaitView},
};
use serde_json::{Value, json};

/// Handed over by a Bot and stopped before it was dealt with.
pub(super) const STOPPED: &str = "origin_kind='handoff' AND suspended_reason IS NOT NULL
    AND status IN ('watching_batch','awaiting_fulfillment','escalated')";

/// Something that the user asked for and that nobody watches any more. A new lead may still take it up.
pub(super) const LOST: &str = "duty_kind='follow_up' AND origin_kind IN ('owner','device')
    AND suspended_reason IS NOT NULL AND suspended_reason<>'lead' AND status IN ('watching_batch','awaiting_fulfillment')";

/// The Task `w` is only there to keep a promise.
pub(in crate::sqlite) const PROMISE: (&str, &str) = (
    "w.work_refs_json->'$.promise' IS NOT NULL",
    "it only keeps in mind that you asked to be told of something, so there is nothing to run",
);

/// So often in a row a Bot looks at the same by itself before the user is asked, and so many it may
/// wait for at once in one Goal.
// shortcut: both are guesses; measure them in real use before they are changed.
const ROUNDS: i64 = 5;
const AT_ONCE: i64 = 20;
/// In bytes.
const ABOUT: usize = 200;

const BROKE: &str = "EXISTS(SELECT 1 FROM budget_ledgers b
    WHERE b.scope_kind='work_item' AND b.scope_id IN (WITH RECURSIVE up(id) AS (SELECT d.work_item_id UNION SELECT coalesce(x.parent_id,x.goal_id) FROM work_items x JOIN up ON x.id=up.id WHERE coalesce(x.parent_id,x.goal_id) IS NOT NULL) SELECT id FROM up) AND b.spent_microusd>=b.limit_microusd)";

/// What `d` looks at. A time or the end of the work names nothing but the work itself.
const OBJECT: &str = "CASE d.watch_json->>'$.condition.kind' WHEN 'event' THEN d.watch_json->>'$.condition.channel'||' '||(d.watch_json->>'$.condition.thread')
    WHEN 'workflow' THEN d.watch_json->>'$.condition.flow' ELSE '' END";

/// The message that told of the very thing that `d` waited for: the same event, or the same work or
/// workflow at the same time. One end of one thing is one fact, whoever waited for it.
pub(super) const TOLD: &str = "(SELECT o.fulfillment_ref FROM coordination_duties o JOIN timeline_events e ON e.id=o.fulfillment_ref AND e.codec<>254
    WHERE o.duty_kind='follow_up' AND o.id<>d.id AND o.status='fulfilled' AND o.fulfillment_kind='summary' AND o.matched_at=d.matched_at
      AND (o.lead_agent_id=d.lead_agent_id OR o.work_item_id=d.work_item_id)
      AND o.watch_json->>'$.condition.kind'=d.watch_json->>'$.condition.kind' AND o.watch_json->'$.came' IS d.watch_json->'$.came'
      AND CASE d.watch_json->>'$.condition.kind' WHEN 'event' THEN o.watch_json->>'$.condition.channel'=d.watch_json->>'$.condition.channel'
          AND o.watch_json->>'$.condition.thread'=d.watch_json->>'$.condition.thread' AND o.watch_json->>'$.condition.event'=d.watch_json->>'$.condition.event'
        WHEN 'completed' THEN o.work_item_id=d.work_item_id
        ELSE json_remove(o.watch_json->'$.condition','$.since')=json_remove(d.watch_json->'$.condition','$.since') END
    ORDER BY o.updated_at LIMIT 1)";

fn instant(value: &mut String) -> Result<()> {
    let at: jiff::Timestamp = value.parse().map_err(|_| StoreError::InvalidEvent)?;
    *value = format!("{at:.3}");
    if value.len() != 24 {
        return Err(StoreError::InvalidEvent);
    }
    Ok(())
}

fn normalize(wait: &mut DutyWait) -> Result<()> {
    instant(&mut wait.until)?;
    // EventView retains at most 200 bytes per field. Never match a truncated prefix.
    let valid = |s: &str| !s.trim().is_empty() && s.len() <= 196 && !s.contains(char::is_control);
    match &mut wait.condition {
        WaitFor::Time { at } => {
            instant(at)?;
            if *at > wait.until {
                return Err(StoreError::InvalidEvent);
            }
        }
        WaitFor::Event {
            since,
            thread,
            event,
            channel,
            result,
        } => {
            instant(since)?;
            let names = [&*channel, thread, event].into_iter().chain(&*result);
            if *since > wait.until || !names.into_iter().all(|s| valid(s)) {
                return Err(StoreError::InvalidEvent);
            }
        }
        WaitFor::Merged { link } if !valid(link) => return Err(StoreError::InvalidEvent),
        WaitFor::Workflow { flow } if !valid(flow) => return Err(StoreError::InvalidEvent),
        _ => {}
    }
    Ok(())
}

/// What a duty looks at, in column `at`.
fn watch(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Value> {
    let json: String = row.get(at)?;
    serde_json::from_str(&json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, Box::new(e))
    })
}

pub(super) fn handoff(
    tx: &Transaction<'_>,
    turn: &str,
    duty: &str,
    mut wait: DutyWait,
) -> Result<String> {
    normalize(&mut wait)?;
    let lead = bots::speaking(tx, turn)?;
    type Prior = (String, Option<String>, Option<String>, Option<Before>);
    let prior: Option<Prior> = tx.query_row(&format!(
        "SELECT d.work_item_id,d.fulfillment_ref,{FAILED},d.watch_json,d.origin_kind,d.origin_device_id,d.follow_up_round,d.matched_at FROM coordination_duties d
         WHERE {INCLUDING_WAITS} AND d.id=?3 AND d.duty_kind IN ('batch_fanin','exception','follow_up') AND d.read_at IS NOT NULL
           AND d.go_at IS NULL AND (d.fulfillment_kind IS NULL OR d.fulfillment_kind='wait')"),
        (&lead,turn,duty), |r| {
            let before = match r.get::<_, Option<String>>(3)? {
                None => None,
                Some(_) => Some(Before { watch: watch(r, 3)?, kind: r.get(4)?, device: r.get(5)?, round: r.get(6)?, matched: r.get(7)? }),
            };
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, before))
        }).optional()?;
    let (work, old, failed, before) = prior.ok_or(StoreError::CannotRun(
        "only what `waiting` in sei_board showed you in this turn can be handed over: one that came back and that you did not \
         name yet, and no check",
    ))?;
    if let Some(id) = old {
        let same = tx
            .prepare_cached(
                "SELECT 1 FROM coordination_duties d WHERE id=? AND duty_kind='follow_up'
            AND lead_agent_id=? AND watch_json->>'$.until'=? AND watch_json->'$.condition'=?
            AND suspended_reason IS NULL AND EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=d.id)",
            )?
            .exists((&id, &lead, &wait.until, json!(wait.condition).to_string()))?;
        return if same {
            Ok(id)
        } else {
            Err(StoreError::KeyConflict)
        };
    }
    let mut more = More {
        failed: failed.as_deref(),
        ..More::default()
    };
    let Some(before) = before else {
        let id = insert(tx, &work, "handoff", Some(&lead), None, more, &wait)?;
        follow(tx, duty, "wait", &id)?;
        return Ok(id);
    };
    // What was promised keeps its end and whom it was promised to, however often it is looked at.
    let until = before.watch["until"].as_str().unwrap_or_default();
    if wait.until.as_str() > until {
        return Err(StoreError::CannotRun(
            "this one cannot wait longer than it was to; once that is over, say how it is",
        ));
    }
    if let (WaitFor::Event { since, .. }, Some(matched)) = (&mut wait.condition, &before.matched) {
        // What woke you now does not wake you again.
        let matched: jiff::Timestamp = matched.parse().map_err(|_| StoreError::Reconcile)?;
        let after = matched + std::time::Duration::from_millis(1);
        *since = std::mem::take(since).max(format!("{after:.3}"));
    }
    if json!(wait.condition) == before.watch["condition"] {
        return Err(StoreError::CannotRun(
            "that has happened, or its time has come; wait for something else, or say how it is",
        ));
    }
    let bot = matches!(&*before.kind, "bot" | "handoff").then_some(lead.as_str());
    more.about = before.watch["about"].as_str();
    more.round = before.round + 1;
    let device = before.device.as_deref();
    let id = insert(tx, &work, &before.kind, bot, device, more, &wait)?;
    follow(tx, duty, "wait", &id)?;
    Ok(id)
}

/// A wait that came to its end, and may go on as another.
struct Before {
    watch: Value,
    kind: String,
    device: Option<String>,
    round: i64,
    matched: Option<String>,
}

/// Look at something later, on the word of the user or by itself.
pub(super) fn look_later(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    key: &str,
    asked: &LookLater,
) -> Result<Looking> {
    const METHOD: &str = "duty.look_later";
    let turn = turn.to_string();
    let bot = bots::speaking(tx, &turn)?;
    let about = asked.about.trim();
    if key.trim().is_empty()
        || about.is_empty()
        || about.len() > ABOUT
        || about.contains(char::is_control)
    {
        return Err(StoreError::CannotRun(
            "say in one line of 200 bytes at most what you look at",
        ));
    }
    let key = format!("{turn}:{key}");
    let digest = canonical_content_sha256(&serde_json::to_value(asked)?)?;
    if let Some(json) = session::prior_receipt(tx, &bot, &key, METHOD, &digest)? {
        return Ok(serde_json::from_str(&json)?);
    }
    let mut wait = asked.wait.clone();
    normalize(&mut wait)?;
    // Only Sei knows who said something in this turn, and on what.
    let by: Option<Option<String>> = tx
        .query_row(
            "SELECT q.origin_device_id FROM agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id
             WHERE q.agent_id=? AND q.origin_host=0 AND e.physical_session_id=? ORDER BY e.seq DESC LIMIT 1",
            (&bot, &turn),
            |r| r.get(0),
        )
        .optional()?;
    let (kind, device) = match (asked.asked, by) {
        (false, _) => ("bot", None),
        (true, Some(None)) => ("owner", None),
        (true, Some(device)) => ("device", device),
        (true, None) => {
            return Err(StoreError::CannotRun(
                "the user did not ask for anything in this turn; if you only go on with what they asked for before, hand \
                 that entry of `waiting` over with `wait` in sei_followed_up",
            ));
        }
    };
    let lead = (kind == "bot").then_some(bot.as_str());
    let work = match asked.work {
        Some(work) => work.to_string(),
        None if kind == "bot" => {
            return Err(StoreError::CannotRun(
                "by yourself you only look again at what a Goal of yours is for; name the Goal or one of its Tasks",
            ));
        }
        None => match promised(tx, &bot, asked, kind, &wait)? {
            Some(work) => work,
            None => promise(tx, &bot, &turn, asked, about)?,
        },
    };
    let own: Option<(bool, String)> = tx
        .query_row(
            "SELECT kind='goal' OR goal_id IS NOT NULL,coalesce(goal_id,id) FROM work_items
             WHERE id=? AND owner_agent_id=? AND lifecycle='open' AND cancel_at IS NULL AND execution_mode<>'wake_bot'",
            (&work, &bot),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (in_goal, goal) = own.ok_or(StoreError::CannotRun("you lead no such open work"))?;
    let mut more = More {
        about: Some(about),
        ..More::default()
    };
    if kind == "bot" {
        if !in_goal {
            return Err(StoreError::CannotRun(
                "that Task belongs to no Goal, so only what the user asked for can be looked at later",
            ));
        }
        let open: i64 = tx.query_row(
            "SELECT count(*) FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id
             WHERE ?1 IN (w.id,w.goal_id) AND d.duty_kind='follow_up' AND d.origin_kind='bot' AND d.suspended_reason IS NULL
               AND d.status IN ('watching_batch','awaiting_fulfillment','escalated')",
            [&goal],
            |r| r.get(0),
        )?;
        if open >= AT_ONCE {
            return Err(StoreError::CannotRun(
                "as much as may be waited for in this Goal is waited for already",
            ));
        }
        more.round = again(tx, &work, &wait)?;
    }
    let id = insert(tx, &work, kind, lead, device.as_deref(), more, &wait).map_err(|e| match e {
        StoreError::Fenced => StoreError::CannotRun(
            "you may not look at that: name a channel that `channels` in sei_board lists for the project of this work, \
             or something else that you can see",
        ),
        e => e,
    })?;
    let looking = tx.query_row(
        "SELECT id,work_item_id,watch_json->>'$.until',status='escalated' FROM coordination_duties WHERE id=?",
        [&id],
        |r| {
            Ok(Looking {
                duty_id: r.get(0)?,
                work_item_id: r.get(1)?,
                until: r.get(2)?,
                asks: r.get(3)?,
            })
        },
    )?;
    session::receipt(tx, &bot, &key, METHOD, &digest, &looking)?;
    Ok(looking)
}

/// How often in a row the Bot looked at the same for this work, with nothing coming of it.
fn again(tx: &Transaction<'_>, work: &str, wait: &DutyWait) -> Result<i64> {
    let object = match &wait.condition {
        WaitFor::Event {
            channel, thread, ..
        } => format!("{channel} {thread}"),
        WaitFor::Workflow { flow } => flow.clone(),
        _ => String::new(),
    };
    let last: Option<i64> = tx
        .query_row(
            &format!(
                "SELECT d.follow_up_round FROM coordination_duties d WHERE d.work_item_id=?1 AND d.duty_kind='follow_up' AND d.origin_kind='bot'
                   AND d.woken_at IS NOT NULL AND {OBJECT}=?2
                   AND NOT EXISTS(SELECT 1 FROM coordination_duties o WHERE o.work_item_id=?1 AND o.status='fulfilled'
                     AND o.fulfillment_kind IN ('dispatch','escalation') AND o.updated_at>=d.woken_at)
                 ORDER BY d.created_at DESC,d.id DESC LIMIT 1"
            ),
            (work, object),
            |r| r.get(0),
        )
        .optional()?;
    Ok(last.map_or(0, |round| round + 1))
}

/// Where the user asked for the same already.
fn promised(
    tx: &Transaction<'_>,
    bot: &str,
    asked: &LookLater,
    kind: &str,
    wait: &DutyWait,
) -> Result<Option<String>> {
    let found = tx.query_row(
        &format!(
            "SELECT w.id FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id WHERE {} AND d.lead_agent_id=? AND w.project_id=?
               AND d.origin_kind=? AND d.status='watching_batch' AND d.watch_json->'$.condition'=json(?) AND d.watch_json->>'$.until'=? LIMIT 1",
            PROMISE.0
        ),
        (bot, asked.project.map(|id| id.to_string()), kind, json!(wait.condition).to_string(), &wait.until),
        |r| r.get(0),
    );
    Ok(found.optional()?)
}

/// Work without a Goal and without a run, for what the user asked to be told of.
fn promise(
    tx: &Transaction<'_>,
    bot: &str,
    turn: &str,
    asked: &LookLater,
    about: &str,
) -> Result<String> {
    let project = asked.project.ok_or(StoreError::CannotRun(
        "name the project that it is about, since it is for no work of yours",
    ))?;
    let project = project.to_string();
    if !bots::allows(tx, bot, &project)? {
        return Err(StoreError::CannotRun(
            "this Bot does not work in that project",
        ));
    }
    let id: WorkItemId = new_id("wrk_");
    let id = id.to_string();
    tx.execute(
        &format!(
            "INSERT INTO work_items(id,kind,origin_role,owner_agent_id,project_id,title,plan_status,work_refs_json,created_at,updated_at)
             VALUES(?,'task','owner',?,?,?,'ready','{{\"promise\":true}}',{NOW},{NOW})"
        ),
        (&id, bot, &project, about),
    )?;
    super::super::results::begin(tx, &id)?;
    origins::suggested(tx, bot, turn, &id, &[])?;
    Ok(id)
}

/// Work that only kept a promise ends with it.
pub(super) fn kept(tx: &Transaction<'_>, duty: &str, how: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE work_items AS w SET lifecycle=?2,updated_at={NOW} WHERE w.id=(SELECT work_item_id FROM coordination_duties WHERE id=?1)
               AND w.lifecycle='open' AND {} AND NOT EXISTS(SELECT 1 FROM coordination_duties d WHERE d.work_item_id=w.id
                 AND d.status IN ('watching_batch','awaiting_fulfillment','escalated'))",
            PROMISE.0
        ),
        (duty, how),
    )?;
    Ok(())
}

/// The user said that a wait is not needed any more.
pub(super) fn unwatch(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    key: &str,
    duty: &str,
) -> Result<String> {
    const METHOD: &str = "duty.unwatch";
    let caller = session::caller_key(tx, caller)?;
    let digest = canonical_content_sha256(&json!(duty))?;
    if let Some(prior) = session::prior_receipt(tx, &caller, key, METHOD, &digest)? {
        return Ok(serde_json::from_str(&prior)?);
    }
    let work: Option<String> = tx
        .query_row(
            &format!(
                "UPDATE coordination_duties SET status='cancelled',admitted_ref=NULL,generation=generation+1,updated_at={NOW}
                 WHERE id=? AND duty_kind='follow_up' AND status IN ('watching_batch','awaiting_fulfillment','escalated') RETURNING work_item_id"
            ),
            [duty],
            |r| r.get(0),
        )
        .optional()?;
    let work = work.ok_or(StoreError::CannotRun("nobody waits for that any more"))?;
    kept(tx, duty, "archived")?;
    session::receipt(tx, &caller, key, METHOD, &digest, &work)?;
    Ok(work)
}

/// The user gave up the Task `id`. With one that only keeps a promise goes the promise.
pub(in crate::sqlite) fn given_up(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE coordination_duties SET status='cancelled',updated_at={NOW} WHERE duty_kind='follow_up'
               AND status IN ('watching_batch','awaiting_fulfillment','escalated')
               AND work_item_id=(SELECT w.id FROM work_items w WHERE w.id=? AND w.lifecycle='archived' AND {})",
            PROMISE.0
        ),
        [id],
    )?;
    Ok(())
}

/// What is waited for on behalf of `item`, or of the Tasks of a Goal, the next one first.
pub(in crate::sqlite) fn waits(db: &Connection, item: &str) -> Result<Vec<WaitView>> {
    let mut query = db.prepare_cached(
        "SELECT d.id,d.work_item_id,d.watch_json,d.origin_kind IN ('owner','device'),CASE
           WHEN d.status='escalated' THEN 'asks' WHEN d.suspended_reason IS NOT NULL THEN 'stopped'
           WHEN d.status='watching_batch' THEN 'waits' ELSE 'due' END
         FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id
         WHERE ?1 IN (w.id,w.goal_id) AND d.duty_kind='follow_up' AND d.status IN ('watching_batch','awaiting_fulfillment','escalated')
         ORDER BY d.next_delivery_at,d.id",
    )?;
    let rows = query.query_map([item], |r| {
        let watch = watch(r, 2)?;
        Ok(WaitView {
            duty_id: r.get(0)?,
            work_item_id: r.get(1)?,
            about: watch["about"].as_str().map(str::to_owned),
            condition: watch["condition"].clone(),
            until: watch["until"].as_str().unwrap_or_default().to_owned(),
            asked: r.get(3)?,
            state: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The user wants it to go on that nobody watches now. What came meanwhile counts.
pub(super) fn resume(tx: &Transaction<'_>, duty: &str) -> Result<()> {
    let (watch, matched, woken, broke): (Value, Option<String>, bool, bool) = tx.query_row(
        &format!("SELECT d.watch_json,d.matched_at,d.woken_at IS NOT NULL AND d.suspended_reason IS NULL,{BROKE} FROM coordination_duties d WHERE d.id=?"),
        [duty],
        |r| Ok((watch(r, 0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    if broke {
        return Err(StoreError::CannotRun(
            "the budget of this work is used up, so nobody can look; `sei tasks update` gives it more",
        ));
    }
    if woken {
        tx.execute(
            "UPDATE coordination_duties SET follow_up_round=0 WHERE id=?",
            [duty],
        )?;
        return wake(tx, duty, "somebody asked for it again");
    }
    let wait: DutyWait = serde_json::from_value(
        json!({ "condition": watch["condition"], "until": watch["until"] }),
    )?;
    let (came, next) = match matched {
        Some(at) => (Some((at, None)), None),
        None => {
            let came = seen(tx, &wait)?;
            let next = came.is_none().then(|| next(&wait).to_owned());
            (came, next)
        }
    };
    let (at, told) = came.unzip();
    tx.execute(
        &format!(
            "UPDATE coordination_duties SET status='watching_batch',suspended_reason=NULL,follow_up_round=0,generation=generation+1,
               origin_kind=iif(origin_kind='device' AND NOT EXISTS(SELECT 1 FROM paired_devices v WHERE v.id=origin_device_id
                 AND v.revoked_at IS NULL AND v.role='owner'),'owner',origin_kind),
               admitted_ref=NULL,read_at=NULL,go_at=NULL,fulfillment_kind=NULL,fulfillment_ref=NULL,deadline_at=NULL,left_ms=NULL,
               matched_at=?2,watch_json=iif(?3 IS NULL,watch_json,json_set(watch_json,'$.came',json(?3))),next_delivery_at=coalesce(?4,{NOW}),
               updated_at={NOW} WHERE id=?1"
        ),
        (duty, at, told.flatten(), next),
    )?;
    let allowed = tx
        .prepare_cached("SELECT 1 FROM allowed_waits WHERE id=?")?
        .exists([duty])?;
    match allowed {
        true => Ok(()),
        false => Err(StoreError::CannotRun(super::BLIND)),
    }
}

/// Whether the evidence for `duty`, whose turn said nothing, is as good as saying it: the Bot wanted
/// to look by itself, and what it waited for is something that Sei knows or was told of.
pub(super) fn nothing_new(tx: &Transaction<'_>, duty: &str, turn: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT json_object('looked_at',d.read_at,'turn',?2,'why',d.wake_reason,'condition',d.watch_json->'$.condition','matched_at',d.matched_at)
                 FROM coordination_duties d WHERE d.id=?1 AND d.duty_kind='follow_up' AND d.origin_kind='bot' AND {FAILED} IS NULL
                   AND (d.matched_at IS NOT NULL OR d.watch_json->>'$.condition.kind'<>'event') AND {}",
                super::QUIET
            ),
            (duty, turn),
            |r| r.get(0),
        )
        .optional()?)
}

/// The turn has told the user of `duty` how it was at its end. What came while it still wrote that
/// has to be told too.
pub(super) fn too_late(tx: &Transaction<'_>, duty: &str) -> Result<()> {
    let watch: Option<Value> = tx
        .query_row(
            "SELECT watch_json FROM coordination_duties WHERE id=? AND duty_kind='follow_up' AND status='fulfilled'
               AND origin_kind IN ('owner','device') AND matched_at IS NULL AND fulfillment_kind='summary'
               AND watch_json->>'$.condition.kind'='event'",
            [duty],
            |r| watch(r, 0),
        )
        .optional()?;
    let Some(watch) = watch else { return Ok(()) };
    let wait: DutyWait = serde_json::from_value(
        json!({ "condition": watch["condition"], "until": watch["until"] }),
    )?;
    if let Some((at, came)) = seen(tx, &wait)? {
        tx.execute(
            &format!(
                "UPDATE coordination_duties SET status='watching_batch',matched_at=?2,next_delivery_at={NOW},
                   watch_json=json_set(watch_json,'$.told',fulfillment_ref,'$.came',json(?3)),fulfillment_kind=NULL,fulfillment_ref=NULL WHERE id=?1"
            ),
            (duty, at, came),
        )?;
    }
    Ok(())
}

pub(super) fn register(
    tx: &Transaction<'_>,
    key: &str,
    work: &str,
    origin: WaitOrigin,
    mut wait: DutyWait,
) -> Result<String> {
    if key.trim().is_empty() || key.len() > 200 {
        return Err(StoreError::InvalidEvent);
    }
    normalize(&mut wait)?;
    let (kind, bot, device) = match origin {
        WaitOrigin::Owner(None) => ("owner", None, None),
        WaitOrigin::Owner(Some(id)) => ("device", None, Some(id.to_string())),
        WaitOrigin::Bot(id) => ("bot", Some(id.to_string()), None),
    };
    let caller = format!(
        "follow_up/{kind}/{}",
        bot.as_deref().or(device.as_deref()).unwrap_or_default()
    );
    let digest = canonical_content_sha256(&json!([work, wait]))?;
    let prior = tx
        .query_row(
            "SELECT payload_sha256,response_json FROM rpc_idempotency_receipts
        WHERE kind='task_submit' AND caller_key=? AND idempotency_key=?",
            (&caller, key),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((before, answer)) = prior {
        if before != digest {
            return Err(StoreError::KeyConflict);
        }
        let id: String = serde_json::from_str(&answer)?;
        check(tx, &id)?;
        if let Some(bot) = bot
            && !tx
                .prepare_cached("SELECT 1 FROM coordination_duties WHERE id=? AND lead_agent_id=?")?
                .exists((&id, bot))?
        {
            return Err(StoreError::Fenced);
        }
        return Ok(id);
    }
    let (by, device) = (bot.as_deref(), device.as_deref());
    let id = insert(tx, work, kind, by, device, More::default(), &wait)?;
    tx.execute("INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json)
        VALUES('task_submit',?,?,'duty.follow_up',?,'completed',?)",(&caller,key,digest,serde_json::to_string(&id)?))?;
    Ok(id)
}

fn check(tx: &Transaction<'_>, id: &str) -> Result<()> {
    if !tx.prepare_cached("SELECT 1 FROM allowed_waits a JOIN coordination_duties d ON d.id=a.id WHERE a.id=? AND d.suspended_reason IS NULL")?.exists([id])? {
        return Err(StoreError::Fenced);
    }
    Ok(())
}

#[derive(Default)]
struct More<'a> {
    /// The Task whose run failed.
    failed: Option<&'a str>,
    about: Option<&'a str>,
    /// How often in a row it was looked at before.
    round: i64,
}

fn next(wait: &DutyWait) -> &str {
    match &wait.condition {
        WaitFor::Time { at } => at,
        _ => &wait.until,
    }
}

/// When what `wait` is for happened, if Sei knows that it did, and what it was told of it.
fn seen(tx: &Transaction<'_>, wait: &DutyWait) -> Result<Option<(String, Option<String>)>> {
    let at = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, None));
    Ok(match &wait.condition {
        WaitFor::Event { channel, event, thread, since, result } => tx.query_row(
            &format!(
            "SELECT coalesce(response_json->>'$.happened',response_json->>'$.at'),
               json_object('at',response_json->>'$.at','happened',response_json->>'$.happened','result',response_json->>'$.result')
             FROM rpc_idempotency_receipts
             WHERE kind='webhook_replay' AND caller_key=?1 AND method='channel.message' AND expires_at>{NOW}
               AND response_json->'$.again' IS NULL
               AND seq>coalesce((SELECT filter_config_json->>'$.since' FROM connectors WHERE id=?1),0)
               AND response_json->>'$.thread'=?2 AND response_json->>'$.kind'=?3 AND (?6 IS NULL OR response_json->>'$.result'=?6)
               AND julianday(coalesce(response_json->>'$.happened',response_json->>'$.at')) BETWEEN julianday(?4) AND julianday(?5) ORDER BY seq LIMIT 1"),
            (channel, thread, event, since, &wait.until, result), |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?,
        WaitFor::Merged { link } => tx.query_row(
            "SELECT updated_at FROM external_links WHERE id=? AND state='merged' AND julianday(updated_at)<=julianday(?)",
            (link, &wait.until), at,
        ).optional()?,
        WaitFor::Workflow { flow } => tx.query_row(
            "SELECT updated_at FROM plugin_flows WHERE id=? AND phase IN ('done','ended') AND julianday(updated_at)<=julianday(?)",
            (flow, &wait.until), at,
        ).optional()?,
        _ => None,
    })
}

fn insert(
    tx: &Transaction<'_>,
    work: &str,
    kind: &str,
    bot: Option<&str>,
    device: Option<&str>,
    more: More<'_>,
    wait: &DutyWait,
) -> Result<String> {
    let (lead, project) = tx
        .query_row(
            &format!(
            "SELECT owner_agent_id,project_id FROM work_items
        WHERE id=?1 AND lifecycle='open' AND cancel_at IS NULL AND owner_agent_id IS NOT NULL AND project_id IS NOT NULL
        AND (?2 IS NULL OR owner_agent_id=?2) AND (?3<>'bot' OR kind='goal' OR goal_id IS NOT NULL)
        AND ?4>{NOW}"),
            (work, bot, kind, &wait.until),
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
        .ok_or(StoreError::CannotRun("a wait needs open work, a lead and a future deadline"))?;
    let mut watch = json!(wait);
    watch["project"] = json!(project);
    watch["recipient"] = json!("current_lead");
    watch["action"] = json!(if matches!(kind, "owner" | "device") {
        "notify_owner"
    } else {
        "recheck"
    });
    watch["actor"] = json!(bot);
    // Waiting does not repair what failed, so that is still asked for afterwards.
    if let Some(failed) = more.failed {
        watch["failed"] = json!(failed);
    }
    let fingerprint = canonical_content_sha256(&json!([work, kind, device, watch]))?;
    if let Some(id)=tx.query_row("SELECT id FROM coordination_duties WHERE watch_key=? AND duty_kind='follow_up' AND status IN ('watching_batch','awaiting_fulfillment','escalated')",
        [&fingerprint], |r|r.get::<_,String>(0)).optional()? {
        check(tx,&id)?;
        return Ok(id);
    }

    // Look back in the same write transaction that installs the watch.
    let (matched, came) = seen(tx, wait)?.unzip();
    if let Some(came) = came.flatten() {
        watch["came"] = serde_json::from_str(&came)?;
    }
    if let Some(about) = more.about {
        watch["about"] = json!(about);
    }
    let id = format!("dty_{}", ulid::Ulid::generate());
    tx.execute(&format!("INSERT INTO coordination_duties
        (id,work_item_id,batch_id,duty_kind,lead_agent_id,status,created_at,updated_at,trigger_key,watch_json,watch_key,
         origin_kind,origin_device_id,next_delivery_at,matched_at,follow_up_round)
        VALUES(?1,?2,?1,'follow_up',?3,'watching_batch',{NOW},{NOW},'wait/'||?1,?4,?5,?6,?7,iif(?9 IS NULL,?8,{NOW}),?9,?10)"),
        params![id,work,lead,watch.to_string(),fingerprint,kind,device,next(wait),matched,more.round])?;
    check(tx, &id)?;
    if more.round >= ROUNDS {
        let ask = vec![(id.clone(), work.to_owned(), lead)];
        escalate(
            tx,
            ask,
            "A Bot wants to look at the same again, after it did so several times",
        )?;
    }
    Ok(id)
}

/// The user heard of it after they had asked for this too, so it is not said a second time.
fn heard(tx: &Transaction<'_>) -> Result<()> {
    let heard: Vec<(String, String)> = tx
        .prepare_cached(&format!(
            "SELECT id,by FROM (SELECT d.id AS id,d.created_at AS asked,{TOLD} AS by FROM coordination_duties d
               WHERE d.duty_kind='follow_up' AND d.origin_kind IN ('owner','device') AND d.matched_at IS NOT NULL AND d.suspended_reason IS NULL
                 AND d.watch_json->>'$.told' IS NULL AND (d.status='watching_batch' OR (d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL)))
             WHERE by IS NOT NULL AND asked<=(SELECT occurred_at FROM timeline_events WHERE id=by)"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (duty, by) in heard {
        follow(tx, &duty, "summary", &by)?;
    }
    Ok(())
}

pub(super) fn due(tx: &Transaction<'_>) -> Result<()> {
    heard(tx)?;
    tx.execute("UPDATE coordination_duties AS d SET suspended_reason='authority',admitted_ref=NULL,generation=generation+1
        WHERE duty_kind='follow_up' AND status='awaiting_fulfillment' AND suspended_reason IS NULL
          AND NOT EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=d.id)",[])?;
    let rows = tx
        .prepare_cached(&format!(
        "SELECT id,CASE WHEN watch_json->>'$.told' IS NOT NULL THEN 'follow_up_late'
           WHEN matched_at IS NOT NULL OR watch_json->>'$.condition.kind'='time' THEN 'follow_up_hit' ELSE 'follow_up_due' END,EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=d.id)
         FROM coordination_duties d WHERE duty_kind='follow_up' AND status='watching_batch'
           AND suspended_reason IS NULL AND next_delivery_at<={NOW} ORDER BY next_delivery_at LIMIT 64"))?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, why, allowed) in rows {
        if allowed {
            wake(tx, &id, &why)?;
        } else {
            tx.execute("UPDATE coordination_duties SET suspended_reason='authority',generation=generation+1 WHERE id=?",[id])?;
        }
    }
    give_back(tx)?;
    // The user asked for these, so they do not end without a word. Once: they are not waited for then.
    type Row = (String, String, String);
    let some = |which: &str| -> Result<Vec<Row>> {
        let sql = format!(
            "SELECT d.id,d.work_item_id,d.lead_agent_id FROM coordination_duties d WHERE {which}"
        );
        let mut query = tx.prepare_cached(&sql)?;
        let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let gone = some(&format!("{LOST} AND suspended_reason='device'"))?;
    escalate(
        tx,
        gone,
        "What you asked to be told of stopped, since the device you asked on is not yours any more",
    )?;
    let blind = some(LOST)?;
    escalate(
        tx,
        blind,
        "What you asked to be told of stopped, since its Bot may not look at it any more",
    )?;
    let broke = some(&format!(
        "d.duty_kind='follow_up' AND d.status='awaiting_fulfillment' AND d.admitted_ref IS NULL AND {BROKE}"
    ))?;
    escalate(
        tx,
        broke,
        "The budget of this work is used up, so its Bot does not look at what it waited for",
    )?;
    // It must not hear any more of a project that it does not work in, so a person decides.
    let strangers = tx
        .prepare_cached(&format!(
            "SELECT d.id,d.work_item_id,d.lead_agent_id FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id
             WHERE d.status='awaiting_fulfillment' AND d.duty_kind IN ('batch_fanin','exception') AND d.lead_agent_id=w.owner_agent_id
               AND w.project_id IS NOT NULL AND {} AND NOT {HELD}",
            bots::UNBOUND.0
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    escalate(
        tx,
        strangers,
        "The Bot in charge does not work in this project any more",
    )
}

/// Nobody will hear of what these waited for any more, so whoever leads the work now has to follow up
/// on it again. If that Bot cannot, a person is asked in the end, as for any other duty.
fn give_back(tx: &Transaction<'_>) -> Result<()> {
    let handed = "SELECT id FROM coordination_duties WHERE ";
    let handed: Vec<(String, String, String)> = tx
        .prepare_cached(&format!(
            "SELECT o.id,coalesce(w.owner_agent_id,o.lead_agent_id),o.fulfillment_ref FROM coordination_duties o JOIN work_items w ON w.id=o.work_item_id
             WHERE o.fulfillment_kind='wait' AND o.fulfillment_ref IN ({handed}{STOPPED})
               AND w.lifecycle IN ('open','parked')"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (duty, lead, wait) in handed {
        tx.execute(
            "UPDATE coordination_duties SET lead_agent_id=? WHERE id=?",
            (lead, &duty),
        )?;
        let why = format!("what it waited for cannot be watched any more ({wait})");
        wake(tx, &duty, &why)?;
    }
    tx.execute(
        &format!(
            "UPDATE coordination_duties SET status='cancelled',updated_at={NOW} WHERE {STOPPED}"
        ),
        [],
    )?;
    Ok(())
}
