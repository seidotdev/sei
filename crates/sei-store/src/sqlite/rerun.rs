//! Go through a Session's history again as Sei did when it was written: the same bytes in the
//! same order, and the same decision about each run by the same rule. It needs only what is on
//! record, so it works just as well years later, without keys, a network or a harness.
use super::{Result, StoreError, StorePool, cold, replay, steps};
use rusqlite::{Transaction, types::ValueRef};
use sei_types::{
    event::Outcome,
    id::AgentId,
    store::{ReplayStore, StoreResult},
    trace::{Fault, Gap, Replay, Replayed, Verdict},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// What is known of one turn on the way.
#[derive(Default)]
struct Turn {
    told: Replayed,
    calls: HashMap<String, bool>,
    /// Some of it was purged, so what is not there proves nothing.
    torn: bool,
}

/// The place in one segment.
struct Place {
    segment: i64,
    at: i64,
    batch: i64,
    seq: i64,
}

fn rerun(tx: &Transaction<'_>, session: AgentId) -> Result<Replay> {
    let id = session.to_string();
    let mut all = Replay {
        session_id: session.into(),
        events: 0,
        digest: String::new(),
        verdict: Verdict::default(),
        turns: Vec::new(),
        gaps: Vec::new(),
        faults: Vec::new(),
    };
    let mut digest = Sha256::new();
    let mut turns: Vec<Turn> = Vec::new();
    let mut place: Option<Place> = None;
    let mut query = tx.prepare(
        "SELECT seq,id,segment_id,stream_seq,batch_end_stream_seq,kind,codec,payload_json,content_sha256,physical_session_id,
           occurred_at FROM agent_events WHERE agent_id=? ORDER BY segment_id,stream_seq",
    )?;
    let mut rows = query.query([&id])?;
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let fault = |all: &mut Replay, what: &str| {
            all.faults.push(Fault {
                at: seq,
                what: what.to_owned(),
            });
        };
        all.events += 1;
        let (kind, codec): (String, i64) = (row.get(5)?, row.get(6)?);
        let hash: String = row.get(8)?;
        for part in [
            row.get::<_, String>(1)?.as_str(),
            &kind,
            &hash,
            &row.get::<_, String>(10)?,
        ] {
            digest.update(part);
            digest.update([0]);
        }
        let (segment, at, batch): (i64, i64, i64) = (row.get(2)?, row.get(3)?, row.get(4)?);
        let before = place.take().filter(|before| before.segment == segment);
        let expected = before.as_ref().map_or(1, |before| before.at + 1);
        if at > expected {
            let from = before.as_ref().map_or(seq, |before| before.seq);
            gap(&mut all.gaps, from, seq, "missing");
        } else if at < expected || batch < at {
            fault(&mut all, "it is not in its place");
        } else if (before.as_ref()).is_some_and(|b| b.batch != batch && b.batch != b.at) {
            fault(&mut all, "what was written together before it broke off");
        }
        place = Some(Place {
            segment,
            at,
            batch,
            seq,
        });
        let of: Option<String> = row.get(9)?;
        let turn = of.map(|of| {
            let known = turns.iter().position(|turn| turn.told.turn == of);
            let known = known.unwrap_or_else(|| {
                turns.push(Turn {
                    told: Replayed {
                        turn: of,
                        events: [seq, seq],
                        ..Replayed::default()
                    },
                    ..Turn::default()
                });
                turns.len() - 1
            });
            turns[known].told.events[1] = seq;
            known
        });
        if codec == 254 {
            gap(&mut all.gaps, seq, seq, "purged");
            if let Some(turn) = turn {
                turns[turn].torn = true;
            }
            continue;
        }
        let payload = match row.get_ref(7)? {
            ValueRef::Text(text) => std::str::from_utf8(text).ok(),
            _ => None,
        };
        let payload = payload.and_then(|text| replay::checked_payload::<Value>(text, &hash).ok());
        let Some(payload) = payload else {
            fault(
                &mut all,
                "it does not hold what it held when it was written",
            );
            continue;
        };
        let Some(turn) = turn.map(|turn| &mut turns[turn]) else {
            continue;
        };
        let payload = match kind.as_str() {
            "execution.observed" => payload.get("observation").unwrap_or(&payload),
            _ => &payload,
        };
        let call = payload["tool_call_id"].as_str().unwrap_or_default();
        match kind.as_str() {
            "tool.call" => {
                turn.told.tool_calls += 1;
                turn.calls.insert(call.to_owned(), false);
            }
            "tool.result" => match turn.calls.get_mut(call) {
                Some(answered) => *answered = true,
                None if !turn.torn => fault(&mut all, "it answers a tool call that is not there"),
                None => {}
            },
            "execution.observed"
                if ["settled", "observation_lost", "reconciled"]
                    .iter()
                    .any(|p| payload["phase"] == *p) =>
            {
                let outcome: Option<Outcome> =
                    serde_json::from_value(payload["outcome"].clone()).unwrap_or_default();
                match payload["scope"].as_str() {
                    Some("turn") if payload["capture"]["source"] == "host" => {
                        turn.told.outcome = outcome;
                    }
                    Some("verification") => turn.told.check = outcome,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    // The outcome of a run is that of its last turn, and of the check after it.
    let mut runs = tx.prepare(
        "SELECT r.outcome,coalesce(json_type(r.definition_snapshot_json,'$.verify')='object',0),
           (SELECT u.attempt_id FROM usage_attempts u JOIN physical_sessions p ON p.id=u.attempt_id
              WHERE u.run_id=r.id ORDER BY p.ordinal DESC LIMIT 1)
         FROM runs r WHERE r.agent_id=? AND r.outcome IS NOT NULL ORDER BY r.admitted_at",
    )?;
    let runs = runs.query_map([&id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?))
    })?;
    for run in runs {
        let (recorded, checked, last): (String, bool, _) = run?;
        let turn = turns
            .iter_mut()
            .find(|turn| Some(&turn.told.turn) == last.as_ref());
        // A run that ended before a turn of it was sent left nothing to go by.
        let Some(turn) = turn else { continue };
        let Some(outcome) = turn.told.outcome else {
            if !turn.torn {
                all.faults.push(Fault {
                    at: turn.told.events[1],
                    what: "the run is over, but not its last turn".into(),
                });
            }
            continue;
        };
        if checked && turn.told.check.is_none() && turn.torn {
            continue;
        }
        let passed = turn.told.check == Some(Outcome::Succeeded);
        let decided = steps::phase(outcome, passed, checked);
        // What never became a turn of its own can still have been called off, or not sent.
        let same = match decided {
            "completed" | "cancelled" => recorded == decided,
            _ => recorded != "completed",
        };
        if !same {
            all.faults.push(Fault {
                at: turn.told.events[1],
                what: format!(
                    "the run is recorded as {recorded}, but its last turn makes it {decided}"
                ),
            });
        }
        turn.told.run = Some([decided.to_owned(), recorded]);
    }
    all.digest = format!("{:x}", digest.finalize());
    all.turns = turns.into_iter().map(|turn| turn.told).collect();
    all.verdict = match (all.faults.is_empty(), all.gaps.is_empty()) {
        (false, _) => Verdict::Different,
        (true, false) => Verdict::Incomplete,
        (true, true) => Verdict::Same,
    };
    Ok(all)
}

/// One more event that is not there. Neighbours are one gap.
fn gap(gaps: &mut Vec<Gap>, from: i64, to: i64, why: &str) {
    match gaps.last_mut() {
        Some(last) if last.why == why && from <= last.to + 1 => last.to = to,
        _ => gaps.push(Gap {
            from,
            to,
            why: why.to_owned(),
        }),
    }
}

impl ReplayStore for StorePool {
    async fn replay(&self, session: AgentId) -> StoreResult<Replay> {
        let pool = self.clone();
        blocking::unblock(move || {
            let known = "SELECT 1 FROM agents WHERE id=? AND deleted_at IS NULL";
            if !pool.read(|db| Ok(db.prepare(known)?.exists([session.to_string()])?))? {
                return Err(StoreError::Conflict);
            }
            cold::read(&pool, session, cold::Selection::All, |tx, _| {
                rerun(tx, session)
            })
        })
        .await
        .map_err(Into::into)
    }
}
