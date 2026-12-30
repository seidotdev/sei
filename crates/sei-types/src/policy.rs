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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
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

    /// To talk to an agent of the configuration. Nobody gives it: a Bot is made for its agent.
    pub fn agent(name: &str) -> Self {
        Self(format!("agent:{name}:talk"))
    }
}

/// Names an agent of the configuration where a harness is named.
pub const AGENT: &str = "agent/";

/// What is done in a panel that an agent elsewhere made, as it goes with a message to it. Only
/// Sei itself says that a file is one.
pub const IN_PANEL: &str = "application/vnd.sei.panel+json";

/// What a list on the screen of whoever wrote a message showed, in its order. Only Sei itself says
/// that a file is one, and the Bot gets words made of it instead.
pub const SHOWN: &str = "application/vnd.sei.shown+json";

/// Where a credential is kept. It is never the credential itself: anything else is refused, and
/// the refusal does not repeat it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum AuthRef {
    /// `env://NAME`, from the environment the daemon was started from.
    Env(String),
    /// `op://vault/item/field`, read by 1Password's own CLI.
    OnePassword(String),
    /// `keychain://service/account`, in the system's keyring.
    Keychain { service: String, account: String },
}

/// The API that a model provider's address speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelApi {
    /// Anthropic's Messages API.
    Messages,
    /// OpenAI's Responses API.
    Responses,
}

impl TryFrom<String> for AuthRef {
    type Error = &'static str;
    fn try_from(said: String) -> Result<Self, Self::Error> {
        let plain = |s: &str| !s.is_empty() && !s.starts_with('-') && !s.contains(char::is_control);
        if let Some(name) = said.strip_prefix("env://")
            && !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Ok(Self::Env(name.into()));
        }
        if let Some(path) = said.strip_prefix("op://")
            && path.split('/').count() >= 3
            && path.split('/').all(plain)
        {
            return Ok(Self::OnePassword(said));
        }
        if let Some((service, account)) =
            (said.strip_prefix("keychain://")).and_then(|path| path.split_once('/'))
            && plain(service)
            && plain(account)
        {
            return Ok(Self::Keychain {
                service: service.into(),
                account: account.into(),
            });
        }
        Err(
            "auth says where the credential is kept: env://NAME, op://vault/item/field or \
             keychain://service/account; never put the credential itself here",
        )
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Budget {
    pub max_usd_per_day: Option<SpendingLimit>,
    pub max_usd_per_task_estimated: Option<SpendingLimit>,
    pub max_tokens_per_task: Option<u64>,
    pub on_exceed: Option<BudgetAction>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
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
