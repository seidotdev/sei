use crate::error::SeiError;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
use std::num::NonZeroU64;

/// A protocol discriminator whose boolean value cannot disagree with the variant.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Flag<const B: bool>;

impl<const B: bool> Serialize for Flag<B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(B)
    }
}
impl<'de, const B: bool> Deserialize<'de> for Flag<B> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        if bool::deserialize(input)? == B {
            Ok(Self)
        } else {
            Err(de::Error::custom("invalid frame discriminator"))
        }
    }
}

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
