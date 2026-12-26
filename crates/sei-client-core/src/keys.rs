//! Keys as text.
use data_encoding::BASE64;
use sei_crypto::KEY_LEN;
use std::io;

pub fn broken(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn key(text: &str) -> io::Result<[u8; KEY_LEN]> {
    let bytes = BASE64.decode(text.as_bytes()).map_err(broken)?;
    bytes.try_into().map_err(|_| broken("a key has 32 bytes"))
}
