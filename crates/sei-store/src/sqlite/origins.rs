//! What work goes back to: what somebody said to a Bot, other work, or something outside. The words
//! that a Task repeats are part of its objective, so whoever may read the Task reads them there. To
//! read the message itself still needs the right to that conversation.
use super::{Result, StoreError, bots, project::NOW, wording};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{EventId, PhysicalSessionId, WorkItemId},
    store::{Origin, PurgedInput, Wording},
};

/// Longest single quotation in bytes, and how many one call names.
const QUOTE: usize = 2000;
const QUOTES: usize = 5;
/// How far back from one piece of work to another is looked.
const DEEP: usize = 20;
const ERASED: &str = "> (erased)";

/// The Task `w` went by words that were erased, and nobody changed it since.
pub(super) const GONE: (&str, &str) = (
    "EXISTS(SELECT 1 FROM work_origins o WHERE o.work_item_id=w.id AND o.gone_revision=w.revision)",
    "it repeated something you said that was erased since; change the Task so that it says what is needed now",
);

/// What a person said, as events `e` of the conversation of the Bot `?1`.
const SAID: &str =
    "e.agent_id=?1 AND e.kind='message.user' AND e.actor_kind='user' AND e.codec<>254";

/// As the objective repeats it.
fn block(quote: &str) -> String {
    let lines: Vec<String> = quote.lines().map(|line| format!("> {line}")).collect();
    lines.join("\n")
}

fn record(
    tx: &Transaction<'_>,
    item: &str,
    (kind, of): (&str, Option<&str>),
    bot: Option<&str>,
    began: bool,
    quote: Option<&str>,
) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO work_origins(work_item_id,kind,ref,agent_id,began,quote,created_at)
             SELECT ?1,?2,?3,?4,?5,?6,{NOW} WHERE NOT EXISTS(SELECT 1 FROM work_origins
               WHERE work_item_id=?1 AND kind=?2 AND ref IS ?3 AND quote IS ?6)"
        ),
        (item, kind, of, bot, began, quote),
    )?;
    Ok(())
}

/// What `item` was made for, if that is not what somebody said.
pub(super) fn made_for(
    tx: &Transaction<'_>,
    item: &str,
    kind: &str,
    of: Option<&str>,
) -> Result<()> {
    record(tx, item, (kind, of), None, true, None)
}

/// It is not a person who asks for `item`, although it was made in the way that a person makes one.
pub(super) fn instead(tx: &Transaction<'_>, item: &str, kind: &str, of: &str) -> Result<()> {
    tx.execute("DELETE FROM work_origins WHERE work_item_id=?", [item])?;
    made_for(tx, item, kind, Some(of))
}

/// `item` has text of `from`, and with it goes back to the words that this repeats.
pub(super) fn inherit(tx: &Transaction<'_>, item: &str, from: &str) -> Result<()> {
    let rows: Vec<(String, String, String, bool)> = tx
        .prepare(
            "SELECT o.ref,o.agent_id,o.quote,o.began FROM work_origins o
             WHERE o.work_item_id=? AND o.quote IS NOT NULL ORDER BY o.id",
        )?
        .query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let text: Option<String> = tx.query_row(
        "SELECT objective_md FROM work_items WHERE id=?",
        [item],
        |r| r.get(0),
    )?;
    let text = text.unwrap_or_default();
    for (event, bot, quote, _) in rows.iter().filter(|row| text.contains(&block(&row.2))) {
        record(
            tx,
            item,
            ("message", Some(event)),
            Some(bot),
            false,
            Some(quote),
        )?;
    }
    Ok(())
}

