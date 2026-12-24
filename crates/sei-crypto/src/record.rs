//! Frames over the encrypted connection. A frame is cut into pieces that each fit one network
//! message, and every piece says, under encryption, where it belongs. So whoever carries them
//! can neither drop, repeat, join nor cut one without the connection ending there.
use crate::Error;
use snow::TransportState;
use std::io::Read;

const TAG: usize = 16;
const PREFIX: usize = 2;
const HEADER: usize = 6;
const MAX_CIPHERTEXT: usize = u16::MAX as usize;
const MAX_DATA: usize = MAX_CIPHERTEXT - TAG - HEADER;
/// The largest network message, under the 70 KiB at which a relay hangs up.
pub const MAX_MESSAGE: usize = PREFIX + MAX_CIPHERTEXT;
/// The largest frame, compressed or not.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
const COMPRESS_FROM: usize = 1024;

const TEXT: u8 = 0;
const BINARY: u8 = 1;
const FIRST: u8 = 1;
const FINAL: u8 = 2;
const COMPRESSED: u8 = 4;

/// What a frame is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    /// `sei-rpc/1` as JSON.
    Rpc = 1,
    Terminal = 2,
    Blob = 3,
    /// A piece of plain HTTP/1.1, in either direction.
    Http = 4,
}

impl Channel {
    fn kind(self) -> u8 {
        if self == Self::Rpc { TEXT } else { BINARY }
    }
}

/// An open connection between two sides that know each other's key. After any error it does
/// nothing more.
pub struct Secure {
    state: TransportState,
    partial: Option<Partial>,
    broken: bool,
}

struct Partial {
    kind: u8,
    compressed: bool,
    total: usize,
    data: Vec<u8>,
}

impl Secure {
    pub(crate) fn new(state: TransportState) -> Self {
        Self {
            state,
            partial: None,
            broken: false,
        }
    }

    /// The network messages that carry one frame, to be sent in this order and with no other
    /// frame in between.
    pub fn seal(&mut self, channel: Channel, body: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        if self.broken {
            return Err(Error::Framing("it has ended"));
        }
        if body.len() >= MAX_FRAME {
            return Err(Error::TooLarge);
        }
        let mut frame = Vec::with_capacity(body.len() + 1);
        frame.push(channel as u8);
        frame.extend_from_slice(body);
        // Each frame on its own: nothing is learnt from one for the next.
        let packed = (frame.len() >= COMPRESS_FROM)
            .then(|| pack(&frame))
            .flatten()
            .filter(|packed| packed.len() < frame.len());
        let compressed = if packed.is_some() { COMPRESSED } else { 0 };
        let frame = packed.unwrap_or(frame);
        let total = u32::try_from(frame.len()).map_err(|_| Error::TooLarge)?;
        let last = (frame.len() - 1) / MAX_DATA;
        let sealed: Result<Vec<_>, Error> = (frame.chunks(MAX_DATA).enumerate())
            .map(|(i, data)| {
                let first = if i == 0 { FIRST } else { 0 };
                let end = if i == last { FINAL } else { 0 };
                let mut plain = Vec::with_capacity(HEADER + data.len());
                plain.extend([channel.kind(), first | end | compressed]);
                plain.extend(total.to_be_bytes());
                plain.extend_from_slice(data);
                let mut message = vec![0; PREFIX + plain.len() + TAG];
                let len = self.state.write_message(&plain, &mut message[PREFIX..])?;
                let len = u16::try_from(len).map_err(|_| Error::TooLarge)?;
                message[..PREFIX].copy_from_slice(&len.to_be_bytes());
                Ok(message)
            })
            .collect();
        self.broken = sealed.is_err();
        sealed
    }

    /// Take one network message. Returns the frame that it completes, if it does.
    pub fn open(&mut self, message: &[u8]) -> Result<Option<(Channel, Vec<u8>)>, Error> {
        if self.broken {
            return Err(Error::Framing("it has ended"));
        }
        let opened = self.piece(message);
        if opened.is_err() {
            self.broken = true;
            self.partial = None;
        }
        opened
    }

    /// Whether a frame has begun that has not ended. Closing now cut it off.
    pub fn is_mid_frame(&self) -> bool {
        self.partial.is_some()
    }

