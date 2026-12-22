//! `Noise_IK`: both sides prove their key in one round trip, and the caller's key is never on
//! the wire in the clear.
use crate::{Error, Secure};
use curve25519_dalek::{MontgomeryPoint, traits::IsIdentity};
use snow::{
    Builder, HandshakeState,
    params::{CipherChoice, DHChoice, HashChoice},
    resolvers::{CryptoResolver, DefaultResolver},
    types::{Cipher, Dh, Hash, Random},
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const PATTERN: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
/// Both sides mix it in, so that a later protocol cannot be talked down to this one.
const PROLOGUE: &[u8] = b"sei-link/1";
pub const KEY_LEN: usize = 32;
/// A handshake message carries keys and an invitation, never content.
const MAX_PAYLOAD: usize = 4096;
/// Two keys and two tags, the most that either message adds to its payload.
const OVERHEAD: usize = 2 * KEY_LEN + 2 * 16;

pub type PublicKey = [u8; KEY_LEN];

/// The key a Space or a device is known by.
pub struct Identity(Key);

impl Identity {
    pub fn generate() -> Result<Self, Error> {
        let mut rng = (DefaultResolver.resolve_rng()).ok_or(Error::Unverified)?;
        let mut key = Key::default();
        key.generate(&mut *rng)?;
        Ok(Self(key))
    }

    pub fn from_private(private: &[u8; KEY_LEN]) -> Self {
        let mut key = Key::default();
        key.set(private);
        Self(key)
    }

    /// For the file that keeps it. It must go nowhere else.
    pub fn private(&self) -> Zeroizing<[u8; KEY_LEN]> {
        Zeroizing::new(self.0.private)
    }

    pub fn public(&self) -> PublicKey {
        self.0.public
    }

    fn builder(&self) -> Result<Builder<'_>, Error> {
        let pattern = PATTERN.parse().map_err(|_| Error::Unverified)?;
        Ok(Builder::with_resolver(pattern, Box::new(Resolver))
            .local_private_key(&self.0.private)?
            .prologue(PROLOGUE)?)
    }
}

/// The side that connects, after its first message.
pub struct Initiator(Box<HandshakeState>);

/// Start towards a host whose key is known already. `payload` is encrypted, but the message can
/// be replayed by whoever carries it, so nothing may be decided on it alone.
pub fn initiate(
    me: &Identity,
    host: &PublicKey,
    payload: &[u8],
) -> Result<(Initiator, Vec<u8>), Error> {
    let mut state = me.builder()?.remote_public_key(host)?.build_initiator()?;
    let message = write(&mut state, payload)?;
    Ok((Initiator(Box::new(state)), message))
}

impl Initiator {
    /// Take the answer. Only the host that was named can have written it.
    pub fn finish(mut self, answer: &[u8]) -> Result<(Secure, Vec<u8>), Error> {
        let payload = read(&mut self.0, answer)?;
        Ok((Secure::new(self.0.into_transport_mode()?), payload))
    }
}

/// The side that was called, after it read the first message.
pub struct Responder {
    state: Box<HandshakeState>,
    peer: PublicKey,
    payload: Vec<u8>,
}

impl Responder {
    pub fn read(me: &Identity, message: &[u8]) -> Result<Self, Error> {
        let mut state = Box::new(me.builder()?.build_responder()?);
        let payload = read(&mut state, message)?;
        let peer = (state.get_remote_static())
            .and_then(|key| key.try_into().ok())
            .ok_or(Error::Unverified)?;
        Ok(Self {
            state,
            peer,
            payload,
        })
    }

