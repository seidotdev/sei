//! Reading what a Session said and did. The model's tools, the RPC methods and the CLI all come
//! through here, so each gets the same and no more than that.
use crate::daemon::error;
use sei_link::blob::Sending;
use sei_store::{BlobStore, TimelineStore, sqlite::StorePool};
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{AgentId, EventId},
    store::{DiaryQuery, SliceReader},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;
use tokio::io::{AsyncRead, AsyncSeek};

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
    if page.purged {
        answer["purged"] = json!("What came before was purged.");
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
    let event = event_id(params)?;
    let part = Part::from(params)?;
    let found = json!(store.diary_event(reader, source, event).await?);
    let payload = &found["payload_json"];
    let whole = match payload["blob_sha256"].as_str() {
        Some(sha) => {
            let digest =
                crate::checkpoint::unhex(sha).map_err(|_| invalid("the event is damaged"))?;
            let bytes = (store.get(&digest).await?)
                .ok_or_else(|| invalid("the event's full output is gone"))?;
            // It may have been erased while the output was being read.
            store.diary_event(reader, source, event).await?;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        None => said(&found["kind"], payload),
    };
    let (text, next, more) = part.of(&whole);
    let mut answer = json!({ "event_id": event, "kind": found["kind"],
        "byte_length": whole.len(), "text": text, "more": more });
    if let Some(next) = next {
        answer["next_offset"] = json!(next);
    }
    Ok(answer)
}

pub(crate) fn event_id(params: &Value) -> Result<EventId, SeiError> {
    text(params, "event_id")?
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| invalid("event_id is required"))
}

/// The text that an event holds itself.
fn said(kind: &Value, payload: &Value) -> String {
    match kind.as_str() {
        Some("tool.result") => {
            let blocks = payload["content_blocks"].as_array().into_iter().flatten();
            let texts: Vec<_> = blocks.filter_map(|b| b["text"].as_str()).collect();
            texts.join("\n")
        }
        Some("tool.call") => format!("{:#}", payload["input"]),
        _ => match payload["text"].as_str() {
            Some(text) => text.to_owned(),
            None => format!("{payload:#}"),
        },
    }
}

/// An event's payload for a device far away: of what a tool got or gave only the start, with
/// what it takes to ask for the rest and to know it.
pub(crate) fn bounded(kind: &Value, payload: &Value) -> Value {
    let part = match kind.as_str() {
        Some("tool.result") => "content_blocks",
        Some("tool.call") => "input",
        _ => return payload.clone(),
    };
    let text = said(kind, payload);
    let (byte_length, sha256) = match payload["blob_sha256"].as_str() {
        Some(sha256) => (payload["byte_length"].clone(), sha256.to_owned()),
        None if text.len() <= MOST => return payload.clone(),
        None => {
            let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(&text));
            (json!(text.len()), digest)
        }
    };
    let mut less = payload.clone();
    let fields = less.as_object_mut().expect("a tool's payload has fields");
    for key in [part, "blob_sha256"] {
        fields.remove(key);
    }
    less["head"] = json!(text[..text.floor_char_boundary(MOST)]);
    less["byte_length"] = byte_length;
    less["sha256"] = json!(sha256);
    less["truncated"] = json!(true);
    less
}

/// What a file or a text can be read from, at any place.
pub(crate) trait Source: AsyncRead + AsyncSeek + Send + Unpin {}
impl<T: AsyncRead + AsyncSeek + Send + Unpin> Source for T {}

/// All of something that is stored, with what it takes to know it again.
pub(crate) struct Whole {
    pub from: Box<dyn Source>,
    pub byte_length: u64,
    pub sha256: String,
}

/// All that an event says, as large as it is.
pub(crate) async fn whole(store: &StorePool, params: &Value) -> Result<Whole, SeiError> {
    let found = still_there(store, params).await?;
    let payload = &found["payload_json"];
    Ok(match payload["blob_sha256"].as_str() {
        Some(sha256) => {
            let digest =
                crate::checkpoint::unhex(sha256).map_err(|_| invalid("the event is damaged"))?;
            let (file, byte_length) = (store.open_blob(&digest).await?)
                .ok_or_else(|| invalid("the event's full output is gone"))?;
            Whole {
                from: Box::new(tokio::fs::File::from_std(file)),
                byte_length,
                sha256: sha256.to_owned(),
            }
        }
        None => {
            let text = said(&found["kind"], payload).into_bytes();
            Whole {
                byte_length: text.len() as u64,
                sha256: data_encoding::HEXLOWER.encode(&Sha256::digest(&text)),
                from: Box::new(std::io::Cursor::new(text)),
            }
        }
    })
}

/// The same from `offset` on, in pieces that are confirmed.
pub(crate) async fn event_body(
    store: &StorePool,
    params: &Value,
) -> Result<Sending<Box<dyn Source>>, SeiError> {
    let offset = number(params, "offset")?.unwrap_or(0).unsigned_abs();
    let whole = whole(store, params).await?;
    if offset > whole.byte_length {
        return Err(invalid("offset is behind the end"));
    }
    Sending::new(whole.from, whole.byte_length, whole.sha256, offset)
        .map_err(|e| invalid(&e.to_string()))
}

/// The event that `params` name, as long as it is there and may be read.
pub(crate) async fn still_there(store: &StorePool, params: &Value) -> Result<Value, SeiError> {
    let source = source(None, params)?;
    let event = event_id(params)?;
    Ok(json!(
        store.diary_event(SliceReader::Owner, source, event).await?
    ))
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
