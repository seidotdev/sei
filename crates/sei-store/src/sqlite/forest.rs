//! Who made whom. Each Session hangs at one event of the Agent that made it, for good. Who is in charge
//! of its work is a matter of the Task, and may change.
use super::{Result, StoreError, branch, project::new_id, session};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, EventId},
    schema::ActorKind,
    store::ExpectedHead,
};
use serde_json::{Value, json};

/// The Bot that the creators of the Agent `a` go back to.
pub(super) fn root(a: &str) -> String {
    format!(
        "(WITH RECURSIVE up(id) AS (SELECT iif({a}.kind='bot',{a}.id,iif({a}.legacy_isolated,NULL,{a}.parent_agent_id))
           UNION SELECT p.parent_agent_id FROM up JOIN agents p ON p.id=up.id WHERE p.kind='session' AND p.legacy_isolated=0)
         SELECT b.id FROM up JOIN agents b ON b.id=up.id WHERE b.kind='bot')"
    )
}

/// The Bot in charge of what the Agent `a` does: of the Task it works on, and else its root.
pub(super) fn lead(a: &str) -> String {
    format!(
        "coalesce((SELECT t.owner_agent_id FROM work_items t WHERE t.bound_agent_id={a}.id AND t.owner_agent_id IS NOT NULL
           ORDER BY t.active_agent_id IS {a}.id DESC,t.lifecycle='open' DESC,t.rowid DESC LIMIT 1),{})",
        root(a)
    )
}

/// Nothing goes on in a Session that nobody can prove the creator of.
pub(super) fn known(db: &Connection, agent: &str) -> Result<()> {
    match isolated(db, agent)? {
        true => Err(StoreError::CannotRun(
            "this Session is from before an upgrade and nothing says which Agent made it, so it can only be read; run its Task again, which gets a new one",
        )),
        false => Ok(()),
    }
}

pub(super) fn isolated(db: &Connection, agent: &str) -> Result<bool> {
    let mut query = db.prepare_cached("SELECT 1 FROM agents WHERE id=? AND legacy_isolated=1")?;
    Ok(query.exists([agent])?)
}

/// The place of a new Session.
pub(super) struct Place {
    pub parent: String,
    pub event: String,
    pub seq: i64,
    pub ordinal: i64,
}

/// Note in the history of `parent` that it has somebody do something.
pub(super) fn note(tx: &Transaction<'_>, parent: &str, mut what: Value) -> Result<EventId> {
    let parent: AgentId = parent.parse().map_err(|_| StoreError::Reconcile)?;
    let id: EventId = new_id("evt_");
    what["action"] = json!("dispatch");
    let fact = json!({ "kind": "branch.created", "payload_json": what });
    let fact = branch::fact(id, ActorKind::System, fact)?;
    session::append(tx, session::head(tx, parent)?, vec![fact])?;
    Ok(id)
}

/// Where a turn that saw its stream end at `seen` goes on: behind what the host noted right there
/// about whom it had do something. Anything else that came still refuses it. A batch that is sent
/// again finds the same place.
pub(super) fn behind(tx: &Transaction<'_>, seen: ExpectedHead) -> Result<ExpectedHead> {
    let noted: i64 = tx.query_row(
        "SELECT coalesce(min(e.stream_seq) FILTER (WHERE NOT (e.kind='branch.created' AND e.codec=0 AND e.actor_kind='system'
             AND coalesce(e.payload_json->>'$.action','')='dispatch'))-1,max(e.stream_seq),?2)-?2
         FROM timeline_events e WHERE e.segment_id=?1 AND e.stream_seq>?2",
        (seen.head_segment_id, seen.stream_seq),
        |r| r.get(0),
    )?;
    Ok(ExpectedHead {
        stream_seq: seen.stream_seq + noted,
        ..seen
    })
}

fn at(tx: &Transaction<'_>, parent: &str, event: &str) -> Result<Place> {
    Ok(tx.query_row(
        "SELECT e.seq,(SELECT coalesce(max(a.origin_ordinal)+1,0) FROM agents a WHERE a.origin_event_id=e.id)
         FROM timeline_events e WHERE e.id=?1 AND e.agent_id=?2",
        (event, parent),
        |r| {
            Ok(Place {
                parent: parent.to_owned(),
                event: event.to_owned(),
                seq: r.get(0)?,
                ordinal: r.get(1)?,
            })
        },
    )?)
}

/// Where a Session that `parent` makes for something new hangs.
pub(super) fn new(tx: &Transaction<'_>, parent: &str, what: Value) -> Result<Place> {
    let event = note(tx, parent, what)?;
    at(tx, parent, &event.to_string())
}

/// Where the Session of `task` hangs: with the one who asked for it, at the place where it did, and
/// else with `lead`. What went out together hangs at one place.
pub(super) fn of_task(
    tx: &Transaction<'_>,
    task: &str,
    batch: Option<&str>,
    lead: &str,
) -> Result<Place> {
    let asked: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT by_agent,asked_in FROM delegations WHERE work_item_id=?",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let what = json!({ "work_item_id": task, "batch": batch });
    match (asked, batch) {
        (Some((by, Some(event))), _) => return at(tx, &by, &event),
        (Some((by, None)), _) => return new(tx, &by, what),
        (None, Some(batch)) => {
            let known: Option<String> = tx
                .query_row(
                    "SELECT e.id FROM runs r JOIN agents a ON a.id=r.agent_id AND a.parent_agent_id=?2
                     JOIN timeline_events e ON e.id=a.origin_event_id AND e.codec=0 AND e.payload_json->>'$.batch'=?1
                     WHERE r.dispatch_batch_id=?1 LIMIT 1",
                    (batch, lead),
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(event) = known {
                return at(tx, lead, &event);
            }
        }
        (None, None) => {}
    }
    new(tx, lead, what)
}