    /// Whose key it is. That they are here now is known only once a record of theirs opens.
    pub fn peer(&self) -> &PublicKey {
        &self.peer
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    pub fn answer(mut self, payload: &[u8]) -> Result<(Secure, Vec<u8>), Error> {
        let message = write(&mut self.state, payload)?;
        Ok((Secure::new(self.state.into_transport_mode()?), message))
    }
}

fn write(state: &mut HandshakeState, payload: &[u8]) -> Result<Vec<u8>, Error> {
    if payload.len() > MAX_PAYLOAD {
        return Err(Error::TooLarge);
    }
    let mut message = vec![0; payload.len() + OVERHEAD];
    let len = state.write_message(payload, &mut message)?;
    message.truncate(len);
    Ok(message)
}

fn read(state: &mut HandshakeState, message: &[u8]) -> Result<Vec<u8>, Error> {
    if message.len() > MAX_PAYLOAD + OVERHEAD {
        return Err(Error::TooLarge);
    }
    let mut payload = vec![0; message.len()];
    let len = state.read_message(message, &mut payload)?;
    payload.truncate(len);
    Ok(payload)
}

/// The library's own key type leaves the one-time private key in memory after use.
#[derive(Default, Zeroize, ZeroizeOnDrop)]
struct Key {
    private: [u8; KEY_LEN],
    public: PublicKey,
}

impl Dh for Key {
    fn name(&self) -> &'static str {
        "25519"
    }

    fn pub_len(&self) -> usize {
        KEY_LEN
    }

    fn priv_len(&self) -> usize {
        KEY_LEN
    }

    fn set(&mut self, private: &[u8]) {
        self.private.copy_from_slice(private);
        self.public = MontgomeryPoint::mul_base_clamped(self.private).to_bytes();
    }

    fn generate(&mut self, rng: &mut dyn Random) -> Result<(), snow::Error> {
        let mut private = Zeroizing::new([0; KEY_LEN]);
        rng.try_fill_bytes(&mut *private)?;
        self.set(&*private);
        Ok(())
    }

    fn pubkey(&self) -> &[u8] {
        &self.public
    }

    fn privkey(&self) -> &[u8] {
        &self.private
    }

    fn dh(&self, public: &[u8], out: &mut [u8]) -> Result<(), snow::Error> {
        let public: PublicKey = (public.get(..KEY_LEN))
            .and_then(|key| key.try_into().ok())
            .ok_or(snow::Error::Dh)?;
        let shared = MontgomeryPoint(public).mul_clamped(self.private);
        // A key made so that the secret is the same for everyone.
        if shared.is_identity() {
            return Err(snow::Error::Dh);
        }
        let shared = Zeroizing::new(shared.to_bytes());
        (out.get_mut(..KEY_LEN).ok_or(snow::Error::Dh)?).copy_from_slice(&*shared);
        Ok(())
    }
}

struct Resolver;

impl CryptoResolver for Resolver {
    fn resolve_rng(&self) -> Option<Box<dyn Random>> {
        DefaultResolver.resolve_rng()
    }

    fn resolve_dh(&self, choice: &DHChoice) -> Option<Box<dyn Dh>> {
        matches!(choice, DHChoice::Curve25519).then(|| Box::<Key>::default() as Box<dyn Dh>)
    }

    fn resolve_hash(&self, choice: &HashChoice) -> Option<Box<dyn Hash>> {
        DefaultResolver.resolve_hash(choice)
    }

    fn resolve_cipher(&self, choice: &CipherChoice) -> Option<Box<dyn Cipher>> {
        DefaultResolver.resolve_cipher(choice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_keys_are_wiped_and_a_forced_secret_is_refused() {
        fn wiped<T: ZeroizeOnDrop>() {}
        wiped::<Key>();
        let mut key = Key::default();
        key.set(&[7; KEY_LEN]);
        assert!(key.dh(&[0; KEY_LEN], &mut [0; KEY_LEN]).is_err());
        key.zeroize();
        assert_eq!((key.private, key.public), ([0; KEY_LEN], [0; KEY_LEN]));
        // The published vector, so that both the clamping and the byte order are the usual ones.
        let hex = |s: &str| -> [u8; 32] {
            std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        };
        key.set(&hex(
            "a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4",
        ));
        let theirs = hex("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c");
        let mut shared = [0; 32];
        key.dh(&theirs, &mut shared).unwrap();
        assert_eq!(
            shared,
            hex("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552")
        );
    }

    #[test]
    fn a_side_that_does_not_name_this_protocol_is_not_understood() {
        let (device, host) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let mut other = Builder::with_resolver(PATTERN.parse().unwrap(), Box::new(Resolver))
            .local_private_key(&device.0.private)
            .and_then(|b| b.remote_public_key(&host.0.public))
            .and_then(Builder::build_initiator)
            .unwrap();
        let first = write(&mut other, b"").unwrap();
        assert!(Responder::read(&host, &first).is_err());
    }
}
