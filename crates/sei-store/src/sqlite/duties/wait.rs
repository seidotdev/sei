//! A lead can give up a duty only once the host can wake its successor.
use super::{
    DutyWait, FAILED, HELD, INCLUDING_WAITS, NOW, Result, StoreError, WaitOrigin, bots,
    canonical_content_sha256, escalate, follow, wake,
};
use rusqlite::{OptionalExtension, Transaction, params};
use sei_types::store::WaitFor;
use serde_json::json;

/// Handed over by a Bot and stopped before it was dealt with.
pub(super) const STOPPED: &str = "origin_kind='handoff' AND suspended_reason IS NOT NULL
    AND status IN ('watching_batch','awaiting_fulfillment','escalated')";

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
        } => {
            instant(since)?;
            if *since > wait.until || ![channel, thread, event].iter().all(|s| valid(s)) {
                return Err(StoreError::InvalidEvent);
            }
        }
        WaitFor::Merged { link } if !valid(link) => return Err(StoreError::InvalidEvent),
        WaitFor::Workflow { flow } if !valid(flow) => return Err(StoreError::InvalidEvent),
        _ => {}
    }
    Ok(())
}

pub(super) fn handoff(
    tx: &Transaction<'_>,
    turn: &str,
    duty: &str,
    mut wait: DutyWait,
) -> Result<String> {
    normalize(&mut wait)?;
    let lead = bots::speaking(tx, turn)?;
    let prior = tx.query_row(&format!(
        "SELECT d.work_item_id,d.fulfillment_ref,{FAILED} FROM coordination_duties d
         WHERE {INCLUDING_WAITS} AND d.id=?3 AND d.duty_kind IN ('batch_fanin','exception') AND d.read_at IS NOT NULL
           AND d.go_at IS NULL AND (d.fulfillment_kind IS NULL OR d.fulfillment_kind='wait')"),
        (&lead,turn,duty), |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?))).optional()?;
    let (work, old, failed) = prior.ok_or(StoreError::CannotRun(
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
    let failed = failed.as_deref();
    let id = insert(tx, &work, "handoff", Some(&lead), None, failed, &wait)?;
    follow(tx, duty, "wait", &id)?;
    Ok(id)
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
    let id = insert(tx, work, kind, by, device, None, &wait)?;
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

fn insert(
    tx: &Transaction<'_>,
    work: &str,
    kind: &str,
    bot: Option<&str>,
    device: Option<&str>,
    failed: Option<&str>,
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
    if let Some(failed) = failed {
        watch["failed"] = json!(failed);
    }
    let fingerprint = canonical_content_sha256(&json!([work, kind, device, watch]))?;
    if let Some(id)=tx.query_row("SELECT id FROM coordination_duties WHERE watch_key=? AND duty_kind='follow_up' AND status IN ('watching_batch','awaiting_fulfillment','escalated')",
        [&fingerprint], |r|r.get::<_,String>(0)).optional()? {
        check(tx,&id)?;
        return Ok(id);
    }

    // Look back in the same write transaction that installs the watch.
    let matched: Option<String> = match &wait.condition {
        WaitFor::Event { channel, event, thread, since } => tx.query_row(
            &format!(
            "SELECT response_json->>'$.at' FROM rpc_idempotency_receipts
             WHERE kind='webhook_replay' AND caller_key=?1 AND method='channel.message' AND expires_at>{NOW}
               AND response_json->'$.again' IS NULL
               AND julianday(response_json->>'$.at')>=coalesce((SELECT julianday(filter_config_json->>'$.since') FROM connectors WHERE id=?1),0)
               AND response_json->>'$.thread'=?2 AND response_json->>'$.kind'=?3
               AND julianday(response_json->>'$.at') BETWEEN julianday(?4) AND julianday(?5) ORDER BY seq LIMIT 1"),
            (channel, thread, event, since, &wait.until), |r| r.get(0),
        ).optional()?,
        WaitFor::Merged { link } => tx.query_row(
            "SELECT updated_at FROM external_links WHERE id=? AND state='merged' AND julianday(updated_at)<=julianday(?)",
            (link, &wait.until), |r| r.get(0),
        ).optional()?,
        WaitFor::Workflow { flow } => tx.query_row(
            "SELECT updated_at FROM plugin_flows WHERE id=? AND phase IN ('done','ended') AND julianday(updated_at)<=julianday(?)",
            (flow, &wait.until), |r| r.get(0),
        ).optional()?,
        _ => None,
    };
    let next = match &wait.condition {
        WaitFor::Time { at } => at,
        _ => &wait.until,
    };
    let id = format!("dty_{}", ulid::Ulid::generate());
    tx.execute(&format!("INSERT INTO coordination_duties
        (id,work_item_id,batch_id,duty_kind,lead_agent_id,status,created_at,updated_at,trigger_key,watch_json,watch_key,
         origin_kind,origin_device_id,next_delivery_at,matched_at)
        VALUES(?1,?2,?1,'follow_up',?3,'watching_batch',{NOW},{NOW},'wait/'||?1,?4,?5,?6,?7,iif(?9 IS NULL,?8,{NOW}),?9)"),
        params![id,work,lead,watch.to_string(),fingerprint,kind,device,next,matched])?;
    check(tx, &id)?;
    Ok(id)
}

pub(super) fn due(tx: &Transaction<'_>) -> Result<()> {
    tx.execute("UPDATE coordination_duties AS d SET suspended_reason='authority',admitted_ref=NULL,generation=generation+1
        WHERE duty_kind='follow_up' AND status='awaiting_fulfillment' AND suspended_reason IS NULL
          AND NOT EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=d.id)",[])?;
    let rows = tx
        .prepare_cached(&format!(
        "SELECT id,matched_at IS NOT NULL OR watch_json->>'$.condition.kind'='time',EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=d.id)
         FROM coordination_duties d WHERE duty_kind='follow_up' AND status='watching_batch'
           AND suspended_reason IS NULL AND next_delivery_at<={NOW} ORDER BY next_delivery_at LIMIT 64"))?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, hit, allowed) in rows {
        if allowed {
            wake(
                tx,
                &id,
                if hit {
                    "follow_up_hit"
                } else {
                    "follow_up_due"
                },
            )?;
        } else {
            tx.execute("UPDATE coordination_duties SET suspended_reason='authority',generation=generation+1 WHERE id=?",[id])?;
        }
    }
    give_back(tx)?;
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
