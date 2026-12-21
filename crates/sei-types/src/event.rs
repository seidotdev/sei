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
        ranges: Vec<CoverageRange>,
        #[serde(default)]
        exceptions: Vec<CoverageException>,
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
