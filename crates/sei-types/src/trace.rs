//! What a run or a turn took, step by step, and what it used. It has names, times and figures, and
//! never what somebody wrote.
use serde::Serialize;
use sha2::{Digest, Sha256};

/// A trace has the same ID whenever it is looked at: it is that of its run, or of its turn.
pub fn trace_id(of: &str) -> String {
    hex(&Sha256::digest(of.as_bytes())[..16])
}

pub fn span_id(of: &str) -> String {
    hex(&Sha256::digest(of.as_bytes())[16..24])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Trace {
    pub trace_id: String,
    pub session_id: crate::id::SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// In the order they began.
    pub spans: Vec<Span>,
    /// What each tool did is in an archive, so it is not here.
    pub archived: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Span {
    pub span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// `run`, `request`, `wait`, `turn`, `model`, `proxy`, `tool`, or what a call beside the
    /// turns was for.
    pub kind: String,
    /// A harness with its model, or a tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Milliseconds since 1970.
    pub start_ms: i64,
    /// `None` while it runs, or if nobody saw its end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<Used>,
    /// Requests that Sei passed on to the model, and how many of them failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calls: Option<[i64; 2]>,
}

/// A Session's history, gone through again from its first event without a model or a tool.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Replay {
    pub session_id: crate::id::SessionId,
    pub events: u64,
    /// Of every event in order. The same before and after the history is archived.
    pub digest: String,
    pub verdict: Verdict,
    pub turns: Vec<Replayed>,
    /// What is no longer there, so nothing can be said about it.
    pub gaps: Vec<Gap>,
    /// Where the history is not as Sei would have written it.
    pub faults: Vec<Fault>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    #[default]
    Same,
    /// The same, as far as it is still there.
    Incomplete,
    Different,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Replayed {
    pub turn: String,
    /// The first and last event, as `sei diary` counts them.
    pub events: [i64; 2],
    pub tool_calls: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<crate::event::Outcome>,
    /// Of the check that came after it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<crate::event::Outcome>,
    /// What that makes of its run, by the rule that Sei goes by, and what the run's record says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<[String; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Gap {
    pub from: i64,
    pub to: i64,
    /// `purged` or `missing`.
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fault {
    pub at: i64,
    pub what: String,
}

/// `None` where nobody reported it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Used {
    pub input_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cost_microusd: Option<i64>,
}