/// Where in the Bot's conversation a person said exactly this, the last time if more than once.
fn find(tx: &Transaction<'_>, bot: &str, turn: Option<&str>, quote: &str) -> Result<String> {
    let found: Option<String> = tx
        .query_row(
            &format!(
                "SELECT e.id FROM timeline_events e WHERE {SAID} AND (?2 IS NULL OR e.physical_session_id=?2)
                   AND e.codec=0 AND instr(e.payload_json->>'$.text',?3)>0 ORDER BY e.seq DESC LIMIT 1"
            ),
            (bot, turn, quote),
            |r| r.get(0),
        )
        .optional()?;
    found.ok_or(StoreError::CannotRun(match turn {
        Some(_) => "the user did not say that in this turn; repeat it word for word",
        None => "the user did not say that here; repeat it word for word",
    }))
}

fn checked(quotes: &[String]) -> Result<Vec<&str>> {
    let quotes: Vec<&str> = quotes.iter().map(|quote| quote.trim()).collect();
    let odd = |quote: &&str| quote.is_empty() || quote.len() > QUOTE;
    if quotes.len() > QUOTES || quotes.iter().any(odd) {
        return Err(StoreError::CannotRun(
            "quote at most 5 things that the user said, of 2000 bytes at most each",
        ));
    }
    Ok(quotes)
}

/// The objective together with these words of the user.
pub(super) fn with(objective: Option<&str>, quotes: &[String]) -> Result<Option<String>> {
    let quotes = checked(quotes)?;
    let mut text = objective.unwrap_or_default().to_owned();
    for quote in quotes {
        let block = block(quote);
        if !text.contains(&block) {
            let gap = if text.is_empty() { "" } else { "\n\n" };
            text.push_str(&format!("{gap}In the user's own words:\n{block}"));
        }
    }
    if text.len() > bots::TEXT {
        return Err(StoreError::CannotRun(
            "that is more text than a Task may have",
        ));
    }
    Ok(Some(text).filter(|text| !text.is_empty()))
}

/// The Bot suggests `item` in this turn. What it quotes first is what the user asked for with it. If
/// it quotes nothing, that is what the user said in this turn, and in a turn that nobody but Sei
/// started, the work that the Bot was woken for.
pub(super) fn suggested(
    tx: &Transaction<'_>,
    bot: &str,
    turn: &str,
    item: &str,
    quotes: &[String],
) -> Result<()> {
    let mut began = true;
    for quote in checked(quotes)? {
        let event = find(tx, bot, None, quote)?;
        record(
            tx,
            item,
            ("message", Some(&event)),
            Some(bot),
            began,
            Some(quote),
        )?;
        began = false;
    }
    for event in said_in(tx, bot, turn)? {
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_origins WHERE work_item_id=? AND ref=?)",
            (item, &event),
            |r| r.get(0),
        )?;
        if !known {
            record(tx, item, ("message", Some(&event)), Some(bot), began, None)?;
        }
        began = false;
    }
    // One that came back is what this goes on from. Of several nobody can tell.
    let came: Vec<String> = super::duties::read_in(tx, bot, turn)?;
    let only = began && came.len() == 1;
    for from in &came {
        record(tx, item, ("work", Some(from)), None, only, None)?;
    }
    Ok(())
}

