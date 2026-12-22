//! Reading what a Session said and did. The model's tools, the RPC methods and the CLI all come
//! through here, so each gets the same and no more than that.
use crate::daemon::error;
use sei_store::{BlobStore, TimelineStore, sqlite::StorePool};
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{AgentId, EventId},
    store::{DiaryQuery, SliceReader},
};
use serde_json::{Value, json};
use std::num::NonZeroU32;

/// Most text of one event a single answer holds.
const MOST: usize = 16 * 1024;
const MOST_LINES: u64 = 400;
/// Longest part of a found line that is shown.
const MOST_OF_LINE: usize = 400;

fn invalid(message: &str) -> SeiError {
    error(ErrorCode::InvalidParams, message)
}

/// A day, in the one form that also compares as text.
pub fn day(params: &Value, key: &str) -> Result<Option<jiff::civil::Date>, SeiError> {
    match &params[key] {
        Value::Null => Ok(None),
        given => given
            .as_str()
            .and_then(|text| {
                let day: jiff::civil::Date = text.parse().ok()?;
                (day.to_string() == text).then_some(day)
            })
            .map(Some)
            .ok_or_else(|| invalid(&format!("{key} is not a date like 2026-01-31"))),
    }
}

fn number(params: &Value, key: &str) -> Result<Option<i64>, SeiError> {
    match &params[key] {
        Value::Null => Ok(None),
        given => (given.as_i64().filter(|n| *n >= 0))
            .map(Some)
            .ok_or_else(|| invalid(&format!("{key} must be a whole number, 0 or more"))),
    }
}

fn text<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, SeiError> {
    match &params[key] {
        Value::Null => Ok(None),
        given => (given.as_str().map(Some)).ok_or_else(|| invalid(&format!("{key} must be text"))),
    }
}

/// Whose diary: a model names none, and may only name its own.
fn source(own: Option<AgentId>, params: &Value) -> Result<AgentId, SeiError> {
    let named = text(params, "agent_id")?;
    let named = named
        .map(|id| id.parse::<AgentId>().map_err(|_| invalid("agent_id")))
        .transpose()?;
    match (own, named) {
        (Some(own), Some(named)) if named != own => Err(error(
            ErrorCode::ScopeForbidden,
            "only this Session's own diary can be read",
        )),
        (Some(own), _) => Ok(own),
        (None, Some(named)) => Ok(named),
        (None, None) => Err(invalid("agent_id is required")),
    }
}

/// A page of summaries, newest first. `own` is set for a model: the Session it belongs to.
pub async fn read(
    store: &StorePool,
    reader: SliceReader,
    own: Option<AgentId>,
    zone: &str,
    params: &Value,
) -> Result<Value, SeiError> {
    let source = source(own, params)?;
    let zone = jiff::tz::TimeZone::get(zone).unwrap_or(jiff::tz::TimeZone::UTC);
    let start = |day: jiff::civil::Date| {
        day.to_zoned_datetime(zone.clone())
            .map(|at| at.timestamp().as_second())
            .map_err(|_| invalid("that day is out of range"))
    };
    let after_last = day(params, "date_to")?
        .map(|day| day.tomorrow().map_err(|_| invalid("date_to is too late")))
        .transpose()?;
    let words: Vec<String> = (text(params, "query")?.unwrap_or_default())
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if words.len() > 16 || words.iter().any(|word| word.len() > 256) {
        return Err(invalid("query takes up to 16 words"));
    }
    let query = DiaryQuery {
        source,
        task: None,
        subagent_key: None,
        after_seq: number(params, "after_seq")?,
        before_seq: number(params, "before_seq")?,
        from_unix_seconds: day(params, "date_from")?.map(&start).transpose()?,
        until_unix_seconds: after_last.map(&start).transpose()?,
        words,
    };
    let limit = number(params, "limit")?.unwrap_or(20).clamp(1, 100);
    let limit = NonZeroU32::new(limit as u32).expect("at least one");
    let page = store.diary_slice(reader, &query, limit).await?;
    let mut answer = json!({ "agent_id": source, "entries": page.entries, "more": page.more });
    if let Some(last) = page.entries.last().filter(|_| page.more) {
        answer["before_seq"] = json!(last.seq);
    }
    Ok(answer)
}

