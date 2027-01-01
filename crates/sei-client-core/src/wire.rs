//! What both sides of an encrypted connection agree on. A web page connects by itself; for everybody
//! else that is in `sei-link`.
use crate::refusal;
use sei_types::error::{ErrorCode, SeiError};
use std::time::Duration;

/// What a connection is for. It is agreed on before anything else is said.
pub const PAIR: &[u8] = b"sei/pair/1";
/// Keep the original ALPN bytes so already paired clients can still connect.
pub const CLIENT: &[u8] = b"sei/deck/1";
pub const WORKER: &[u8] = b"sei/worker/1";
/// How long to look for a Space.
pub const DIAL: Duration = Duration::from_secs(10);
/// For how much of [`DIAL`] to look at one relay while there is another one to look at.
pub const HEAD_START: Duration = Duration::from_secs(4);
/// How often to see whether anything was heard, and how many times in a row nothing was before the
/// Space is looked for at another relay. The other side speaks every [`PATH_BEAT`].
pub const LISTEN: Duration = Duration::from_secs(2);
pub const SILENT: u32 = 3;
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

/// Whether another relay may be tried after one that said no with `why`: only if it says that the
/// Space is not there, that it is closed for everybody, or that the account used its share of this
/// relay, which has another one there. Anything else can be about this device or its account, and
/// that is not to be got around.
pub fn may_go_elsewhere(why: &str) -> bool {
    let word = why.split(':').next().unwrap_or_default();
    matches!(word, "space-offline" | "relay-used-up" | "share-used-up")
}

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
