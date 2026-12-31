//! What a run or turn took, put together from what is on record anyway: the queue, runs, vendor
//! sessions, the usage ledger and the times of tool calls. Nothing is stored for it, so it is the
//! same after a restart and counts nothing twice.
use super::{
    Result, StoreError, StorePool,
    session::{self, OBSERVED},
};
use rusqlite::{Connection, OptionalExtension};
use sei_types::{
    store::{StoreResult, TraceStore},
    trace::{Span, Trace, Used, span_id, trace_id},
};
use std::collections::HashMap;

/// Most tool calls of one turn that are listed.
const TOOLS: usize = 500;

const MS: &str = "CAST(round(unixepoch({},'subsec')*1000) AS INTEGER)";

fn ms(column: &str) -> String {
    MS.replace("{}", column)
}

/// The columns are the same for the whole ledger, whoever asks.
fn spent(r: &rusqlite::Row<'_>, from: usize) -> rusqlite::Result<(Used, Option<[i64; 2]>)> {
    let used = Used {
        input_tokens: r.get(from)?,
        cached_tokens: r.get(from + 1)?,
        output_tokens: r.get(from + 2)?,
        cost_microusd: r.get(from + 3)?,
    };
    let calls: (Option<i64>, Option<i64>) = (r.get(from + 4)?, r.get(from + 5)?);
    Ok((
        used,
        calls.0.zip(calls.1).map(|(all, failed)| [all, failed]),
    ))
}

const SPENT: &str =
    "u.input_tokens,u.cached_tokens,u.output_tokens,u.cost_microusd,u.calls,u.calls_failed";

struct Turn {
    id: String,
    run: Option<String>,
    span: Span,
    model_ms: Option<i64>,
    waited_ms: Option<i64>,
}

