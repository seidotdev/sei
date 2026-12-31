//! What a Bot has to know again once its vendor replaced its conversation by a summary, or the owner
//! started it over. Nobody can tell what a summary left out, so what is still open is read anew and
//! given with the next input.
use super::{
    Result, bots,
    branch::fact,
    duties::{HELD, IN_VAIN},
    feed, handoff,
    project::{NOW, new_id},
    scope, session,
};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{id::PhysicalSessionId, schema::ActorKind};
use serde_json::json;

/// Most entries of one kind, and most text of one, in bytes. `sei_board` shows the rest.
const MOST: usize = 20;
const EACH: usize = 500;
/// The latest instructions of the owner.
const SAID: i64 = 3;

/// The last summary or new start on the Bot's path that has no reminder after it that the vendor
/// confirmed to have. A summary is one of a native session, and each scope has native sessions of its own.
const OWED: &str = "WITH path AS (
    SELECT e.seq,e.kind,e.physical_session_id,e.payload_json->>'$.state_key.name' AS name FROM agents a
    JOIN segment_paths p ON p.segment_id=a.head_segment_id
    JOIN timeline_events e ON e.segment_id=p.member_id AND e.stream_seq<=coalesce(p.end_seq,e.stream_seq)
    WHERE a.id=?1 AND e.kind IN ('compaction','context','context.reset') AND e.codec=0 AND e.subagent_key IS NULL
      AND (e.kind='context.reset' OR (SELECT scope_json FROM physical_sessions WHERE id=e.physical_session_id) IS ?3))
  SELECT max(c.kind='context.reset') FROM path c WHERE c.kind<>'context' AND NOT EXISTS(
    SELECT 1 FROM path n WHERE n.kind='context' AND n.name='open-work' AND n.seq>c.seq
      AND (n.physical_session_id=?2 OR EXISTS(SELECT 1 FROM timeline_events v
        WHERE v.physical_session_id=n.physical_session_id AND v.kind='native.confirmed')))";

fn section(all: &mut String, title: &str, lines: Vec<String>) {
    if lines.is_empty() {
        return;
    }
    all.push_str(&format!("\n\n{title}:"));
    for line in lines.iter().take(MOST) {
        let short = &line[..line.floor_char_boundary(EACH)];
        all.push_str(&format!("\n- {}", short.replace('\n', " ")));
    }
    if lines.len() > MOST {
        all.push_str(&format!("\n- and {} more", lines.len() - MOST));
    }
}

