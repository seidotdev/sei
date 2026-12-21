use crate::id::{CheckoutId, HostId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TargetEnvironment {
    pub host_id: HostId,
    pub isolation: String,
    pub checkout_id: CheckoutId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(flatten)]
    pub attributes: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateCard {
    pub target_env: TargetEnvironment,
    pub options: Vec<GateOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_elicitation: Option<FormElicitation>,
    #[serde(flatten)]
    pub attributes: Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FormElicitation {
    pub message: String,
    pub requested_schema: Map<String, Value>,
}
