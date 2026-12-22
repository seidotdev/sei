//! Something too large for one answer: sent in pieces, no faster than the receiver confirms, and
//! only good once all of it proved to be what was promised. An interrupted one goes on where it
//! stopped.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use tokio::io::{AsyncRead, AsyncReadExt};

/// The first byte of such a piece. A frame of JSON never starts with it.
pub const MARK: u8 = 3;
const PIECE: usize = 32 * 1024;
/// What may be on the way unconfirmed.
const WINDOW: usize = 256 * 1024;
const HEADER: usize = 1 + 16 + 4 + 1;
const CHUNK: u8 = 0;
const EOF: u8 = 1;
const ACK: u8 = 2;

fn damaged(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// What comes, told before its first piece.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Promise {
    pub stream_id: String,
    pub byte_length: u64,
    pub sha256: String,
    /// Where it goes on.
    pub offset: u64,
}

fn piece(id: &[u8; 16], seq: u32, flag: u8, bytes: &[u8]) -> Vec<u8> {
    let mut piece = Vec::with_capacity(HEADER + bytes.len());
    piece.push(MARK);
    piece.extend(id);
    piece.extend(seq.to_be_bytes());
    piece.push(flag);
    piece.extend(bytes);
    piece
}

fn parse<'a>(id: &[u8; 16], piece: &'a [u8]) -> io::Result<(u32, u8, &'a [u8])> {
    let bad = || damaged("a piece of something else arrived");
    let (header, bytes) = piece.split_first_chunk::<HEADER>().ok_or_else(bad)?;
    if header[0] != MARK || header[1..17] != id[..] {
        return Err(bad());
    }
    let seq = u32::from_be_bytes(header[17..21].try_into().expect("4 bytes"));
    Ok((seq, header[21], bytes))
}

pub struct Sending<R> {
    from: R,
    promise: Promise,
    id: [u8; 16],
    seq: u32,
    /// Read so far, sent or not.
    at: u64,
    hash: Sha256,
    ended: bool,
}

impl<R: AsyncRead + Unpin> Sending<R> {
    /// `from` gives all of it, also what comes before `offset`: the end proves the whole.
    pub fn new(from: R, byte_length: u64, sha256: String, offset: u64) -> io::Result<Self> {
        let id = sei_crypto::random::<16>().map_err(|e| io::Error::other(e.to_string()))?;
        let promise = Promise {
            stream_id: data_encoding::HEXLOWER.encode(&id),
            byte_length,
            sha256,
            offset,
        };
        Ok(Self {
            from,
            promise,
            id,
            seq: 0,
            at: 0,
            hash: Sha256::new(),
            ended: false,
        })
    }

    pub fn promise(&self) -> &Promise {
        &self.promise
    }

    /// The next pieces to send, after which the receiver confirms. None once the end was given.
    pub async fn window(&mut self) -> io::Result<Option<Vec<Vec<u8>>>> {
        if self.ended {
            return Ok(None);
        }
        let (mut pieces, mut unconfirmed) = (Vec::new(), 0);
        let mut buffer = vec![0; PIECE];
        while unconfirmed < WINDOW {
            // Up to where the receiver goes on, it is only read.
            let edge = match self.at < self.promise.offset {
                true => self.promise.offset,
                false => self.promise.byte_length,
            };
            let most = usize::try_from(edge - self.at).map_or(PIECE, |left| left.min(PIECE));
            if most == 0 {
                let digest = self.hash.finalize_reset();
                let more = self.from.read(&mut buffer).await? != 0;
                if more || data_encoding::HEXLOWER.encode(&digest) != self.promise.sha256 {
                    return Err(damaged("what is stored is damaged"));
                }
                pieces.push(piece(&self.id, self.seq, EOF, &digest));
                self.ended = true;
                break;
            }
            let n = self.from.read(&mut buffer[..most]).await?;
            if n == 0 {
                return Err(damaged("what is stored is cut off"));
            }
            self.hash.update(&buffer[..n]);
            if self.at >= self.promise.offset {
                pieces.push(piece(&self.id, self.seq, CHUNK, &buffer[..n]));
                self.seq += 1;
                unconfirmed += n;
            }
            self.at += n as u64;
        }
        Ok(Some(pieces))
    }

    /// Whether the end was given. It needs no confirmation.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Whether `answer` confirms everything that was sent.
    pub fn confirmed(&self, answer: &[u8]) -> bool {
        matches!(parse(&self.id, answer), Ok((seq, ACK, [])) if seq == self.seq)
    }
}

pub struct Taking {
    promise: Promise,
    id: [u8; 16],
    seq: u32,
    at: u64,
    unconfirmed: usize,
    hash: Sha256,
}

pub enum Taken {
    More,
    /// Send this, for more to come.
    Confirm(Vec<u8>),
    /// All of it is there, and it is what was promised.
    Whole,
}

