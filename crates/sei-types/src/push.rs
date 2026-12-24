//! What a Space asks a push gateway for. Each request is signed with a key that is made for one
//! registration, and none of them says which Space, person or device it is about.
use serde::{Deserialize, Serialize};

pub const REGISTER: &str = "/v1/register";
pub const CONFIRM: &str = "/v1/confirm";
pub const SEND: &str = "/v1/send";
pub const REVOKE: &str = "/v1/revoke";
/// The header with the signature, in base64.
pub const SIGNATURE: &str = "sei-signature";
pub const PURPOSE: &str = "sei-push-request-v1";

/// What the signature is made over.
pub fn signed(path: &str, body: &[u8]) -> Vec<u8> {
    [path.as_bytes(), &[0], body].concat()
}

/// Who brings a notice to the phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Apns,
    Fcm,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Apns => "apns",
            Self::Fcm => "fcm",
        }
    }
}

/// It has no `Debug`: whoever has the token could try to reach the phone.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Register {
    /// The key that signs this and everything after it, in base64.
    pub sender: String,
    pub provider: Provider,
    pub token: String,
    /// Milliseconds since 1970. The same request does not count later.
    pub at: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registered {
    pub registration: String,
    /// Seconds that are left to confirm it.
    pub expires_in: u64,
}

/// Each `seq` is larger than the one before, so nothing counts twice.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Confirm {
    pub registration: String,
    pub seq: i64,
    /// What came to the phone.
    pub challenge: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    pub registration: String,
    pub seq: i64,
    /// Seconds after which it is of no use any more.
    pub ttl: u32,
    /// In base64. It always has the same size.
    pub sealed: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revoke {
    pub registration: String,
    pub seq: i64,
}
