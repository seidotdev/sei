//! What a phone needs to read its notices. It works without a connection, so the part of an
//! application that only shows notices can do it, and needs no other key than this one.
use crate::{
    Error,
    keys::{broken, key},
};
use data_encoding::BASE64;
use sei_crypto::push;

/// A key for notices alone, in base64. The private half goes nowhere but to what shows them.
pub struct PushKey {
    pub private: String,
    pub public: String,
}

pub fn new_key() -> Result<PushKey, Error> {
    let made = push::PushKey::generate()?;
    Ok(PushKey {
        private: BASE64.encode(&*made.private()),
        public: BASE64.encode(&made.public()),
    })
}

/// The JSON in a notice, if the Space with `space_key` sealed it for this phone and registration.
/// A caller drops one whose `seq` is not above the last one's: somebody sent that again.
pub fn open(
    private: &str,
    space_key: &str,
    registration: &str,
    sealed: &str,
) -> Result<String, Error> {
    let bad = |e: std::io::Error| Error::Broken(e.to_string());
    let sealed = BASE64
        .decode(sealed.as_bytes())
        .map_err(broken)
        .map_err(bad)?;
    let private = push::PushKey::from_private(&key(private).map_err(bad)?)?;
    let text = private.open(&key(space_key).map_err(bad)?, registration, &sealed)?;
    String::from_utf8(text).map_err(|e| Error::Broken(e.to_string()))
}
