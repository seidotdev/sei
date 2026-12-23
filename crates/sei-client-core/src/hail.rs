//! The first two messages of an encrypted connection: a device says who it is, and the Space
//! that was meant, and nobody else, answers.
use crate::Error;
use sei_crypto::{Identity, Initiator, PublicKey, Secure};
use sei_types::{error::ErrorCode, schema::DeviceKind};
use serde::{Deserialize, Serialize};

/// The path of the WebSocket on a Space's own port, and before the route on a relay.
pub const PATH: &str = "/v1/link";

/// The only thing ever sent in the clear, five bytes in all. Anybody on the way can send one, so
/// it is a reason to try again later or elsewhere, and never to forget a pairing.
pub const HINT: &[u8; 4] = b"SEI\x01";
pub const NOT_FOR_ME: u8 = 1;
pub const NOT_KNOWN: u8 = 2;
/// From a relay: the Space is not connected to it, or has no room.
pub const NOT_THERE: u8 = 3;

/// Proves, sealed, that the device is there now and that its first message was no replay.
pub const READY: &[u8] = b"{\"ready\":true}";

/// What the first message asks for. It can be a replay, so nothing is decided on it alone.
#[derive(Default, Serialize, Deserialize)]
pub struct Greeting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<Pair>,
}

#[derive(Serialize, Deserialize)]
pub struct Pair {
    pub offer: String,
    pub token: String,
    pub label: String,
    pub kind: DeviceKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    Paired,
    /// Nothing but pairing can be done on this connection.
    Pairing,
    Revoked,
}

/// A first message that waits for its answer. It can be sent again: that gives nothing away.
pub struct Hail {
    initiator: Initiator,
    pub first: Vec<u8>,
}

impl Hail {
    pub fn new(me: &Identity, host: &PublicKey, greeting: &Greeting) -> Result<Self, Error> {
        let payload = serde_json::to_vec(greeting).map_err(|e| Error::Broken(e.to_string()))?;
        let (initiator, first) = sei_crypto::initiate(me, host, &payload)?;
        Ok(Self { initiator, first })
    }

    /// Take the answer. [`READY`] must be the first thing sealed after it.
    pub fn answered(self, answer: &[u8]) -> Result<(Secure, Standing), Error> {
        // Nothing secret went out: the first message can be read by nobody but the right host.
        let stranger = || {
            Error::refused(
                ErrorCode::FingerprintMismatch,
                "what answered is not the Space this device was paired with, so nothing was sent \
                 to it. If the Space's keys were replaced on purpose, pair again",
            )
        };
        if let Some(code) = answer.strip_prefix(HINT).filter(|_| answer.len() == 5) {
            return Err(match code[0] {
                NOT_FOR_ME => stranger(),
                NOT_KNOWN => Error::Unreachable(
                    "the Space does not know this device, or the invitation is used up; if that \
                     stays so, pair again"
                        .into(),
                ),
                _ => Error::Unreachable("the Space is not connected to the relay now".into()),
            });
        }
        let (secure, payload) = self.initiator.finish(answer).map_err(|_| stranger())?;
        match serde_json::from_slice(&payload).map_err(|_| stranger())? {
            Standing::Revoked => Err(Error::refused(
                ErrorCode::DeviceRevoked,
                "this device was revoked; pair it again to use it",
            )),
            standing => Ok((secure, standing)),
        }
    }
}
