//! Keys as text, and what follows from them.
use data_encoding::{BASE64, BASE64URL_NOPAD};
use sei_crypto::{KEY_LEN, PublicKey};
use sha2::{Digest, Sha256};
use std::io;

/// Where a relay finds the Space that signs with this key.
pub fn route(signing: &PublicKey) -> String {
    BASE64URL_NOPAD.encode(&Sha256::digest(signing)[..16])
}

pub fn broken(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn key(text: &str) -> io::Result<[u8; KEY_LEN]> {
    let bytes = BASE64.decode(text.as_bytes()).map_err(broken)?;
    bytes.try_into().map_err(|_| broken("a key has 32 bytes"))
}
