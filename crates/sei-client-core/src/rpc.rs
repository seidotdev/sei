//! `sei-rpc/1` from the client's side.
use crate::{Error, refusal};
use sei_types::{
    envelope::{Envelope, Position, Reply},
    error::{ErrorCode, SeiError},
};
use serde_json::{Value, json};

/// The protocol this version speaks.
pub const PROTOCOL_VERSION: u64 = 2;

/// The oldest that still works. Before it a Session was named by the ID of its Agent.
const OLDEST: u64 = 2;

/// Whether a side that speaks `version` is too old.
pub fn too_old(version: u64) -> bool {
    version < OLDEST
}

/// In `server_capabilities`: `session.stop` reads `expected_turn_id`.
pub const STOP_TURN: &str = "session.stop.expected_turn_id";

/// What `session.hello` says.
pub fn hello(kind: &str, version: &str) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "client": { "kind": kind, "version": version },
        "capabilities": [],
    })
}

/// Whether the Space that answered `session.hello` with `ready` can be used by this client.
pub fn fits(ready: &Value) -> Result<(), Error> {
    let version = ready["protocol_version"].as_u64().unwrap_or(0);
    if !too_old(version) && version <= PROTOCOL_VERSION {
        return Ok(());
    }
    let daemon = ready["daemon_version"].as_str().unwrap_or("unknown");
    let older = match version > PROTOCOL_VERSION {
        true => "Upgrade this client to use it",
        false => "Upgrade Sei there: `sei daemon upgrade` does it on that machine",
    };
    Err(Error::refused(
        ErrorCode::InvalidParams,
        &format!(
            "the Space runs Sei {daemon}, which speaks protocol {version}, and this client speaks \
             protocol {PROTOCOL_VERSION}. {older}"
        ),
    ))
}

pub fn request(id: String, method: &str, params: Value, key: Option<String>) -> Envelope {
    Envelope::Request {
        id,
        method: method.into(),
        idempotency_key: key,
        traceparent: None,
        params,
    }
}

/// An event that belongs to a request.
pub struct Told {
    pub topic: String,
    /// Where it stands in the history, unless it is about what goes on now.
    pub cursor: Option<String>,
    pub data: Value,
}

/// What a frame says about request `id`.
pub enum Heard {
    Told(Told),
    Done(Value),
    /// It is about something else, or of a kind this version does not know.
    Nothing,
}

pub fn heard(id: &str, frame: Envelope) -> Result<Heard, Error> {
    match frame {
        // It names no request: the daemon closes, and read nothing more.
        Envelope::Response {
            id,
            reply: Reply::Failure { error, .. },
        } if id.is_empty() => Err(Error::Refused(error)),
        Envelope::Response { id: got, reply } if got == id => match reply {
            Reply::Success { result, .. } => Ok(Heard::Done(result)),
            Reply::Failure { error, .. } => Err(Error::Refused(error)),
        },
        Envelope::Event {
            sub_id,
            topic,
            position,
            data,
        } if sub_id == id => Ok(Heard::Told(Told {
            topic,
            cursor: match position {
                Position::Durable { cursor, .. } => Some(cursor),
                Position::Live { .. } => None,
            },
            data,
        })),
        _ => Ok(Heard::Nothing),
    }
}

/// What a daemon says to a client that is too old for it, and to nobody else: a newer one knows
/// best whether it can go on.
pub fn admits(hello: &Value) -> Result<(), SeiError> {
    let version = hello["protocol_version"].as_u64().unwrap_or(0);
    if !too_old(version) {
        return Ok(());
    }
    Err(refusal(
        ErrorCode::InvalidParams,
        &format!(
            "this client speaks protocol {version}, and the Space protocol {PROTOCOL_VERSION}. \
             Upgrade the client to use it"
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_side_says_who_has_to_upgrade() {
        let ready =
            |version: Value| json!({ "protocol_version": version, "daemon_version": "9.9" });
        assert!(fits(&ready(json!(PROTOCOL_VERSION))).is_ok());
        let newer = fits(&ready(json!(PROTOCOL_VERSION + 1))).unwrap_err();
        assert!(newer.to_string().contains("Upgrade this client"), "{newer}");
        assert!(newer.to_string().contains("Sei 9.9"), "{newer}");
        assert!(!newer.passes());
        let older = fits(&ready(Value::Null)).unwrap_err();
        assert!(older.to_string().contains("Upgrade Sei there"), "{older}");
        // A newer client is let in, and decides for itself.
        assert!(admits(&json!({ "protocol_version": PROTOCOL_VERSION + 1 })).is_ok());
        assert!(admits(&hello("cli", "1")).is_ok());
        let old = admits(&json!({})).unwrap_err();
        assert!(old.to_string().contains("Upgrade the client"), "{old}");
    }
}
