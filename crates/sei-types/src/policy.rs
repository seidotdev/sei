use crate::id::{AgentId, ProjectId, WorkItemId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::num::NonZeroU64;

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "f64")]
pub struct SpendingLimit(f64);

impl TryFrom<f64> for SpendingLimit {
    type Error = &'static str;
    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if value.is_finite() && value >= 0.0 {
            Ok(Self(value))
        } else {
            Err("spending limits must be finite and nonnegative")
        }
    }
}

impl SpendingLimit {
    pub fn usd(self) -> f64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct OutboundGrant(String);

impl TryFrom<String> for OutboundGrant {
    type Error = &'static str;
    fn try_from(grant: String) -> Result<Self, Self::Error> {
        if grant.trim().is_empty() || grant.contains('*') {
            Err("an outbound grant must name a specific action")
        } else {
            Ok(Self(grant))
        }
    }
}

impl OutboundGrant {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Budget {
    pub max_usd_per_day: Option<SpendingLimit>,
    pub max_usd_per_task_estimated: Option<SpendingLimit>,
    pub max_tokens_per_task: Option<u64>,
    pub on_exceed: Option<BudgetAction>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetAction {
    PauseAndGate,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunawayLimits {
    pub per_inference_timeout_sec: Option<NonZeroU64>,
    pub turn_backstop_sec: Option<NonZeroU64>,
    pub max_model_turns: Option<NonZeroU64>,
    pub circuit_breaker_after: Option<NonZeroU64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiaryReadGrant {
    pub source_session_id: AgentId,
    pub task_id: WorkItemId,
}

/// Current Owner-managed policy. Revision zero denotes a reader with no issued policy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiaryReadPolicy {
    pub revision: u64,
    pub diary_read_grants: Vec<DiaryReadGrant>,
}

fn read_settings<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Map<String, Value>, D::Error> {
    let mut settings = Map::deserialize(input)?;
    settings.remove("diaryReadGrants");
    Ok(settings)
}

fn write_settings<S: serde::Serializer>(
    settings: &Map<String, Value>,
    out: S,
) -> Result<S::Ok, S::Error> {
    out.collect_map(
        settings
            .iter()
            .filter(|(key, _)| key.as_str() != "diaryReadGrants"),
    )
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Policy {
    pub budget: Budget,
    pub runaway: RunawayLimits,
    pub outbound_grants: Vec<OutboundGrant>,
    pub shared_result_read_projects: Vec<ProjectId>,
    #[serde(
        flatten,
        deserialize_with = "read_settings",
        serialize_with = "write_settings"
    )]
    pub settings: Map<String, Value>,
}