fn turns(db: &Connection, session: &str, run: Option<&str>, limit: u32) -> Result<Vec<Turn>> {
    let mut query = db.prepare(&format!(
        "SELECT p.id,coalesce(u.run_id,(SELECT r.id FROM runs r WHERE r.agent_id=p.agent_id
             AND CASE WHEN r.outcome IS NULL THEN p.status IN ('delivering','active') ELSE p.created_at BETWEEN r.admitted_at AND r.ended_at END
             ORDER BY r.admitted_at DESC LIMIT 1)) AS run,
           p.provider||coalesce(':'||coalesce(u.model,p.model),''),{},
           CASE WHEN p.status IN ('delivering','active') THEN NULL ELSE {} END,p.status,u.model_ms,u.calls_waited_ms,{SPENT}
         FROM physical_sessions p LEFT JOIN usage_attempts u ON u.attempt_id=p.id
         WHERE p.agent_id=?1 AND (?2 IS NULL OR run=?2) ORDER BY p.ordinal DESC LIMIT ?3",
        ms("p.created_at"),
        ms("coalesce(u.occurred_at,p.updated_at)"),
    ))?;
    let rows = query.query_map((session, run, limit), |r| {
        let id: String = r.get(0)?;
        let status: String = r.get(5)?;
        let (used, calls) = spent(r, 8)?;
        Ok(Turn {
            run: r.get(1)?,
            model_ms: r.get(6)?,
            waited_ms: r.get(7)?,
            span: Span {
                span_id: span_id(&id),
                kind: "turn".into(),
                name: r.get(2)?,
                start_ms: r.get(3)?,
                end_ms: r.get(4)?,
                outcome: match status.as_str() {
                    "delivering" | "active" => None,
                    status => Some(ended(status == "failed")),
                },
                used: (used != Used::default()).then_some(used),
                calls,
                ..Span::default()
            },
            id,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What is on record of the turns in the history, each turn's by its ID.
#[derive(Default)]
struct Did {
    asked_ms: Option<i64>,
    outcome: Option<String>,
    tools: Vec<Span>,
    /// Where each open call is in `tools`.
    open: HashMap<String, usize>,
}

/// One pass over the Session. Which turn an event is of has no index, and needs none here.
fn history(db: &Connection, session: &str, turns: &[Turn]) -> Result<HashMap<String, Did>> {
    let mut all: HashMap<String, Did> = (turns.iter())
        .map(|turn| (turn.id.clone(), Did::default()))
        .collect();
    let mut events = db.prepare(&format!(
        "SELECT e.physical_session_id,e.kind,e.id,{},e.payload_json->>'$.tool_call_id',e.payload_json->>'$.tool_name',e.payload_json->>'$.is_error',
           {OBSERVED}->>'$.outcome',{OBSERVED}->>'$.scope'='turn' AND {OBSERVED}->>'$.capture.source'='host',
           (SELECT {} FROM agent_queue_items q WHERE q.input_event_id=e.id)
         FROM agent_events e WHERE e.agent_id=? AND e.codec=0 AND e.kind IN ('tool.call','tool.result','message.user','execution.observed')
         ORDER BY e.seq",
        ms("e.occurred_at"),
        ms("q.created_at"),
    ))?;
    let mut events = events.query([session])?;
    while let Some(event) = events.next()? {
        let of: Option<String> = event.get(0)?;
        let Some((turn, did)) = of.and_then(|of| all.get_mut(&of).map(|did| (of, did))) else {
            continue;
        };
        let (kind, at): (String, i64) = (event.get(1)?, event.get(3)?);
        let call: String = event.get::<_, Option<String>>(4)?.unwrap_or_default();
        match kind.as_str() {
            "message.user" => did.asked_ms = did.asked_ms.or(event.get(9)?),
            "tool.call" if did.tools.len() < TOOLS => {
                did.open.insert(call, did.tools.len());
                did.tools.push(Span {
                    span_id: span_id(&event.get::<_, String>(2)?),
                    parent_id: Some(span_id(&turn)),
                    kind: "tool".into(),
                    name: event.get(5)?,
                    start_ms: at,
                    ..Span::default()
                });
            }
            "tool.result" => {
                if let Some(tool) = did.open.remove(&call) {
                    let failed = event.get::<_, Option<bool>>(6)? == Some(true);
                    did.tools[tool].end_ms = Some(at);
                    did.tools[tool].outcome = Some(ended(failed));
                }
            }
            "execution.observed" if event.get::<_, Option<bool>>(8)? == Some(true) => {
                did.outcome = event.get(7)?;
            }
            _ => {}
        }
    }
    Ok(all)
}

fn ended(failed: bool) -> String {
    if failed { "failed" } else { "ended" }.into()
}

/// What there is of one turn, below its own span.
fn within(turn: &Turn, did: Did, spans: &mut Vec<Span>) {
    let own = &turn.span;
    let child = |kind: &str, start_ms, end_ms| Span {
        span_id: span_id(&format!("{}/{kind}", turn.id)),
        parent_id: Some(own.span_id.clone()),
        kind: kind.into(),
        start_ms,
        end_ms: Some(end_ms),
        ..Span::default()
    };
    if let Some(asked) = did.asked_ms.filter(|asked| *asked < own.start_ms) {
        spans.push(Span {
            parent_id: own.parent_id.clone(),
            ..child("wait", asked, own.start_ms)
        });
    }
    // Where the time went, one after the other: how it was really mixed is not on record.
    if let Some(took) = turn.model_ms {
        let model = child("model", own.start_ms, own.start_ms + took);
        if let Some(waited) = turn.waited_ms {
            spans.push(Span {
                parent_id: Some(model.span_id.clone()),
                calls: own.calls,
                ..child("proxy", own.start_ms, own.start_ms + waited)
            });
        }
        spans.push(model);
    }
    spans.extend(did.tools);
}

/// Calls to a model beside the turns, for this Session or its Task.
fn beside(db: &Connection, session: &str, task: Option<&str>) -> Result<Vec<Span>> {
    let mut query = db.prepare(&format!(
        "SELECT u.attempt_id,u.purpose,u.provider||':'||u.model,{},coalesce(u.model_ms,0),{SPENT} FROM usage_attempts u
         WHERE u.purpose<>'turn' AND (u.agent_id=?1 OR u.work_item_id=?2) ORDER BY u.occurred_at",
        ms("u.occurred_at")
    ))?;
    let rows = query.query_map((session, task), |r| {
        let (id, end, took): (String, i64, i64) = (r.get(0)?, r.get(3)?, r.get(4)?);
        let (used, calls) = spent(r, 5)?;
        Ok(Span {
            span_id: span_id(&id),
            kind: r.get(1)?,
            name: r.get(2)?,
            start_ms: end - took,
            end_ms: Some(end),
            used: Some(used),
            calls,
            ..Span::default()
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn traces(db: &Connection, of: &str, limit: u32) -> Result<Vec<Trace>> {
    let found: Option<(String, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT a.id,coalesce((SELECT task_id FROM runs WHERE id=?1),
                 (SELECT id FROM work_items WHERE active_agent_id=a.id OR bound_agent_id=a.id ORDER BY active_agent_id IS a.id DESC,rowid DESC LIMIT 1)),(SELECT id FROM runs WHERE id=?1)
             FROM agents a WHERE a.id=coalesce((SELECT agent_id FROM runs WHERE id=?1),
                 (SELECT coalesce(active_agent_id,bound_agent_id) FROM work_items WHERE id=?1),?1)",
            [of],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (session, task, run) = found.ok_or(StoreError::CannotRun(
        "nothing ran under that ID; name a run, a Task or a Session",
    ))?;
    let archived = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_seals WHERE agent_id=?)",
        [&session],
        |r| r.get(0),
    )?;
    let mut all: Vec<Trace> = Vec::new();
    let turns = turns(db, &session, run.as_deref(), limit.saturating_mul(8))?;
    let mut history = history(db, &session, &turns)?;
    for mut turn in turns {
        let of = turn.run.as_deref().unwrap_or(&turn.id).to_owned();
        let same = all
            .last()
            .is_some_and(|last| last.trace_id == trace_id(&of));
        if !same {
            if all.len() >= limit as usize {
                break;
            }
            let mut spans = Vec::new();
            if let Some(run) = &turn.run {
                spans.push(db.query_row(
                    &format!(
                        "SELECT {},{},outcome FROM runs WHERE id=?",
                        ms("admitted_at"),
                        ms("ended_at")
                    ),
                    [run],
                    |r| {
                        Ok(Span {
                            span_id: span_id(run),
                            kind: "run".into(),
                            start_ms: r.get(0)?,
                            end_ms: r.get(1)?,
                            outcome: r.get(2)?,
                            ..Span::default()
                        })
                    },
                )?);
            }
            all.push(Trace {
                trace_id: trace_id(&of),
                session_id: session::of(&session)?,
                work_item_id: task.clone(),
                run_id: turn.run.clone(),
                spans,
                archived,
            });
        }
        let trace = all.last_mut().ok_or(StoreError::Reconcile)?;
        turn.span.parent_id = turn.run.as_deref().map(span_id);
        let mut did = history.remove(&turn.id).unwrap_or_default();
        if let Some(outcome) = did.outcome.take().filter(|_| turn.span.outcome.is_some()) {
            turn.span.outcome = Some(outcome);
        }
        within(&turn, did, &mut trace.spans);
        trace.spans.push(turn.span);
    }
    for mut call in beside(db, &session, task.as_deref())? {
        let of = |trace: &&mut Trace| {
            let run = trace.spans.first().filter(|span| span.kind == "run");
            run.is_some_and(|run| Some(run.start_ms) <= call.end_ms)
        };
        // Newest first, so it is the run that it came during or after.
        if let Some(trace) = all.iter_mut().find(of) {
            call.parent_id = trace.spans.first().map(|run| run.span_id.clone());
            trace.spans.push(call);
        } else if run.is_none() && all.len() < limit as usize {
            all.push(Trace {
                trace_id: trace_id(&call.span_id),
                session_id: session::of(&session)?,
                work_item_id: task.clone(),
                run_id: None,
                spans: vec![call],
                archived: false,
            });
        }
    }
    for trace in &mut all {
        trace
            .spans
            .sort_by_key(|span| (span.start_ms, span.kind != "run"));
    }
    Ok(all)
}

fn spent_after(db: &Connection, after: i64, limit: u32) -> Result<Vec<(i64, Trace)>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT u.rowid,u.attempt_id,u.agent_id,u.work_item_id,u.run_id,u.purpose,u.provider||':'||u.model,
           coalesce({},{}-coalesce(u.model_ms,0)),{},(SELECT {OBSERVED}->>'$.outcome' FROM timeline_events e WHERE e.physical_session_id=u.attempt_id AND e.kind='execution.observed'
              AND {OBSERVED}->>'$.scope'='turn' AND {OBSERVED}->>'$.capture.source'='host' ORDER BY e.seq DESC LIMIT 1),{SPENT}
         FROM usage_attempts u LEFT JOIN physical_sessions p ON p.id=u.attempt_id WHERE u.rowid>? ORDER BY u.rowid LIMIT ?",
        ms("p.created_at"),
        ms("u.occurred_at"),
        ms("u.occurred_at"),
    ))?;
    let mut ended_with = db.prepare_cached(&format!(
        "SELECT {},{},r.outcome FROM runs r JOIN physical_sessions p ON p.id=?2 WHERE r.id=?1 AND r.outcome IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM physical_sessions n WHERE n.agent_id=p.agent_id AND n.ordinal>p.ordinal AND n.created_at<=r.ended_at)",
        ms("r.admitted_at"),
        ms("r.ended_at"),
    ))?;
    let rows = query.query_map((after, limit), |r| {
        let (id, run): (String, Option<String>) = (r.get(1)?, r.get(4)?);
        let (used, calls) = spent(r, 10)?;
        let outcome: Option<String> = r.get(9)?;
        let trace = Trace {
            trace_id: trace_id(run.as_deref().unwrap_or(&id)),
            session_id: session::named(&r.get::<_, String>(2)?)
                .ok_or(rusqlite::Error::InvalidQuery)?,
            work_item_id: r.get(3)?,
            spans: vec![Span {
                span_id: span_id(&id),
                parent_id: run.as_deref().map(span_id),
                kind: r.get(5)?,
                name: r.get(6)?,
                start_ms: r.get(7)?,
                end_ms: r.get(8)?,
                outcome: Some(outcome.unwrap_or_else(|| "ended".into())),
                used: Some(used),
                calls,
            }],
            run_id: run,
            archived: false,
        };
        Ok((r.get(0)?, id, trace))
    })?;
    let mut all = Vec::new();
    for row in rows {
        let (at, turn, mut trace): (i64, String, Trace) = row?;
        if let Some(run) = &trace.run_id {
            let ended = ended_with.query_row((run, &turn), |r| {
                Ok(Span {
                    span_id: span_id(run),
                    kind: "run".into(),
                    start_ms: r.get(0)?,
                    end_ms: Some(r.get(1)?),
                    outcome: Some(r.get(2)?),
                    ..Span::default()
                })
            });
            trace.spans.extend(ended.optional()?);
        }
        all.push((at, trace));
    }
    Ok(all)
}

impl TraceStore for StorePool {
    async fn traces(&self, of: &str, limit: u32) -> StoreResult<Vec<Trace>> {
        let of = of.to_owned();
        self.reading(move |db| traces(db, &of, limit)).await
    }

    async fn spent_last(&self) -> StoreResult<i64> {
        // Rows are never deleted, so their numbers only grow.
        let last = "SELECT coalesce(max(rowid),0) FROM usage_attempts";
        self.reading(move |db| Ok(db.query_row(last, [], |r| r.get(0))?))
            .await
    }

    async fn spent_after(&self, after: i64, limit: u32) -> StoreResult<Vec<(i64, Trace)>> {
        self.reading(move |db| spent_after(db, after, limit)).await
    }
}