/// A bounded part of one event: its last lines, the lines with some text, or from an offset.
pub async fn event_payload(
    store: &StorePool,
    reader: SliceReader,
    own: Option<AgentId>,
    params: &Value,
) -> Result<Value, SeiError> {
    let source = source(own, params)?;
    let event: EventId = text(params, "event_id")?
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| invalid("event_id is required"))?;
    let part = Part::from(params)?;
    let found = json!(store.diary_event(reader, source, event).await?);
    let payload = &found["payload_json"];
    let whole = match (payload["blob_sha256"].as_str(), found["kind"].as_str()) {
        (Some(sha), _) => {
            let digest =
                crate::checkpoint::unhex(sha).map_err(|_| invalid("the event is damaged"))?;
            let bytes = (store.get(&digest).await?)
                .ok_or_else(|| invalid("the event's full output is gone"))?;
            // It may have been erased while the output was being read.
            store.diary_event(reader, source, event).await?;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        (None, Some("tool.result")) => {
            let blocks = payload["content_blocks"].as_array().into_iter().flatten();
            let texts: Vec<_> = blocks.filter_map(|b| b["text"].as_str()).collect();
            texts.join("\n")
        }
        (None, Some("tool.call")) => format!("{:#}", payload["input"]),
        _ => match payload["text"].as_str() {
            Some(text) => text.to_owned(),
            None => format!("{payload:#}"),
        },
    };
    let (text, next, more) = part.of(&whole);
    let mut answer = json!({ "event_id": event, "kind": found["kind"],
        "byte_length": whole.len(), "text": text, "more": more });
    if let Some(next) = next {
        answer["next_offset"] = json!(next);
    }
    Ok(answer)
}

enum Part<'a> {
    Tail(usize),
    Grep(&'a str),
    From(usize),
}

impl<'a> Part<'a> {
    fn from(params: &'a Value) -> Result<Self, SeiError> {
        let tail = number(params, "tail")?;
        let grep = text(params, "grep")?;
        let offset = number(params, "offset")?;
        match (tail, grep, offset) {
            (Some(lines), None, None) => Ok(Self::Tail(
                lines.unsigned_abs().clamp(1, MOST_LINES) as usize
            )),
            (None, Some(what), None) if !what.is_empty() && what.len() <= 1024 => {
                Ok(Self::Grep(what))
            }
            (None, None, Some(at)) => Ok(Self::From(usize::try_from(at).unwrap_or(usize::MAX))),
            _ => Err(invalid(
                "say which part: exactly one of tail, grep (up to 1024 bytes) and offset",
            )),
        }
    }

    /// The part, where to go on from, and whether there is more of it.
    fn of(&self, whole: &str) -> (String, Option<usize>, bool) {
        match *self {
            Self::Tail(lines) => {
                let ends = whole.strip_suffix('\n').unwrap_or(whole);
                let from = (ends.rmatch_indices('\n').nth(lines - 1)).map_or(0, |(at, _)| at + 1);
                let from = whole.ceil_char_boundary(from.max(whole.len().saturating_sub(MOST)));
                (whole[from..].to_owned(), None, from > 0)
            }
            Self::Grep(what) => {
                let mut found = String::new();
                for (at, line) in whole.lines().enumerate().filter(|(_, l)| l.contains(what)) {
                    let shown = &line[..line.floor_char_boundary(MOST_OF_LINE)];
                    let cut = if shown.len() < line.len() { "…" } else { "" };
                    let line = format!("{}: {shown}{cut}\n", at + 1);
                    if found.len() + line.len() > MOST {
                        return (found, None, true);
                    }
                    found.push_str(&line);
                }
                (found, None, false)
            }
            Self::From(at) => {
                let from = whole.floor_char_boundary(at);
                let to = whole.floor_char_boundary(from.saturating_add(MOST));
                let more = to < whole.len();
                (whole[from..to].to_owned(), more.then_some(to), more)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_is_bounded_and_never_cuts_a_character() {
        let whole = "é".repeat(20 * 1024) + "\nsecond\nthird 日\n";
        let of = |params: Value| Part::from(&params).map(|part| part.of(&whole));
        assert_eq!(
            of(json!({ "tail": 2 })).unwrap().0,
            "second\nthird 日\n",
            "the last newline ends a line, it does not start one"
        );
        let (tail, _, more) = of(json!({ "tail": 3 })).unwrap();
        assert!(tail.len() <= MOST && tail.ends_with("third 日\n") && more);
        let (found, _, more) = of(json!({ "grep": "third" })).unwrap();
        assert_eq!((found.as_str(), more), ("3: third 日\n", false));
        let (line, _, _) = of(json!({ "grep": "é" })).unwrap();
        assert!(line.len() < 500 && line.ends_with("…\n"));

        // Reading on from each offset gives the whole text, once.
        let (mut all, mut at) = (String::new(), 0);
        loop {
            let (text, next, more) = of(json!({ "offset": at })).unwrap();
            assert!(text.len() <= MOST);
            all.push_str(&text);
            assert_eq!(next.is_some(), more);
            match next {
                Some(next) => at = next,
                None => break,
            }
        }
        assert_eq!(all, whole);
        assert_eq!(of(json!({ "offset": 1_i64 << 40 })).unwrap().0, "");
        for params in [
            json!({}),
            json!({ "tail": 1, "grep": "x" }),
            json!({ "grep": "" }),
        ] {
            assert!(of(params).is_err(), "all of it at once is refused");
        }
    }
}
