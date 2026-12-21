use crate::id::{EventId, PhysicalSessionId};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, num::NonZeroU64};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Harness,
    Host,
    Verifier,
    Import,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Complete,
    Partial,
    MetadataOnly,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Capture {
    pub source: Source,
    pub completeness: Completeness,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub losses: Vec<FieldLoss>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FieldLoss {
    pub field: String,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    DispatchIntent,
    Started,
    Progress,
    RetryScheduled,
    CancelRequested,
    ObservationLost,
    Settled,
    Reconciled,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
    TimedOut,
    NotRun,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum Subject {
    Turn,
    Inference {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_event_id: Option<EventId>,
    },
    Tool {
        tool_call_id: String,
    },
    Verification {
        candidate_revision: String,
        check_id: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Observation {
    #[serde(flatten)]
    pub subject: Subject,
    pub phase: Phase,
    pub capture: Capture,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_blocks: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "Observation")]
pub struct ExecutionObservation(Observation);

impl ExecutionObservation {
    pub fn observation(&self) -> &Observation {
        &self.0
    }
}

impl TryFrom<Observation> for ExecutionObservation {
    type Error = &'static str;
    fn try_from(value: Observation) -> Result<Self, Self::Error> {
        match &value.subject {
            Subject::Tool { tool_call_id } if tool_call_id.trim().is_empty() => {
                return Err("missing tool call identity");
            }
            Subject::Inference {
                request_id,
                start_event_id,
            } if request_id.as_deref().is_none_or(|id| id.trim().is_empty())
                && start_event_id.is_none() =>
            {
                return Err("missing inference identity");
            }
            Subject::Verification {
                candidate_revision,
                check_id,
            } if candidate_revision.trim().is_empty() || check_id.trim().is_empty() => {
                return Err("missing verification identity");
            }
            _ => {}
        }
        match value.phase {
            Phase::DispatchIntent if !matches!(value.subject, Subject::Turn) => {
                return Err("only turns have dispatch intents");
            }
            Phase::RetryScheduled if !matches!(value.subject, Subject::Inference { .. }) => {
                return Err("retry must refer to an inference");
            }
            Phase::ObservationLost if value.outcome != Some(Outcome::Unknown) => {
                return Err("loss of observation has unknown outcome");
            }
            Phase::Settled | Phase::Reconciled
                if value.outcome.is_none()
                    || value.reason.as_deref().is_none_or(|r| r.trim().is_empty()) =>
            {
                return Err("a verified outcome needs its basis");
            }
            Phase::Settled | Phase::Reconciled | Phase::ObservationLost => {}
            _ if value.outcome.is_some() => {
                return Err("an intermediate phase cannot declare an outcome");
            }
            _ => {}
        }
        Ok(Self(value))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    Inline,
    Injected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionMode {
    Direct,
    Summary,
    Omitted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CoverageRange {
    pub segment_id: NonZeroU64,
    pub from_stream_seq: NonZeroU64,
    pub to_stream_seq: NonZeroU64,
    pub mode: ProjectionMode,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CoverageException {
    pub event_id: EventId,
    pub mode: ProjectionMode,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum Handoff {
    Intent {
        handoff_id: String,
        target_physical_session_id: PhysicalSessionId,
        target_native_id: Option<String>,
        delivery_mode: DeliveryMode,
        ranges: CoverageRanges,
        #[serde(default)]
        exceptions: CoverageExceptions,
        projection_version: u32,
        projection_digest: String,
    },
    Delivered {
        handoff_id: String,
        target_native_id: String,
    },
    Unsent {
        handoff_id: String,
        target_native_id: Option<String>,
    },
    Unknown {
        handoff_id: String,
        target_native_id: Option<String>,
    },
}

/// Counts by loss category. The manifest contains no transcript bodies.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct LossManifest {
    pub dropped: BTreeMap<String, u64>,
    pub transformed: BTreeMap<String, u64>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "Vec<CoverageRange>")]
pub struct CoverageRanges(Vec<CoverageRange>);

impl CoverageRanges {
    pub fn as_slice(&self) -> &[CoverageRange] {
        &self.0
    }
}

impl TryFrom<Vec<CoverageRange>> for CoverageRanges {
    type Error = &'static str;
    fn try_from(ranges: Vec<CoverageRange>) -> Result<Self, Self::Error> {
        let mut ends = BTreeMap::new();
        let mut previous = None;
        for range in &ranges {
            if range.from_stream_seq > range.to_stream_seq {
                return Err("reversed coverage range");
            }
            if let Some(end) = ends.insert(range.segment_id, range.to_stream_seq)
                && (previous != Some(range.segment_id) || range.from_stream_seq <= end)
            {
                return Err("overlapping or out-of-order coverage ranges");
            }
            previous = Some(range.segment_id);
        }
        Ok(Self(ranges))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(try_from = "Vec<CoverageException>")]
pub struct CoverageExceptions(Vec<CoverageException>);

impl CoverageExceptions {
    pub fn as_slice(&self) -> &[CoverageException] {
        &self.0
    }
}

impl TryFrom<Vec<CoverageException>> for CoverageExceptions {
    type Error = &'static str;
    fn try_from(items: Vec<CoverageException>) -> Result<Self, Self::Error> {
        let mut seen = std::collections::HashSet::new();
        if items.iter().any(|item| !seen.insert(item.event_id)) {
            return Err("duplicate coverage exception");
        }
        Ok(Self(items))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Producer {
    pub provider: Option<String>,
    pub api: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        blob_sha256: String,
        mime_type: String,
    },
    Document {
        blob_sha256: String,
        mime_type: String,
    },
    Audio {
        blob_sha256: String,
        mime_type: String,
    },
    ToolReference {
        tool_name: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Message {
    pub text: String,
    pub content_blocks: Vec<ContentBlock>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ToolArguments {
    Structured {
        input: serde_json::Map<String, serde_json::Value>,
        input_is_raw_string: crate::envelope::Flag<false>,
    },
    Raw {
        input: String,
        input_is_raw_string: crate::envelope::Flag<true>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolCall {
    pub tool_call_id: String,
    pub tool_name: String,
    pub producer: Producer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(flatten)]
    pub arguments: ToolArguments,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub is_error: bool,
    pub content_blocks: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Readable,
    Redacted,
    Encrypted,
}

type Fields = serde_json::Map<String, serde_json::Value>;

/// Content admitted for a new timeline append. The discriminator selects the payload type.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", content = "payload_json")]
pub enum EventContent {
    #[serde(rename = "message.user")]
    User(Message),
    #[serde(rename = "message.assistant")]
    Assistant {
        #[serde(flatten)]
        message: Message,
        producer: Producer,
    },
    #[serde(rename = "message.system")]
    System {
        #[serde(flatten)]
        message: Message,
        privileged: crate::envelope::Flag<true>,
    },
    #[serde(rename = "message.thinking")]
    Thinking {
        visibility: Visibility,
        producer: Producer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    #[serde(rename = "tool.call")]
    ToolCall(ToolCall),
    #[serde(rename = "tool.result")]
    ToolResult(ToolResult),
    #[serde(rename = "execution.observed")]
    ExecutionObserved(ExecutionObservation),
    #[serde(rename = "handoff")]
    Handoff(Handoff),
    #[serde(rename = "compaction")]
    Compaction {
        summary_text: String,
        boundary_stream_seq: u64,
        source_subtype: String,
    },
    #[serde(rename = "gate.opened")]
    GateOpened(crate::gate::GateCard),
    #[serde(rename = "gate.resolved")]
    GateResolved(Fields),
    #[serde(rename = "plan")]
    Plan(Fields),
    #[serde(rename = "error")]
    Error(Fields),
    #[serde(rename = "bot.wake")]
    BotWake(Fields),
    #[serde(rename = "input.withdrawn")]
    InputWithdrawn(Fields),
    #[serde(rename = "context.reset")]
    ContextReset(Fields),
    #[serde(rename = "native.confirmed")]
    NativeConfirmed(Fields),
    #[serde(rename = "branch.created")]
    BranchCreated(Fields),
    #[serde(rename = "branch.ended")]
    BranchEnded(Fields),
    #[serde(rename = "checkpoint")]
    Checkpoint(Fields),
    #[serde(rename = "correction")]
    Correction(Fields),
    #[serde(rename = "provider.unhandled")]
    ProviderUnhandled(Fields),
}

impl Handoff {
    /// The store supplies batch ends and visible event positions from the same authorized read point.
    pub fn validate_coverage(
        &self,
        path: &[crate::store::ReadSegment],
        mut is_batch_end: impl FnMut(u64, u64) -> bool,
        mut locate: impl FnMut(EventId) -> Option<(u64, u64)>,
    ) -> Result<(), &'static str> {
        let Self::Intent {
            ranges, exceptions, ..
        } = self
        else {
            return Ok(());
        };
        let ranges = ranges.as_slice();
        let mut remaining = path;
        for range in ranges {
            let id = range.segment_id.get();
            let index = remaining
                .iter()
                .position(|s| s.segment_id == id)
                .ok_or("range outside the frozen path")?;
            remaining = &remaining[index..];
            let segment = &remaining[0];
            let first = range.from_stream_seq.get();
            let last = range.to_stream_seq.get();
            if first <= segment.after_stream_seq
                || last > segment.through_stream_seq
                || (first - 1 != segment.after_stream_seq && !is_batch_end(id, first - 1))
                || !is_batch_end(id, last)
            {
                return Err("coverage must contain complete batches within the frozen segment");
            }
        }
        for exception in exceptions.as_slice() {
            let (id, seq) = locate(exception.event_id).ok_or("exception is not visible")?;
            if !ranges.iter().any(|r| {
                r.segment_id.get() == id
                    && (r.from_stream_seq.get()..=r.to_stream_seq.get()).contains(&seq)
            }) {
                return Err("exception is outside coverage");
            }
        }
        Ok(())
    }
}
