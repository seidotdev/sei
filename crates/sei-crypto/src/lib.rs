//! The keys that Spaces and devices are known by, what they sign, the notices for a phone, and the
//! package a Space travels in.
//! Nothing here opens a file or a connection.
#[cfg(not(target_arch = "wasm32"))]
mod package;
#[cfg(not(target_arch = "wasm32"))]
pub mod push;
mod sign;

#[cfg(not(target_arch = "wasm32"))]
pub use package::{Open, Seal};
pub use sign::{SIGNATURE_LEN, Signer, verify};

pub const KEY_LEN: usize = 32;
pub type PublicKey = [u8; KEY_LEN];

/// Bytes nobody can guess, from the system.
pub fn random<const N: usize>() -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::Unverified)?;
    Ok(bytes)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("it could not be verified")]
    Unverified,
    #[error("{0}")]
    Framing(&'static str),
    #[error("it is longer than what fits")]
    TooLarge,
}
