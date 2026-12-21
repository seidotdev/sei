use crate::error::SeiError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::num::NonZeroU64;

pub use transcript_ir::Flag;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Reply {
    Success { ok: Flag<true>, result: Value },
    Failure { ok: Flag<false>, error: SeiError },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Position {
    Durable {
        ephemeral: Flag<false>,
        seq: NonZeroU64,
        cursor: String,
    },
    Live {
        ephemeral: Flag<true>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum Envelope {
    #[serde(rename = "req")]
    Request {
        id: String,
        method: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        traceparent: Option<String>,
        params: Value,
    },
    #[serde(rename = "res")]
    Response {
        id: String,
        #[serde(flatten)]
        reply: Reply,
    },
    #[serde(rename = "evt")]
    Event {
        sub_id: String,
        topic: String,
        #[serde(flatten)]
        position: Position,
        data: Value,
    },
    #[serde(rename = "cancel")]
    Cancel { id: String },
}

/// Published JSON Schema for frames negotiated as `sei-rpc/1`.
pub const RPC_SCHEMA: &str = include_str!("../schema/sei-rpc-v1.json");
