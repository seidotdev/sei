//! Signed statements about where a Space is. They hold without a connection to it, so they may go
//! any way, and a device that was away finds its Space again without pairing anew.
use crate::{
    identity::{Host, broken, key},
    offer::Paths,
};
use data_encoding::{BASE64, BASE64URL_NOPAD};
use sei_crypto::{SIGNATURE_LEN, Signer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io;

const HANDOFF: &str = "sei-handoff/1";
const RECEIPT: &str = "sei-receipt/1";
const ADDRESS: &str = "sei-address/1";

/// The text that was signed, exactly as it was, and the signature.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Signed {
    body: String,
    signature: String,
}

impl Signed {
    fn make(purpose: &str, value: &impl Serialize, signer: &Signer) -> io::Result<Self> {
        let body = serde_json::to_string(value)?;
        let signature = BASE64.encode(&signer.sign(purpose, body.as_bytes()));
        Ok(Self { body, signature })
    }

    fn open<T: DeserializeOwned>(&self, purpose: &str, signing: &str) -> io::Result<T> {
        let signature = BASE64.decode(self.signature.as_bytes()).map_err(broken)?;
        let signature: [u8; SIGNATURE_LEN] =
            (signature.try_into()).map_err(|_| broken("a signature has 64 bytes"))?;
        if !sei_crypto::verify(&key(signing)?, purpose, self.body.as_bytes(), &signature) {
            return Err(broken("the signature is not from the expected key"));
        }
        Ok(serde_json::from_str(&self.body)?)
    }
}

/// The public halves of a host's keys.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Keys {
    pub noise: String,
    pub signing: String,
}

impl Host {
    pub fn keys(&self) -> Keys {
        Keys {
            noise: BASE64.encode(&self.noise.public()),
            signing: BASE64.encode(&self.signing.public()),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The Space goes on at the new host, and no longer here.
    Move,
    /// A new Space may read this one's history.
    Clone,
    /// For no host in particular, so it gives no right to go on.
    Backup,
}

/// What a host asks for before a Space is sent to it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Request {
    /// Names this one transfer.
    pub transfer: String,
    pub keys: Keys,
}

/// What a package is and whom it is for, signed by the host it comes from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Handoff {
    pub kind: Kind,
    pub space_id: String,
    pub generation: i64,
    pub to: Option<Request>,
    /// The digest of the package's list of files.
    pub snapshot: String,
}

impl Handoff {
    pub fn sign(&self, signer: &Signer) -> io::Result<Signed> {
        Signed::make(HANDOFF, self, signer)
    }

    pub fn open(signed: &Signed, signing: &str) -> io::Result<Self> {
        signed.open(HANDOFF, signing)
    }
}

/// How a transfer ended at the new host, signed by that host.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Receipt {
    pub transfer: String,
    /// The Space goes on there. Otherwise it never will: that host gave the request up.
    pub accepted: bool,
}

impl Receipt {
    pub fn sign(&self, signer: &Signer) -> io::Result<Signed> {
        Signed::make(RECEIPT, self, signer)
    }

    pub fn open(signed: &Signed, signing: &str) -> io::Result<Self> {
        signed.open(RECEIPT, signing)
    }
}

/// Where a Space can be reached, signed by the host that has it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Address {
    pub space_id: String,
    pub generation: i64,
    /// Milliseconds since 1970. An older address never replaces a newer one.
    pub at: i64,
    pub paths: Paths,
}

/// All that a device needs to find its Space again, from the last host it knew on.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Notice {
    /// Each move, signed by the host the Space left.
    pub moves: Vec<Signed>,
    pub address: Signed,
}

impl Notice {
    pub fn new(moves: Vec<Signed>, address: &Address, signer: &Signer) -> io::Result<Self> {
        let address = Signed::make(ADDRESS, address, signer)?;
        Ok(Self { moves, address })
    }

    pub(crate) fn address(&self, signing: &str) -> io::Result<Address> {
        self.address.open(ADDRESS, signing)
    }
}

/// A statement as text to copy. `prefix` says what it is.
pub fn encode(prefix: &str, value: &impl Serialize) -> io::Result<String> {
    Ok(prefix.to_owned() + &BASE64URL_NOPAD.encode(&serde_json::to_vec(value)?))
}

pub fn decode<T: DeserializeOwned>(prefix: &str, text: &str) -> io::Result<T> {
    (text.trim().strip_prefix(prefix))
        .and_then(|text| BASE64URL_NOPAD.decode(text.as_bytes()).ok())
        .and_then(|json| serde_json::from_slice(&json).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("this is not whole: the text to copy starts with {prefix}"),
            )
        })
}

/// Links behind the `#`, like an invitation, though nothing in one is secret.
pub const LINK: &str = "https://app.sei.dev/#space=";
