//! The end-to-end encrypted channel between a device and a Space. Nothing here does I/O.
mod noise;
mod record;

pub use noise::{Identity, Initiator, KEY_LEN, PublicKey, Responder, initiate};
pub use record::{Channel, MAX_FRAME, MAX_MESSAGE, Secure};

/// Whatever went wrong, the connection is over: nothing after it can be trusted.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the encrypted connection could not be verified")]
    Unverified,
    #[error("the connection broke its own framing: {0}")]
    Framing(&'static str),
    #[error("the message is larger than one connection may carry")]
    TooLarge,
}

impl From<snow::Error> for Error {
    // Which check failed is of use only to whoever tampered with it.
    fn from(_: snow::Error) -> Self {
        Self::Unverified
    }
}