/// The reminder that goes in front of `input`, which is on record from here on.
pub(super) fn remind(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    input: &str,
) -> Result<Option<String>> {
    let bot = bots::speaking(tx, &turn.to_string())?;
    // Text in front of a command would make it plain text. The next input brings it along.
    if handoff::is_command(input) {
        return Ok(None);
    }
    let within = scope::of_turn(tx, &turn.to_string())?;
    let within = within.as_deref();
    let owed = tx.query_row(OWED, (&bot, &turn.to_string(), within), |r| r.get(0))?;
    let Some(started_over) = owed else {
        return due(tx, &bot, turn, within);
    };
    // Each line with the work that it is about.
    let list = |sql: &str| -> Result<Vec<String>> {
        let mut query = tx.prepare(sql)?;
        let rows = query.query_map([&bot], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        let mut lines = Vec::new();
        for row in rows {
            let (line, item) = row?;
            if shown(tx, within, item.as_deref())? {
                lines.push(line);
            }
        }
        Ok(lines)
    };
    let what = match started_over {
        true => "the owner started your conversation over, so you do not see what was said before",
        false => {
            "your earlier conversation was replaced by a summary, which may have left things out"
        }
    };
    let mut all = format!(
        "Sei, not the owner: {what}. This is what is open now. It asks for nothing by itself."
    );
    let cards = feed::cards(tx)?;
    let mut title = tx.prepare(&format!(
        "SELECT {} FROM work_items w WHERE id=? AND origin_role<>'owner'",
        bots::TITLE_FOR_BOT
    ))?;
    let mut waits = Vec::new();
    for card in cards {
        if card.lead.as_ref() == Some(&bot)
            && card.kind != "done"
            && shown(
                tx,
                within,
                card.work_item_id.as_deref().or(card.project_id.as_deref()),
            )?
        {
            let outside: Option<String> =
                (title.query_row([&card.work_item_id], |r| r.get(0))).optional()?;
            let title = outside.unwrap_or(card.title);
            waits.push(format!("{}: {title} ({})", card.kind, card.card_id));
        }
    }
    section(&mut all, "Waits for a person", waits);
    section(
        &mut all,
        "At work",
        list(&format!(
            "SELECT {}||' ('||w.id||')',w.id FROM runs r JOIN work_items w ON w.id=r.task_id
             WHERE w.owner_agent_id=? AND r.outcome IS NULL ORDER BY r.admitted_at DESC,r.id DESC",
            bots::TITLE_FOR_BOT
        ))?,
    );
    section(
        &mut all,
        "Came back to you, and you have not said what comes of it",
        list(&format!(
            "SELECT {}||' ('||w.id||')',w.id FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id
             WHERE d.lead_agent_id=? AND d.status='awaiting_fulfillment' GROUP BY w.id ORDER BY max(d.woken_at) DESC,w.id DESC",
            bots::TITLE_FOR_BOT
        ))?,
    );
    section(
        &mut all,
        "Actions towards the outside whose result is not known yet, so never ask for them again",
        list(&format!(
            "SELECT f.action||' to '||f.destination||': '||f.state||' ('||f.operation_id||')',coalesce(f.work_item_id,(SELECT t.id FROM work_items t WHERE t.bound_agent_id=f.agent_id LIMIT 1)) FROM effect_receipts f
             LEFT JOIN work_items w ON w.id=f.work_item_id LEFT JOIN agents a ON a.id=f.agent_id
             WHERE ?1 IN (w.owner_agent_id,a.id,{}) AND f.state IN ('pending','sending','unknown') ORDER BY f.rowid DESC",
            super::forest::lead("a")
        ))?,
    );
    let mut query = tx.prepare(&format!(
        "SELECT e.payload_json->>'$.text' FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
         JOIN timeline_events e ON e.segment_id=p.member_id AND e.stream_seq<=coalesce(p.end_seq,e.stream_seq)
         JOIN agent_queue_items q ON q.input_event_id=e.id
         WHERE a.id=?1 AND q.origin_host=0 AND e.codec=0 AND e.payload_json->>'$.text'<>''
           AND e.seq>a.context_reset_seq AND e.physical_session_id<>a.active_physical_session_id AND {} ORDER BY e.seq DESC LIMIT {SAID}",
        scope::held("e.physical_session_id", "?2")
    ))?;
    let said = query.query_map((&bot, within), |r| r.get(0))?;
    let mut said: Vec<String> = said.collect::<rusqlite::Result<_>>()?;
    said.reverse();
    section(&mut all, "What the owner said last, oldest first", said);
    on_record(tx, &bot, turn, "open-work", all).map(Some)
}

/// Whether a turn that knows of what is `within` may read a line about this work, or this project.
/// What is about neither is of the Bot itself.
fn shown(tx: &Transaction<'_>, within: Option<&str>, of: Option<&str>) -> Result<bool> {
    match (within, of) {
        (Some(within), Some(project)) if project.starts_with("prj_") => {
            let all: Vec<String> = serde_json::from_str(within)?;
            Ok(all.iter().any(|one| one == project))
        }
        (_, Some(item)) => scope::shows(tx, within, item),
        _ => Ok(true),
    }
}

/// One line for a turn that the owner started while something waits that came back to the Bot. It is
/// woken for that later, and could take it for forgotten or the owner's silence for a yes.
fn due(
    tx: &Transaction<'_>,
    bot: &str,
    turn: PhysicalSessionId,
    within: Option<&str>,
) -> Result<Option<String>> {
    let all: Vec<(String, String)> = tx
        .prepare_cached(&format!(
            "SELECT DISTINCT {},w.id FROM coordination_duties d JOIN work_items w ON w.id=d.work_item_id
             WHERE d.lead_agent_id=?1 AND d.status='awaiting_fulfillment' AND NOT {HELD} AND NOT {IN_VAIN}
               AND CASE WHEN d.admitted_ref IS NULL THEN d.next_delivery_at<={NOW}
                 ELSE EXISTS(SELECT 1 FROM agent_queue_items q WHERE q.id=d.admitted_ref AND q.status='pending') END
               AND NOT EXISTS(SELECT 1 FROM agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id
                 WHERE q.agent_id=?1 AND q.origin_host=1 AND e.physical_session_id=?2)
             ORDER BY d.woken_at,d.id",
            bots::TITLE_FOR_BOT
        ))?
        .query_map((bot, &turn.to_string()), |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if all.is_empty() {
        return Ok(None);
    }
    let mut titles = Vec::new();
    for (title, item) in &all {
        if scope::shows(tx, within, item)? {
            titles.push(title);
        }
    }
    let named = titles.iter().take(3);
    let named: Vec<_> = named
        .map(|t| t[..t.floor_char_boundary(100)].replace('\n', " "))
        .collect();
    let line = format!(
        "Sei, not the owner: something came back in {} of what you lead{}. You get a turn of your \
         own for that soon, so answer the owner first.",
        all.len(),
        match named.join("; ") {
            // It is all of other projects.
            named if named.is_empty() => named,
            named if all.len() > titles.len().min(3) => format!(" ({named}; …)"),
            named => format!(" ({named})"),
        },
    );
    on_record(tx, bot, turn, "due-work", line).map(Some)
}

/// It holds for this moment only, so a new native session does not take it over as still in force.
fn on_record(
    tx: &Transaction<'_>,
    bot: &str,
    turn: PhysicalSessionId,
    name: &str,
    text: String,
) -> Result<String> {
    let mut note = fact(
        new_id("evt_"),
        ActorKind::System,
        json!({ "kind": "context", "payload_json": {
            "source": "sei", "privileged": false,
            "state_key": { "name": name, "use": "retire" },
            "content_blocks": [{ "type": "text", "text": text }],
        }}),
    )?;
    note.physical_session_id = Some(turn);
    let bot = bot.parse().map_err(|_| super::StoreError::Reconcile)?;
    session::append(tx, session::head(tx, bot)?, vec![note])?;
    Ok(text)
}
