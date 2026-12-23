//! What a Bot has to know again once its vendor replaced its conversation by a summary. Nobody can
//! tell what the summary left out, so what is still open is read anew and given with the next input.
use super::{Result, bots, branch::fact, feed, handoff, session};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{id::PhysicalSessionId, schema::ActorKind};
use serde_json::json;

/// Most entries of one kind, and most text of one, in bytes. `sei_board` shows the rest.
const MOST: usize = 20;
const EACH: usize = 500;
/// The latest instructions of the owner.
const SAID: i64 = 3;

/// A summary on the Bot's path has no reminder after it that the vendor confirmed to have.
const OWED: &str = "WITH path AS (
    SELECT e.seq,e.kind,e.physical_session_id,e.payload_json->>'$.state_key.name' AS name FROM agents a
    JOIN segment_paths p ON p.segment_id=a.head_segment_id
    JOIN timeline_events e ON e.segment_id=p.member_id AND e.stream_seq<=coalesce(p.end_seq,e.stream_seq)
    WHERE a.id=?1 AND e.kind IN ('compaction','context') AND e.codec=0 AND e.subagent_key IS NULL)
  SELECT EXISTS(SELECT 1 FROM path c WHERE c.kind='compaction' AND NOT EXISTS(
    SELECT 1 FROM path n WHERE n.kind='context' AND n.name='open-work' AND n.seq>c.seq
      AND (n.physical_session_id=?2 OR EXISTS(SELECT 1 FROM timeline_events v
        WHERE v.physical_session_id=n.physical_session_id AND v.kind='native.confirmed'))))";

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
    if handoff::is_command(input)
        || !tx.query_row(OWED, [&bot, &turn.to_string()], |r| r.get::<_, bool>(0))?
    {
        return Ok(None);
    }
    let list = |sql: &str| -> Result<Vec<String>> {
        let mut query = tx.prepare(sql)?;
        let lines = query.query_map([&bot], |r| r.get(0))?;
        Ok(lines.collect::<rusqlite::Result<_>>()?)
    };
    let mut all =
        "Sei, not the owner: your earlier conversation was replaced by a summary, which may \
                   have left things out. This is what is open now. It asks for nothing by itself."
            .to_owned();
    let cards = feed::cards(tx)?;
    let mut title = tx.prepare(&format!(
        "SELECT {} FROM work_items w WHERE id=? AND origin_role<>'owner'",
        bots::TITLE_FOR_BOT
    ))?;
    let mut waits = Vec::new();
    for card in cards {
        if card.lead.as_ref() == Some(&bot) && card.kind != "done" {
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
            "SELECT {}||' ('||w.id||')' FROM runs r JOIN work_items w ON w.id=r.task_id
             WHERE w.owner_agent_id=? AND r.outcome IS NULL ORDER BY r.admitted_at DESC,r.id DESC",
            bots::TITLE_FOR_BOT
        ))?,
    );
    section(
        &mut all,
        "Actions towards the outside whose result is not known yet, so never ask for them again",
        list(
            "SELECT f.action||' to '||f.destination||': '||f.state||' ('||f.operation_id||')' FROM effect_receipts f
             LEFT JOIN work_items w ON w.id=f.work_item_id LEFT JOIN agents a ON a.id=f.agent_id
             WHERE ?1 IN (w.owner_agent_id,a.id,a.parent_agent_id) AND f.state IN ('pending','sending','unknown') ORDER BY f.rowid DESC",
        )?,
    );
    let mut said = list(&format!(
        "SELECT e.payload_json->>'$.text' FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
         JOIN timeline_events e ON e.segment_id=p.member_id AND e.stream_seq<=coalesce(p.end_seq,e.stream_seq)
         JOIN agent_queue_items q ON q.input_event_id=e.id
         WHERE a.id=?1 AND q.origin_host=0 AND e.codec=0 AND e.payload_json->>'$.text'<>''
           AND e.physical_session_id<>a.active_physical_session_id ORDER BY e.seq DESC LIMIT {SAID}"
    ))?;
    said.reverse();
    section(&mut all, "What the owner said last, oldest first", said);
    // It holds for this moment only, so a new thread does not take it over as still in force.
    let mut note = fact(
        super::project::new_id("evt_"),
        ActorKind::System,
        json!({ "kind": "context", "payload_json": {
            "source": "sei", "privileged": false,
            "state_key": { "name": "open-work", "use": "retire" },
            "content_blocks": [{ "type": "text", "text": all }],
        }}),
    )?;
    note.physical_session_id = Some(turn);
    let bot = bot.parse().map_err(|_| super::StoreError::Reconcile)?;
    session::append(tx, session::head(tx, bot)?, vec![note])?;
    Ok(Some(all))
}
