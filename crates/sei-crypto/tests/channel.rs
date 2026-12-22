//! What someone who carries the messages can see, and what they can do to them.
use sei_crypto::{Channel, Error, Identity, MAX_FRAME, MAX_MESSAGE, Responder, Secure, initiate};

fn pair() -> (Secure, Secure) {
    let (device, host) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (waiting, first) = initiate(&device, &host.public(), b"").unwrap();
    let (at_host, answer) = Responder::read(&host, &first).unwrap().answer(b"").unwrap();
    (waiting.finish(&answer).unwrap().0, at_host)
}

/// Bytes that do not compress, so that a frame really is cut into pieces.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect()
}

fn open_all(at: &mut Secure, messages: &[Vec<u8>]) -> Option<(Channel, Vec<u8>)> {
    let (last, before) = messages.split_last().unwrap();
    for message in before {
        assert!(at.open(message).unwrap().is_none());
        assert!(at.is_mid_frame());
    }
    at.open(last).unwrap()
}

#[test]
fn noise_ik_handshake_hides_client_static_key_from_relay_and_zeroizes_ephemerals() {
    let (device, host) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (waiting, first) = initiate(&device, &host.public(), b"one-time-token").unwrap();
    let called = Responder::read(&host, &first).unwrap();
    assert_eq!(called.peer(), &device.public());
    assert_eq!(called.payload(), b"one-time-token");
    let (mut at_host, answer) = called.answer(b"welcome").unwrap();
    let (mut at_device, payload) = waiting.finish(&answer).unwrap();
    assert_eq!(payload, b"welcome");
    let request = at_device.seal(Channel::Rpc, b"a secret prompt").unwrap();
    let (channel, body) = open_all(&mut at_host, &request).unwrap();
    assert_eq!(
        (channel, &body[..]),
        (Channel::Rpc, &b"a secret prompt"[..])
    );

    let carried = [&first[..], &answer, &request.concat()].concat();
    let sees = |what: &[u8]| carried.windows(what.len()).any(|seen| seen == what);
    assert!(!sees(&device.public()) && !sees(&host.public()));
    assert!(!sees(b"one-time-token") && !sees(b"welcome") && !sees(b"secret"));
    // The one-time keys are new each time, so the same call never looks the same.
    let again = initiate(&device, &host.public(), b"one-time-token")
        .unwrap()
        .1;
    assert_ne!(first[..32], again[..32]);
    // That they are wiped is checked next to the key type, which is private.
    assert_eq!(
        Identity::from_private(&device.private()).public(),
        device.public()
    );
}

#[test]
fn only_the_host_that_was_named_can_answer() {
    let (device, host) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let other = Identity::generate().unwrap();
    let (waiting, first) = initiate(&device, &host.public(), b"").unwrap();
    assert!(matches!(
        Responder::read(&other, &first),
        Err(Error::Unverified)
    ));
    // Another host answers a call of its own making.
    let (_, to_other) = initiate(&device, &other.public(), b"").unwrap();
    let (_, answer) = Responder::read(&other, &to_other)
        .unwrap()
        .answer(b"")
        .unwrap();
    assert!(waiting.finish(&answer).is_err());
    // A key of small order would give everyone the same secret.
    assert!(initiate(&device, &[0; 32], b"").is_err());
    // A replayed first message is read, but whoever replays it cannot go on from there.
    let (mut at_host, _) = Responder::read(&host, &first).unwrap().answer(b"").unwrap();
    assert!(at_host.open(&noise(40)).is_err());
}

#[test]
fn noise_ik_rejects_replay_out_of_order_and_tampered_frames() {
    let sealed = |from: &mut Secure, body: &[u8]| from.seal(Channel::Rpc, body).unwrap().remove(0);

    let (mut a, mut b) = pair();
    let one = sealed(&mut a, b"one");
    assert!(b.open(&one).unwrap().is_some());
    assert!(matches!(b.open(&one), Err(Error::Unverified)), "a replay");
    let two = sealed(&mut a, b"two");
    assert!(b.open(&two).is_err(), "nothing is taken after a failure");
    assert!(b.seal(Channel::Rpc, b"x").is_err());

    let (mut a, mut b) = pair();
    let (_one, two) = (sealed(&mut a, b"one"), sealed(&mut a, b"two"));
    assert!(
        matches!(b.open(&two), Err(Error::Unverified)),
        "out of order"
    );

    let len = sealed(&mut pair().0, b"one").len();
    for bit in 0..len * 8 {
        let (mut a, mut b) = pair();
        let mut one = sealed(&mut a, b"one");
        one[bit / 8] ^= 1 << (bit % 8);
        assert!(b.open(&one).is_err(), "bit {bit}");
    }
    // What one side sends is not taken as sent by the other.
    let (mut a, _) = pair();
    let one = sealed(&mut a, b"one");
    assert!(a.open(&one).is_err());
}

#[test]
fn frames_of_every_size_arrive_whole() {
    let (mut a, mut b) = pair();
    let piece = MAX_MESSAGE - 2 - 16 - 6;
    for len in [0, 1, 1023, 1024, piece - 1, piece, 3 * piece, MAX_FRAME - 1] {
        let body = noise(len);
        let messages = a.seal(Channel::Blob, &body).unwrap();
        assert_eq!(messages.len(), (len + 1).div_ceil(piece), "{len}");
        assert!(messages.iter().all(|m| m.len() <= MAX_MESSAGE));
        let (channel, got) = open_all(&mut b, &messages).unwrap();
        assert!(channel == Channel::Blob && got == body, "{len}");
        assert!(!b.is_mid_frame());
    }
    assert!(matches!(
        a.seal(Channel::Blob, &noise(MAX_FRAME)),
        Err(Error::TooLarge)
    ));
    // Text that repeats itself is packed, and comes out as it was.
    let body = b"again and again ".repeat(60_000);
    let messages = a.seal(Channel::Rpc, &body).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(open_all(&mut b, &messages).unwrap(), (Channel::Rpc, body));
}

#[test]
fn protected_records_detects_relay_chunk_truncation_and_frame_merge() {
    let (mut a, mut b) = pair();
    let long = a.seal(Channel::Blob, &noise(100_000)).unwrap();
    let next = a.seal(Channel::Rpc, b"next").unwrap();
    assert!(b.open(&long[0]).unwrap().is_none());
    assert!(b.open(&next[0]).is_err(), "the last piece was held back");

    let (mut a, mut b) = pair();
    let (one, two) = (
        a.seal(Channel::Rpc, b"one").unwrap().concat(),
        a.seal(Channel::Rpc, b"two").unwrap().concat(),
    );
    assert!(b.open(&[one, two].concat()).is_err(), "two frames in one");

    for cut in [0, 1, 2, 20] {
        let (mut a, mut b) = pair();
        let one = a.seal(Channel::Rpc, b"one").unwrap().concat();
        assert!(b.open(&one[..cut]).is_err(), "cut at {cut}");
    }
}
