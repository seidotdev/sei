//! What both sides of an encrypted connection agree on. A web page connects by itself; for everybody
//! else that is in `sei-link`.
use crate::refusal;
use sei_types::error::{ErrorCode, SeiError};
use std::time::Duration;

/// What a connection is for. It is agreed on before anything else is said.
pub const PAIR: &[u8] = b"sei/pair/1";
pub const DECK: &[u8] = b"sei/deck/1";
pub const WORKER: &[u8] = b"sei/worker/1";
/// How long to look for a Space.
pub const DIAL: Duration = Duration::from_secs(10);
/// How long a way that went silent is still trusted, and how often it is tried.
pub const PATH_IDLE: Duration = Duration::from_secs(5);
pub const PATH_BEAT: Duration = Duration::from_millis(1_600);
/// What one stream, and all of a connection, may hold that nobody has read. Eight full streams must
/// leave room for the one that stops everything.
pub const STREAM_WINDOW: u32 = 1 << 20;
pub const WINDOW: u32 = 16 << 20;
/// With this the Space closes a connection for good, and says why.
pub const REFUSED: u32 = 1;
/// The TLS alert for a certificate that was not expected: here, for another key.
pub const STRANGER: u8 = 48;

/// Why the Space closed a connection for good.
pub fn refused(reason: &[u8]) -> SeiError {
    serde_json::from_slice(reason).unwrap_or_else(|_| {
        let why = "the Space does not let this device in";
        refusal(ErrorCode::Unauthorized, why)
    })
}

/// Another key answered than the one that was looked for.
pub fn mismatch() -> SeiError {
    refusal(
        ErrorCode::FingerprintMismatch,
        "what answered is not the Space this device was paired with, so nothing was sent to it. If \
         the Space's keys were replaced on purpose, pair again",
    )
}