    fn piece(&mut self, message: &[u8]) -> Result<Option<(Channel, Vec<u8>)>, Error> {
        let (len, sealed) = (message.split_first_chunk::<PREFIX>())
            .ok_or(Error::Framing("a message is cut off"))?;
        if usize::from(u16::from_be_bytes(*len)) != sealed.len() || sealed.len() < HEADER + TAG {
            return Err(Error::Framing("a message has the wrong length"));
        }
        let mut plain = vec![0; sealed.len()];
        let len = self.state.read_message(sealed, &mut plain)?;
        let plain = &plain[..len];
        let (&[kind, flags, a, b, c, d], data) =
            (plain.split_first_chunk::<HEADER>()).ok_or(Error::Framing("a message is cut off"))?;
        // Checked before anything is kept, whatever the other side claims.
        let total = u32::from_be_bytes([a, b, c, d]) as usize;
        if total == 0 || total > MAX_FRAME {
            return Err(Error::TooLarge);
        }
        if flags & !(FIRST | FINAL | COMPRESSED) != 0 {
            return Err(Error::Framing("a message has an unknown mark"));
        }
        let compressed = flags & COMPRESSED != 0;
        let mut so_far = match (self.partial.take(), flags & FIRST != 0) {
            (None, true) => Partial {
                kind,
                compressed,
                total,
                data: Vec::new(),
            },
            (Some(p), false) if (p.kind, p.compressed, p.total) == (kind, compressed, total) => p,
            _ => return Err(Error::Framing("a piece of a frame is missing")),
        };
        // Every piece but the last is full, so the claimed length fixes the size of each.
        let expected = MAX_DATA.min(total - so_far.data.len());
        let complete = so_far.data.len() + data.len() == total;
        if data.len() != expected || complete != (flags & FINAL != 0) {
            return Err(Error::Framing("a piece of a frame has the wrong size"));
        }
        so_far.data.extend_from_slice(data);
        if !complete {
            self.partial = Some(so_far);
            return Ok(None);
        }
        let mut frame = match compressed {
            true => unpack(&so_far.data)?,
            false => so_far.data,
        };
        let channel = match frame.first() {
            Some(1) => Channel::Rpc,
            Some(2) => Channel::Terminal,
            Some(3) => Channel::Blob,
            Some(4) => Channel::Http,
            _ => return Err(Error::Framing("a frame is for nothing known")),
        };
        if channel.kind() != kind {
            return Err(Error::Framing("a frame is not what it was marked as"));
        }
        frame.remove(0);
        Ok(Some((channel, frame)))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn pack(frame: &[u8]) -> Option<Vec<u8>> {
    zstd::bulk::compress(frame, 0).ok()
}

/// What a browser sends is short, and packing is each side's own choice.
#[cfg(target_arch = "wasm32")]
fn pack(_: &[u8]) -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn unpacking(packed: &[u8]) -> Result<impl Read, Error> {
    zstd::stream::read::Decoder::new(packed).map_err(|_| UNPACKABLE)
}

#[cfg(target_arch = "wasm32")]
fn unpacking(packed: &[u8]) -> Result<impl Read, Error> {
    ruzstd::decoding::StreamingDecoder::new(packed).map_err(|_| UNPACKABLE)
}

const UNPACKABLE: Error = Error::Framing("a frame does not unpack");

/// Stops at the limit, whatever size the frame claims to unpack to.
fn unpack(packed: &[u8]) -> Result<Vec<u8>, Error> {
    let mut frame = Vec::new();
    (unpacking(packed)?.take(MAX_FRAME as u64 + 1))
        .read_to_end(&mut frame)
        .map_err(|_| UNPACKABLE)?;
    if frame.len() > MAX_FRAME {
        return Err(Error::TooLarge);
    }
    Ok(frame)
}

/// A side that holds the keys and lies, which only this module can write.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Identity, Responder, initiate};

    fn pair() -> (Secure, Secure) {
        let (device, host) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let (waiting, first) = initiate(&device, &host.public(), b"").unwrap();
        let (at_host, answer) = Responder::read(&host, &first).unwrap().answer(b"").unwrap();
        (waiting.finish(&answer).unwrap().0, at_host)
    }

    fn forge(from: &mut Secure, kind: u8, flags: u8, total: usize, data: &[u8]) -> Vec<u8> {
        let mut plain = vec![kind, flags];
        plain.extend(u32::try_from(total).unwrap().to_be_bytes());
        plain.extend_from_slice(data);
        let mut out = vec![0; MAX_MESSAGE];
        let len = from
            .state
            .write_message(&plain, &mut out[PREFIX..])
            .unwrap();
        out.truncate(PREFIX + len);
        out[..PREFIX].copy_from_slice(&u16::try_from(len).unwrap().to_be_bytes());
        out
    }

    #[test]
    fn protected_records_rejects_20b_forged_4gb_length_without_oom() {
        // Not even encrypted.
        let (_, mut b) = pair();
        assert!(b.open(&[0xff; 20]).is_err());
        // Encrypted by a device that is paired: nothing is kept for what it claims.
        for total in [u32::MAX as usize, MAX_FRAME + 1, 0] {
            let (mut a, mut b) = pair();
            let forged = forge(&mut a, TEXT, FIRST, total, &[]);
            assert!(matches!(b.open(&forged), Err(Error::TooLarge)), "{total}");
            assert!(b.partial.is_none() && b.broken);
        }
        // An allowed length, of which only what has come is kept.
        let (mut a, mut b) = pair();
        let first = forge(&mut a, BINARY, FIRST, MAX_FRAME, &[3; MAX_DATA]);
        assert!(b.open(&first).unwrap().is_none());
        assert!(b.partial.as_ref().unwrap().data.capacity() < 2 * MAX_DATA);
    }

    #[test]
    fn a_frame_whose_pieces_do_not_fit_together_is_refused() {
        let cases: &[(&str, u8, u8, usize, &[u8])] = &[
            ("no first piece", TEXT, FINAL, 2, b"\x01a"),
            ("ends early", TEXT, FIRST | FINAL, 9, b"\x01a"),
            ("ends late", TEXT, FIRST, 2, b"\x01a"),
            ("too much", TEXT, FIRST | FINAL, 2, b"\x01ab"),
            ("empty piece", TEXT, FIRST, 9, b""),
            ("unknown mark", TEXT, FIRST | FINAL | 8, 2, b"\x01a"),
            ("unknown channel", BINARY, FIRST | FINAL, 2, b"\x05a"),
            ("terminal as text", TEXT, FIRST | FINAL, 2, b"\x02a"),
            ("not packed", TEXT, FIRST | FINAL | COMPRESSED, 2, b"\x01a"),
        ];
        for &(name, kind, flags, total, data) in cases {
            let (mut a, mut b) = pair();
            let forged = forge(&mut a, kind, flags, total, data);
            assert!(matches!(b.open(&forged), Err(Error::Framing(_))), "{name}");
        }
        let full = &[3; MAX_DATA];
        let apart = "a piece of a frame is missing";
        let size = "a piece of a frame has the wrong size";
        for (why, kind, flags, total, data) in [
            (apart, BINARY, FIRST | FINAL, MAX_DATA + 1, "x"),
            (apart, TEXT, FINAL, MAX_DATA + 1, "x"),
            (apart, BINARY, FINAL | COMPRESSED, MAX_DATA + 1, "x"),
            (apart, BINARY, FINAL, MAX_DATA + 2, "xy"),
            (size, BINARY, FINAL, MAX_DATA + 1, "xy"),
        ] {
            let (mut a, mut b) = pair();
            let first = forge(&mut a, BINARY, FIRST, MAX_DATA + 1, full);
            assert!(b.open(&first).unwrap().is_none());
            let second = forge(&mut a, kind, flags, total, data.as_bytes());
            let refused = b.open(&second).unwrap_err();
            assert!(
                matches!(refused, Error::Framing(w) if w == why),
                "{refused}"
            );
        }
    }

    #[test]
    fn zstd_frame_compression_blocks_zip_bomb_above_hard_cap() {
        for (len, fits) in [(MAX_FRAME, true), (MAX_FRAME + 1, false), (1 << 30, false)] {
            let mut bomb = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
            std::io::copy(
                &mut std::io::Read::take(std::io::repeat(3), len as u64),
                &mut bomb,
            )
            .unwrap();
            let bomb = bomb.finish().unwrap();
            let (mut a, mut b) = pair();
            let mut opened = Ok(None);
            let last = (bomb.len() - 1) / MAX_DATA;
            for (i, data) in bomb.chunks(MAX_DATA).enumerate() {
                let first = if i == 0 { FIRST } else { 0 };
                let end = if i == last { FINAL } else { 0 };
                let flags = COMPRESSED | first | end;
                opened = b.open(&forge(&mut a, BINARY, flags, bomb.len(), data));
            }
            match fits {
                true => assert_eq!(opened.unwrap().unwrap().1.len(), MAX_FRAME - 1),
                false => assert!(matches!(opened, Err(Error::TooLarge)), "{len}"),
            }
        }
    }
}
