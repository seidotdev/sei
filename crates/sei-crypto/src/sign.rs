//! A second key, for statements that outlive a connection or go to somebody who is not on it. It
//! never encrypts, and the connection's key never signs.
use crate::{Error, KEY_LEN, PublicKey};
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use zeroize::Zeroizing;

pub const SIGNATURE_LEN: usize = 64;

pub struct Signer(SigningKey);

impl Signer {
    pub fn generate() -> Result<Self, Error> {
        let private = Zeroizing::new(crate::random()?);
        Ok(Self::from_private(&private))
    }

    pub fn from_private(private: &[u8; KEY_LEN]) -> Self {
        Self(SigningKey::from_bytes(private))
    }

    /// For the file that keeps it. It must go nowhere else.
    pub fn private(&self) -> Zeroizing<[u8; KEY_LEN]> {
        Zeroizing::new(self.0.to_bytes())
    }

    pub fn public(&self) -> PublicKey {
        self.0.verifying_key().to_bytes()
    }

    /// `purpose` keeps a signature made for one thing from passing for another.
    pub fn sign(&self, purpose: &str, message: &[u8]) -> [u8; SIGNATURE_LEN] {
        use ed25519_dalek::ed25519::signature::Signer as _;
        self.0.sign(&statement(purpose, message)).to_bytes()
    }
}

pub fn verify(
    public: &PublicKey,
    purpose: &str,
    message: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> bool {
    VerifyingKey::from_bytes(public).is_ok_and(|key| {
        key.verify_strict(
            &statement(purpose, message),
            &Signature::from_bytes(signature),
        )
        .is_ok()
    })
}

fn statement(purpose: &str, message: &[u8]) -> Vec<u8> {
    [purpose.as_bytes(), &[0], message].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_is_good_for_one_key_purpose_and_message() {
        let (key, other) = (Signer::generate().unwrap(), Signer::generate().unwrap());
        let signed = key.sign("a", b"text");
        assert!(verify(&key.public(), "a", b"text", &signed));
        assert!(!verify(&other.public(), "a", b"text", &signed));
        assert!(!verify(&key.public(), "b", b"text", &signed));
        assert!(!verify(&key.public(), "a", b"texts", &signed));
    }
}
