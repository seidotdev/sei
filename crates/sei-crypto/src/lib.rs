//! The end-to-end encrypted channel between a device and a Space, and the package a Space travels in.
//! Nothing here opens a file or a connection.
mod noise;
#[cfg(not(target_arch = "wasm32"))]
mod package;
#[cfg(not(target_arch = "wasm32"))]
pub mod push;
mod record;
mod sign;

pub use noise::{Identity, Initiator, KEY_LEN, PublicKey, Responder, initiate};
#[cfg(not(target_arch = "wasm32"))]
pub use package::{Open, Seal};
pub use record::{Channel, MAX_FRAME, MAX_MESSAGE, Secure};
pub use sign::{SIGNATURE_LEN, Signer, verify};

/// Bytes nobody can guess, from the system.
pub fn random<const N: usize>() -> Result<[u8; N], Error> {
    use snow::resolvers::{CryptoResolver, DefaultResolver};
    let mut rng = DefaultResolver.resolve_rng().ok_or(Error::Unverified)?;
    let mut bytes = [0; N];
    rng.try_fill_bytes(&mut bytes)?;
    Ok(bytes)
}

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
