//! A notice for one phone, which passes others on its way. Whoever carries it sees that there is
//! one: not what it says, how long that is, or which Space it is from. The phone has a key for
//! this alone, so what shows notices never needs the key of its connection.
//!
//! It is HPKE (RFC 9180, base mode, X25519, HKDF-SHA256, ChaCha20-Poly1305) around the Space's
//! signature, the length of the text, the text, and zeros. The registration is the associated data.
use crate::{Error, KEY_LEN, PublicKey, SIGNATURE_LEN, Signer, verify};
use hpke::{
    Deserializable, Kem as _, OpModeR, OpModeS, Serializable, aead::ChaCha20Poly1305,
    kdf::HkdfSha256, kem::X25519HkdfSha256 as Kem, single_shot_open, single_shot_seal,
};
use zeroize::Zeroizing;

const INFO: &[u8] = b"sei-push-v1";
const PURPOSE: &str = "sei-push-notice-v1";
const PLAIN: usize = 2048;
/// The most that one can say.
pub const MAX_TEXT: usize = PLAIN - SIGNATURE_LEN - 2;
/// What each of them takes, sealed.
pub const SEALED: usize = KEY_LEN + PLAIN + 16;

/// What a phone opens its notices with.
pub struct PushKey(<Kem as hpke::Kem>::PrivateKey);

impl PushKey {
    pub fn generate() -> Result<Self, Error> {
        Self::from_private(&Zeroizing::new(crate::random()?))
    }

    pub fn from_private(private: &[u8; KEY_LEN]) -> Result<Self, Error> {
        let key = <Kem as hpke::Kem>::PrivateKey::from_bytes(private);
        key.map(Self).map_err(|_| Error::Unverified)
    }

    /// For what keeps it on the phone. It must go nowhere else.
    pub fn private(&self) -> Zeroizing<[u8; KEY_LEN]> {
        Zeroizing::new(self.0.to_bytes().into())
    }

    pub fn public(&self) -> PublicKey {
        Kem::sk_to_pk(&self.0).to_bytes().into()
    }

    /// What `space` had to say to this phone through `registration`.
    pub fn open(
        &self,
        space: &PublicKey,
        registration: &str,
        sealed: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let bad = |_| Error::Unverified;
        if sealed.len() != SEALED {
            return Err(Error::Framing("a notice of another size"));
        }
        let (key, rest) = sealed.split_at(KEY_LEN);
        let key = <Kem as hpke::Kem>::EncappedKey::from_bytes(key).map_err(bad)?;
        let plain = single_shot_open::<ChaCha20Poly1305, HkdfSha256, Kem>(
            &OpModeR::Base,
            &self.0,
            &key,
            INFO,
            rest,
            registration.as_bytes(),
        );
        let plain = Zeroizing::new(plain.map_err(bad)?);
        let (signature, rest) = plain.split_at(SIGNATURE_LEN);
        let (length, rest) = rest.split_at(2);
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        let text = rest.get(..length).ok_or(Error::Unverified)?;
        let signature = signature.try_into().map_err(|_| Error::Unverified)?;
        let said = statement(&self.public(), registration, text);
        match verify(space, PURPOSE, &said, signature) {
            true => Ok(text.to_vec()),
            false => Err(Error::Unverified),
        }
    }
}

/// Only the phone with the key `to` can read it, and it can tell that `space` wrote it.
pub fn seal(
    space: &Signer,
    to: &PublicKey,
    registration: &str,
    text: &[u8],
) -> Result<Vec<u8>, Error> {
    if text.len() > MAX_TEXT {
        return Err(Error::TooLarge);
    }
    let signature = space.sign(PURPOSE, &statement(to, registration, text));
    let mut plain = Zeroizing::new(vec![0; PLAIN]);
    let (head, rest) = plain.split_at_mut(SIGNATURE_LEN);
    head.copy_from_slice(&signature);
    rest[..2].copy_from_slice(&(text.len() as u16).to_be_bytes());
    rest[2..2 + text.len()].copy_from_slice(text);
    let to = <Kem as hpke::Kem>::PublicKey::from_bytes(to).map_err(|_| Error::Unverified)?;
    let (key, sealed) = single_shot_seal::<ChaCha20Poly1305, HkdfSha256, Kem>(
        &OpModeS::Base,
        &to,
        INFO,
        &plain,
        registration.as_bytes(),
    )
    .map_err(|_| Error::Unverified)?;
    Ok([key.to_bytes().as_slice(), &sealed].concat())
}

