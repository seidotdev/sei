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

/// The latest block with a name is the one that counts.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateKey {
    pub name: String,
    #[serde(rename = "use")]
    pub usage: StateUse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateUse {
    Live,
    Retire,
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnScope {
    Turn,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchPhase {
    DispatchIntent,
}

#[derive(Clone, Copy, Default, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchSource {
    #[default]
    Host,
}

#[derive(Clone, Copy, Default, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchCompleteness {
    #[default]
    Complete,
}

#[derive(Clone, Copy, Default, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchCapture {
    pub source: DispatchSource,
    pub completeness: DispatchCompleteness,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DispatchIntent {
    pub capture: DispatchCapture,
    pub scope: TurnScope,
    pub phase: DispatchPhase,
    #[serde(flatten)]
    pub target: crate::store::DispatchTarget,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetryIntent {
    pub capture: DispatchCapture,
    pub scope: TurnScope,
    pub phase: DispatchPhase,
    pub target: crate::store::DispatchTarget,
    pub input_id: EventId,
    pub previous_attempt: EventId,
    pub attempt_id: EventId,
}

impl RetryIntent {
    pub fn valid(&self, id: EventId) -> bool {
        self.attempt_id == id
            && self.previous_attempt != id
            && self.input_id != id
            && self.previous_attempt != self.input_id
            && !self.target.turn_id.trim().is_empty()
    }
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
    pub fn pauses_dispatch(&self) -> bool {
        let obs = &self.0;
        matches!(obs.subject, Subject::Turn)
            && matches!(obs.capture.source, Source::Host | Source::Verifier)
            && matches!(obs.phase, Phase::Settled | Phase::Reconciled)
            && matches!(
                obs.outcome,
                Some(Outcome::Failed | Outcome::Cancelled | Outcome::Interrupted)
            )
    }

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
#[serde(rename_all = "snake_case")]
pub enum NativeMode {
    Native,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeEvidence {
    HistoryReadback,
    TurnAck,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CoverageRange<M = ProjectionMode> {
    pub segment_id: NonZeroU64,
    pub from_stream_seq: NonZeroU64,
    pub to_stream_seq: NonZeroU64,
    pub mode: M,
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
        target_native_id: Option<transcript_ir::NonBlank>,
        delivery_mode: DeliveryMode,
        ranges: CoverageRanges,
        #[serde(default)]
        exceptions: CoverageExceptions,
        projection_version: u32,
        projection_digest: String,
    },
    Delivered {
        handoff_id: String,
        target_native_id: transcript_ir::NonBlank,
    },
    Unsent {
        handoff_id: String,
        target_native_id: Option<transcript_ir::NonBlank>,
    },
    Unknown {
        handoff_id: String,
        target_native_id: Option<transcript_ir::NonBlank>,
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
#[serde(
    try_from = "Vec<CoverageRange<M>>",
    bound(deserialize = "M: Deserialize<'de>")
)]
pub struct CoverageRanges<M = ProjectionMode>(Vec<CoverageRange<M>>);

impl<M> CoverageRanges<M> {
    pub fn as_slice(&self) -> &[CoverageRange<M>] {
        &self.0
    }
}

impl<M> TryFrom<Vec<CoverageRange<M>>> for CoverageRanges<M> {
    type Error = &'static str;
    fn try_from(ranges: Vec<CoverageRange<M>>) -> Result<Self, Self::Error> {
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

use transcript_ir::{Compaction, Context, Sourced, Thinking};
pub use transcript_ir::{
    ContentBlock, Message, Producer, ToolArguments, ToolCall, ToolResult, Visibility,
};

type Fields = serde_json::Map<String, serde_json::Value>;

/// Timings observed while one block streamed, counted on the vendor's own deltas before any
/// merging. A missing observation stays empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct StreamStats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gap_ms: Option<u64>,
}

/// Per vendor delta: milliseconds since the previous one and its length in bytes. Never text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct CompactStreamTrace {
    pub points: Vec<[u64; 2]>,
    /// More deltas arrived than the policy allows to keep.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// What one turn may capture. The daemon sets it at admission; the Worker never exceeds it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CapturePolicy {
    /// Keep a compact stream trace. Off unless a Run explicitly allows it.
    pub trace: bool,
    pub trace_points: usize,
    /// Larger outputs move to the blob store, leaving a preview in the event.
    pub inline_bytes: usize,
    /// Larger outputs are not stored at all; the event records the loss.
    pub max_object_bytes: usize,
}

impl Default for CapturePolicy {
    fn default() -> Self {
        Self {
            trace: false,
            trace_points: 4096,
            // Measured on the real store: inline commits beat a blob up to about 512 KiB, but
            // every page read slows with row size and one batch holds at most 2 MiB.
            inline_bytes: 256 * 1024,
            max_object_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Content admitted for a new timeline append. The discriminator selects the payload type.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", content = "payload_json")]
pub enum EventContent {
    #[serde(rename = "message.user")]
    User(Sourced<Message>),
    #[serde(rename = "message.assistant")]
    Assistant {
        #[serde(flatten)]
        message: Sourced<Message>,
        producer: Producer,
        /// Absent for a complete message; `partial` with the losses when a turn ended mid-stream.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture: Option<Capture>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stats: Option<StreamStats>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace: Option<CompactStreamTrace>,
    },
    #[serde(rename = "message.system")]
    System {
        #[serde(flatten)]
        message: Sourced<Message>,
        privileged: crate::envelope::Flag<true>,
    },
    #[serde(rename = "message.thinking")]
    Thinking(Sourced<Thinking>),
    #[serde(rename = "tool.call")]
    ToolCall(Sourced<ToolCall>),
    #[serde(rename = "tool.result")]
    ToolResult {
        #[serde(flatten)]
        result: Sourced<ToolResult>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture: Option<Capture>,
        /// Size of the whole output when `blob_sha256` holds it and the blocks are a preview.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byte_length: Option<u64>,
    },
    #[serde(rename = "execution.observed")]
    ExecutionObserved(ExecutionObservation),
    #[serde(rename = "handoff")]
    Handoff(Handoff),
    #[serde(rename = "compaction")]
    Compaction(Sourced<Compaction>),
    #[serde(rename = "context")]
    Context {
        #[serde(flatten)]
        context: Sourced<Context>,
        /// Only on a state block, which has one: what it is about, and if it still holds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_key: Option<StateKey>,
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
    NativeConfirmed {
        ranges: CoverageRanges<NativeMode>,
        evidence: NativeEvidence,
    },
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