impl Taking {
    /// `hash` has seen the `offset` bytes that are there already.
    pub fn new(promise: Promise, offset: u64, hash: Sha256) -> io::Result<Self> {
        let id = data_encoding::HEXLOWER
            .decode(promise.stream_id.as_bytes())
            .ok();
        let id = id.and_then(|id| id.try_into().ok());
        let id = id.ok_or_else(|| damaged("what comes has no name"))?;
        if promise.offset != offset || offset > promise.byte_length {
            return Err(damaged("it goes on somewhere else"));
        }
        Ok(Self {
            promise,
            id,
            seq: 0,
            at: offset,
            unconfirmed: 0,
            hash,
        })
    }

    pub fn take(&mut self, piece_: &[u8], to: &mut impl Write) -> io::Result<Taken> {
        let (seq, flag, bytes) = parse(&self.id, piece_)?;
        if seq != self.seq {
            return Err(damaged("a piece is missing"));
        }
        let left = self.promise.byte_length - self.at;
        match flag {
            CHUNK if !bytes.is_empty() && bytes.len() as u64 <= left => {
                self.hash.update(bytes);
                to.write_all(bytes)?;
                self.seq += 1;
                self.at += bytes.len() as u64;
                self.unconfirmed += bytes.len();
                if self.unconfirmed < WINDOW {
                    return Ok(Taken::More);
                }
                self.unconfirmed = 0;
                Ok(Taken::Confirm(piece(&self.id, self.seq, ACK, &[])))
            }
            EOF if left == 0 => {
                let digest = self.hash.finalize_reset();
                let known = data_encoding::HEXLOWER.encode(&digest) == self.promise.sha256;
                if !known || bytes != digest.as_slice() {
                    return Err(damaged("what arrived is not what was promised"));
                }
                Ok(Taken::Whole)
            }
            _ => Err(damaged("a piece does not fit")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(of: &[u8]) -> String {
        data_encoding::HEXLOWER.encode(&Sha256::digest(of))
    }

    /// All pieces of `whole` from `offset` on, confirming each window as a receiver does.
    async fn pieces(
        whole: &[u8],
        sha256: String,
        offset: u64,
    ) -> io::Result<(Promise, Vec<Vec<u8>>)> {
        let mut sending = Sending::new(whole, whole.len() as u64, sha256, offset)?;
        let mut all = Vec::new();
        while let Some(window) = sending.window().await? {
            assert!(window.iter().map(Vec::len).sum::<usize>() <= WINDOW + PIECE);
            all.extend(window);
        }
        Ok((sending.promise().clone(), all))
    }

    fn take(promise: &Promise, start: &[u8], pieces: &[Vec<u8>]) -> io::Result<Option<Vec<u8>>> {
        let mut got = start.to_vec();
        let hash = Sha256::new_with_prefix(start);
        let mut taking = Taking::new(promise.clone(), start.len() as u64, hash)?;
        for piece in pieces {
            if matches!(taking.take(piece, &mut got)?, Taken::Whole) {
                return Ok(Some(got));
            }
        }
        Ok(None)
    }

    #[tokio::test]
    async fn binary_0x03_chunk_stream_verifies_trailing_sha256_and_rejects_corruption() {
        let whole: Vec<u8> = (0..700_001_u32).map(|n| (n % 251) as u8).collect();
        let (promise, sent) = pieces(&whole, digest(&whole), 0).await.unwrap();
        assert_eq!(take(&promise, b"", &sent).unwrap().unwrap(), whole);
        // It goes on where it stopped, and the end still proves the start.
        let (rest, tail) = pieces(&whole, digest(&whole), 300_000).await.unwrap();
        assert!(tail.len() < sent.len());
        let start = &whole[..300_000];
        assert_eq!(take(&rest, start, &tail).unwrap().unwrap(), whole);
        let mut other = start.to_vec();
        other[7] ^= 1;
        assert!(take(&rest, &other, &tail).is_err());
        assert!(take(&rest, &start[1..], &tail).is_err());

        // One wrong byte, anywhere; a piece left out, twice, or in another place; no end.
        let last = sent.len() - 1;
        for (at, byte) in [
            (0, HEADER),
            (last - 1, HEADER),
            (last, HEADER),
            (3, 5),
            (3, 20),
        ] {
            let mut bad = sent.clone();
            bad[at][byte] ^= 1;
            assert!(take(&promise, b"", &bad).is_err(), "{at} {byte}");
        }
        for change in 0..3 {
            let mut bad = sent.clone();
            match change {
                0 => drop(bad.remove(4)),
                1 => bad.insert(4, sent[4].clone()),
                _ => bad.swap(4, 5),
            }
            assert!(take(&promise, b"", &bad).is_err());
        }
        assert!(take(&promise, b"", &sent[..last]).unwrap().is_none());

        // What is damaged where it is stored is never given an end.
        assert!(pieces(&whole, digest(b"another"), 0).await.is_err());
        assert!(pieces(&whole[1..], digest(&whole), 0).await.is_err());
        let (nothing, only) = pieces(b"", digest(b""), 0).await.unwrap();
        assert_eq!(take(&nothing, b"", &only).unwrap().unwrap(), b"");
    }
}