/// Whom it is for is signed too: a phone could seal what it got once more, for another one.
fn statement(to: &PublicKey, registration: &str, text: &[u8]) -> Vec<u8> {
    [to, registration.as_bytes(), &[0], text].concat()
}

/// The key that a Space shows a gateway for one registration. Nobody can tell from two of them
/// that they are of one Space, and a Space with other keys does not have it.
pub fn sender(space: &Signer, salt: &[u8]) -> Result<Signer, Error> {
    let mut seed = Zeroizing::new([0; KEY_LEN]);
    hkdf::Hkdf::<sha2::Sha256>::new(Some(salt), &*space.private())
        .expand(b"sei-push-sender-v1", &mut *seed)
        .map_err(|_| Error::Unverified)?;
    Ok(Signer::from_private(&seed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_right_phone_reads_a_notice_and_only_from_the_right_space() {
        let (space, other) = (Signer::generate().unwrap(), Signer::generate().unwrap());
        let (phone, thief) = (PushKey::generate().unwrap(), PushKey::generate().unwrap());
        let sealed = seal(&space, &phone.public(), "r1", b"hello").unwrap();
        assert_eq!(
            phone.open(&space.public(), "r1", &sealed).unwrap(),
            b"hello"
        );
        assert!(thief.open(&space.public(), "r1", &sealed).is_err());
        assert!(phone.open(&other.public(), "r1", &sealed).is_err());
        assert!(phone.open(&space.public(), "r2", &sealed).is_err());
        for at in [0, KEY_LEN, SEALED - 1] {
            let mut changed = sealed.clone();
            changed[at] ^= 1;
            assert!(phone.open(&space.public(), "r1", &changed).is_err(), "{at}");
        }
        assert!(phone.open(&space.public(), "r1", &sealed[1..]).is_err());

        // Its size says nothing, and neither do two that say the same.
        let long = seal(&space, &phone.public(), "r1", &[b'x'; MAX_TEXT]).unwrap();
        assert_eq!((long.len(), sealed.len()), (SEALED, SEALED));
        assert_eq!(
            phone.open(&space.public(), "r1", &long).unwrap().len(),
            MAX_TEXT
        );
        assert_ne!(
            seal(&space, &phone.public(), "r1", b"hello").unwrap(),
            sealed
        );
        assert!(seal(&space, &phone.public(), "r1", &[0; MAX_TEXT + 1]).is_err());
        // A key that leads to no secret at all.
        assert!(seal(&space, &[0; KEY_LEN], "r1", b"hello").is_err());

        // What the thief was sent does not pass for something sent to the phone.
        let theirs = seal(&space, &thief.public(), "r1", b"hello").unwrap();
        let text = statement(&thief.public(), "r1", b"hello");
        let signed = space.sign(PURPOSE, &text);
        assert!(!verify(
            &space.public(),
            PURPOSE,
            &statement(&phone.public(), "r1", b"hello"),
            &signed
        ));
        assert!(phone.open(&space.public(), "r1", &theirs).is_err());
    }

    #[test]
    fn a_gateway_sees_another_key_for_each_registration() {
        let space = Signer::generate().unwrap();
        let key = |space: &Signer, salt: &[u8]| sender(space, salt).unwrap().public();
        assert_eq!(key(&space, b"a"), key(&space, b"a"));
        assert_ne!(key(&space, b"a"), key(&space, b"b"));
        assert_ne!(key(&space, b"a"), space.public());
        assert_ne!(key(&space, b"a"), key(&Signer::generate().unwrap(), b"a"));
    }

    /// The same file is opened by other implementations.
    #[test]
    fn the_shared_example_opens() {
        let of: std::collections::HashMap<&str, &str> =
            include_str!("../../../conformance/push-1.0/example.txt")
                .lines()
                .filter_map(|line| line.split_once(' '))
                .collect();
        let bytes = |name: &str| -> Vec<u8> {
            let hex = of[name].as_bytes().chunks(2);
            hex.map(|two| u8::from_str_radix(std::str::from_utf8(two).unwrap(), 16).unwrap())
                .collect()
        };
        let key = |name: &str| -> [u8; KEY_LEN] { bytes(name).try_into().unwrap() };
        let phone = PushKey::from_private(&key("push_private")).unwrap();
        let text = phone.open(
            &key("space_signing_public"),
            of["registration"],
            &bytes("sealed"),
        );
        assert_eq!(text.unwrap(), of["text"].as_bytes());
    }
}