fn said_in(tx: &Transaction<'_>, bot: &str, turn: &str) -> Result<Vec<String>> {
    let mut query = tx.prepare_cached(&format!(
        "SELECT e.id FROM timeline_events e WHERE {SAID} AND e.physical_session_id=?2 ORDER BY e.seq"
    ))?;
    let ids = query.query_map([bot, turn], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Whatever the user said in this turn is about `item` too.
pub(super) fn also(tx: &Transaction<'_>, bot: &str, turn: &str, item: &str) -> Result<()> {
    for event in said_in(tx, bot, turn)? {
        record(tx, item, ("message", Some(&event)), Some(bot), false, None)?;
    }
    Ok(())
}

/// Add to a Task what the user has just said about it. It counts from its next run on.
pub(super) fn add(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    task: WorkItemId,
    quotes: &[String],
) -> Result<()> {
    let (turn, item) = (turn.to_string(), task.to_string());
    let bot = bots::speaking(tx, &turn)?;
    let of: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT project_id,objective_md FROM work_items WHERE id=? AND owner_agent_id=?
               AND kind='task' AND execution_mode<>'wake_bot'",
            (&item, &bot),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (project, objective) = of.ok_or(StoreError::CannotRun("you lead no such Task"))?;
    if !bots::allows(tx, &bot, &project)? {
        return Err(StoreError::CannotRun(
            "this Bot does not work in that project",
        ));
    }
    if quotes.is_empty() {
        return Err(StoreError::CannotRun("quote what the user said about it"));
    }
    let mut found = Vec::new();
    for quote in checked(quotes)? {
        found.push((find(tx, &bot, Some(&turn), quote)?, quote));
    }
    let objective = with(objective.as_deref(), quotes)?;
    let new = Wording {
        objective,
        ..Wording::default()
    };
    wording::edit(tx, &item, &new)?;
    for (event, quote) in found {
        record(
            tx,
            &item,
            ("message", Some(&event)),
            Some(&bot),
            false,
            Some(quote),
        )?;
    }
    Ok(())
}

fn origins(db: &Connection, item: &str) -> Result<Vec<Origin>> {
    let mut query = db.prepare_cached(
        "SELECT kind,ref,agent_id,began,quote,gone_revision IS NOT NULL OR EXISTS(
           SELECT 1 FROM timeline_events e WHERE o.kind='message' AND e.id=o.ref AND e.codec=254)
         FROM work_origins o WHERE work_item_id=? ORDER BY began DESC,id",
    )?;
    let rows = query.query_map([item], |r| {
        Ok(Origin {
            kind: r.get(0)?,
            of: r.get(1)?,
            session_id: r
                .get::<_, Option<String>>(2)?
                .and_then(|id| id.parse().ok()),
            began: r.get(3)?,
            quote: r.get(4)?,
            erased: r.get(5)?,
            through: None,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What the work goes back to, also through the work that it came of. Nothing means that nobody knows.
pub(super) fn of(db: &Connection, item: &str) -> Result<Vec<Origin>> {
    let mut all = origins(db, item)?;
    let mut at = all.clone();
    let mut seen = vec![item.to_owned()];
    while let Some(next) = at.iter().position(|one| one.kind == "work" && one.began) {
        let Some(from) = at.swap_remove(next).of else {
            continue;
        };
        if seen.contains(&from) || seen.len() > DEEP {
            continue;
        }
        for mut one in origins(db, &from)? {
            at.push(one.clone());
            one.through = Some(from.clone());
            all.push(one);
        }
        seen.push(from);
    }
    Ok(all)
}

/// All work that goes back to this message, also through other work.
pub(super) fn from_message(db: &Connection, event: EventId) -> Result<Vec<String>> {
    let mut query = db.prepare(
        "WITH RECURSIVE down(id) AS (SELECT work_item_id FROM work_origins WHERE kind='message' AND ref=?
           UNION SELECT o.work_item_id FROM down JOIN work_origins o ON o.kind='work' AND o.began=1 AND o.ref=down.id)
         SELECT id FROM down",
    )?;
    let ids = query.query_map([event.to_string()], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// The quotations of a message, each with the Task that repeats it.
fn quoted(tx: &Transaction<'_>, event: &str) -> Result<Vec<(String, String)>> {
    let mut query = tx.prepare(
        "SELECT work_item_id,quote FROM work_origins WHERE kind='message' AND ref=? AND quote IS NOT NULL",
    )?;
    let rows = query.query_map([event], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The events that hold a quotation of this one: what agents were given to work on, and how the Bot
/// passed it on.
pub(super) fn copies(tx: &Transaction<'_>, event: &str) -> Result<Vec<PurgedInput>> {
    let mut ids = Vec::<String>::new();
    for (item, quote) in quoted(tx, event)? {
        ids.extend(
            tx.prepare_cached(
                "SELECT k.response_json->>'$.session.prompt_event_id' FROM runs r
                 JOIN rpc_idempotency_receipts k ON k.kind='run_lifetime' AND k.response_json->>'$.run_id'=r.id
                 WHERE r.task_id=?1 AND instr(r.definition_snapshot_json->>'$.objective',?2)>0",
            )?
            .query_map((&item, block(&quote)), |r| r.get::<_, Option<String>>(0))?
            .filter_map(std::result::Result::transpose)
            .collect::<rusqlite::Result<Vec<_>>>()?,
        );
        // A harness gives what it asks for as JSON, or as text that is JSON.
        let inside = |text: &str| -> Result<String> {
            let text = serde_json::to_string(text)?;
            Ok(text[1..text.len() - 1].to_owned())
        };
        let once = inside(&quote)?;
        ids.extend(
            tx.prepare_cached(
                "SELECT e.id FROM timeline_events e JOIN timeline_events o ON o.id=?1 AND e.agent_id=o.agent_id AND e.seq>o.seq
                 WHERE e.kind='tool.call' AND e.codec=0
                   AND (instr(e.payload_json,'sei_propose_task')>0 OR instr(e.payload_json,'sei_add_to_task')>0)
                   AND (instr(e.payload_json,?2)>0 OR instr(e.payload_json,?3)>0)",
            )?
            .query_map((event, &once, inside(&once)?), |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    ids.sort_unstable();
    ids.dedup();
    let mut found = Vec::new();
    for id in ids {
        type Row = (String, String, i64, i64, bool);
        let row: Option<Row> = tx
            .query_row(
                "SELECT e.agent_id,g.segment_uuid,e.stream_seq,e.seq,EXISTS(SELECT 1 FROM session_seals l
                   WHERE l.segment_id=e.segment_id AND e.seq BETWEEN l.first_seq AND l.last_seq AND l.purged_at IS NULL)
                 FROM timeline_events e JOIN segments g ON g.segment_id=e.segment_id WHERE e.id=? AND e.codec<>254",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((writer, segment, stream_seq, seq, archived)) = row else {
            continue;
        };
        if archived {
            return Err(StoreError::Refused(format!(
                "the archived Session {writer} was given what this message says; purge that Session first"
            )));
        }
        let own = |_| StoreError::Reconcile;
        found.push(PurgedInput {
            event_id: id.parse().map_err(|_| StoreError::Reconcile)?,
            writer: writer.parse().map_err(own)?,
            segment,
            stream_seq,
            seq,
        });
    }
    Ok(found)
}

/// The message is erased. What repeats it loses those words, and goes on only once somebody said
/// what counts instead.
pub(super) fn forget(tx: &Transaction<'_>, event: &str) -> Result<()> {
    for (item, quote) in quoted(tx, event)? {
        tx.execute(
            &format!(
                "UPDATE work_items SET objective_md=replace(objective_md,?2,?3),revision=revision+1,updated_at={NOW}
                 WHERE id=?1 AND instr(objective_md,?2)>0"
            ),
            (&item, block(&quote), ERASED),
        )?;
        let lost = tx.changes() > 0;
        // What it was told before it was changed is kept with each run.
        tx.execute(
            "UPDATE runs SET definition_snapshot_json='{\"purged\":true}' WHERE task_id=?1
               AND instr(definition_snapshot_json->>'$.objective',?2)>0",
            (&item, block(&quote)),
        )?;
        tx.execute(
            "UPDATE work_origins SET quote=NULL,gone_revision=iif(?4,(SELECT revision FROM work_items WHERE id=?1),gone_revision)
             WHERE work_item_id=?1 AND ref=?2 AND quote=?3",
            (&item, event, &quote, lost),
        )?;
        // Two quotations of one message: the later change is the one that counts for both.
        tx.execute(
            "UPDATE work_origins SET gone_revision=(SELECT revision FROM work_items WHERE id=?1)
             WHERE work_item_id=?1 AND ref=?2 AND gone_revision IS NOT NULL",
            (&item, event),
        )?;
    }
    Ok(())
}
