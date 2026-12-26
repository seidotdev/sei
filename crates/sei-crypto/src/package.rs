//! A stream that only a passphrase opens, for a file that leaves the machine. It is cut into
//! chunks, so that nothing is handed on before it was verified, and a missing end is noticed.
use crate::{Error, KEY_LEN};
use chacha20poly1305::{
    ChaCha20Poly1305, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use std::io::{self, Read, Write};
use zeroize::Zeroizing;

/// Names the format with everything that is fixed in it, the cost of a guess included.
const MAGIC: &[u8; 16] = b"sei-package-v1\r\n";
const SALT: usize = 16;
const HEADER: usize = MAGIC.len() + SALT;
const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;

/// The passphrase and the salt give a key for this one package, so counting makes a nonce.
fn nonce(chunk: u64) -> Nonce {
    let mut nonce = Nonce::default();
    nonce[4..].copy_from_slice(&chunk.to_le_bytes());
    nonce
}

fn cipher(passphrase: &[u8], header: &[u8; HEADER]) -> Result<ChaCha20Poly1305, Error> {
    // RFC 9106, for when memory may be scarce: 64 MiB, 3 passes, 4 lanes.
    let params =
        argon2::Params::new(64 * 1024, 3, 4, Some(KEY_LEN)).map_err(|_| Error::Unverified)?;
    let mut key = Zeroizing::new([0; KEY_LEN]);
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into(passphrase, &header[MAGIC.len()..], &mut *key)
        .map_err(|_| Error::Unverified)?;
    Ok(ChaCha20Poly1305::new((&*key).into()))
}

fn broken(e: Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

pub struct Seal<W> {
    to: W,
    header: [u8; HEADER],
    cipher: ChaCha20Poly1305,
    chunks: u64,
    plain: Zeroizing<Vec<u8>>,
}

impl<W: Write> Seal<W> {
    pub fn new(mut to: W, passphrase: &[u8]) -> io::Result<Self> {
        let mut header = [0; HEADER];
        header[..MAGIC.len()].copy_from_slice(MAGIC);
        header[MAGIC.len()..].copy_from_slice(&crate::random::<SALT>().map_err(broken)?);
        to.write_all(&header)?;
        Ok(Self {
            to,
            cipher: cipher(passphrase, &header).map_err(broken)?,
            header,
            chunks: 0,
            plain: Zeroizing::new(Vec::with_capacity(CHUNK)),
        })
    }

    fn chunk(&mut self) -> io::Result<()> {
        let plain = Payload {
            msg: &self.plain,
            aad: &self.header,
        };
        let sealed = (self.cipher.encrypt(&nonce(self.chunks), plain))
            .map_err(|_| broken(Error::Unverified))?;
        self.chunks += 1;
        self.plain.clear();
        self.to.write_all(&sealed)
    }

    /// Write the end. Without it, nobody can open the package.
    pub fn finish(mut self) -> io::Result<W> {
        // Only the last chunk is short, though it may be empty.
        self.chunk()?;
        self.to.flush()?;
        Ok(self.to)
    }
}

impl<W: Write> Write for Seal<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let taken = bytes.len().min(CHUNK - self.plain.len());
        self.plain.extend_from_slice(&bytes[..taken]);
        if self.plain.len() == CHUNK {
            self.chunk()?;
        }
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Open<R> {
    from: R,
    header: [u8; HEADER],
    cipher: ChaCha20Poly1305,
    chunks: u64,
    plain: Zeroizing<Vec<u8>>,
    read: usize,
    ended: bool,
}

impl<R: Read> Open<R> {
    /// A wrong passphrase looks the same as a damaged package, and shows with the first read.
    pub fn new(mut from: R, passphrase: &[u8]) -> io::Result<Self> {
        let mut header = [0; HEADER];
        from.read_exact(&mut header)?;
        if !header.starts_with(MAGIC) {
            return Err(broken(Error::Framing("this is not a package it can read")));
        }
        Ok(Self {
            from,
            cipher: cipher(passphrase, &header).map_err(broken)?,
            header,
            chunks: 0,
            plain: Zeroizing::default(),
            read: 0,
            ended: false,
        })
    }
}

impl<R: Read> Read for Open<R> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        while self.read == self.plain.len() && !self.ended {
            let mut sealed = Vec::with_capacity(CHUNK + TAG);
            (self.from.by_ref())
                .take((CHUNK + TAG) as u64)
                .read_to_end(&mut sealed)?;
            self.ended = sealed.len() < CHUNK + TAG;
            let sealed = Payload {
                msg: &sealed,
                aad: &self.header,
            };
            let plain = (self.cipher.decrypt(&nonce(self.chunks), sealed))
                .map_err(|_| broken(Error::Unverified))?;
            self.plain = Zeroizing::new(plain);
            self.chunks += 1;
            self.read = 0;
        }
        let given = to.len().min(self.plain.len() - self.read);
        to[..given].copy_from_slice(&self.plain[self.read..][..given]);
        self.read += given;
        Ok(given)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seal(plain: &[u8]) -> Vec<u8> {
        let mut to = Seal::new(Vec::new(), b"right").unwrap();
        to.write_all(plain).unwrap();
        to.finish().unwrap()
    }

    fn open(sealed: &[u8], passphrase: &[u8]) -> io::Result<Vec<u8>> {
        let mut plain = Vec::new();
        Open::new(sealed, passphrase)?.read_to_end(&mut plain)?;
        Ok(plain)
    }

    /// Whoever kept a package from an earlier version still gets at what is in it. This one was
    /// made by version 0.1.0, of two chunks: the numbers up to 8199, each on a line of 8 bytes.
    #[test]
    fn a_package_made_by_an_earlier_version_opens() {
        let kept = include_bytes!("../tests/fixtures/made-by-0.1.0.package");
        let plain: String = (0..8_200).map(|n| format!("{n:07}\n")).collect();
        assert_eq!(open(kept, b"right").unwrap(), plain.as_bytes());
    }

    #[test]
    fn a_package_opens_whole_or_not_at_all() {
        for len in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK] {
            let plain = vec![7; len];
            let sealed = seal(&plain);
            assert_eq!(open(&sealed, b"right").unwrap(), plain, "{len}");
            assert!(open(&sealed, b"wrong").is_err());
            // Cut anywhere, also where a chunk ends.
            for cut in [sealed.len() - 1, HEADER + CHUNK + TAG, HEADER, 3] {
                if cut < sealed.len() {
                    assert!(
                        open(&sealed[..cut], b"right").is_err(),
                        "{len} cut to {cut}"
                    );
                }
            }
        }
        let sealed = seal(&vec![7; 3 * CHUNK]);
        let chunk = |i: usize| HEADER + i * (CHUNK + TAG)..HEADER + (i + 1) * (CHUNK + TAG);
        // Two chunks changed places, one is missing, one bit differs, something follows the end.
        let swapped = [
            &sealed[..HEADER],
            &sealed[chunk(1)],
            &sealed[chunk(0)],
            &sealed[chunk(1).end..],
        ]
        .concat();
        let missing = [&sealed[..chunk(1).start], &sealed[chunk(1).end..]].concat();
        let mut changed = sealed.clone();
        changed[HEADER + 5] ^= 1;
        let longer = [&sealed[..], &[0]].concat();
        for bad in [swapped, missing, changed, longer] {
            assert!(open(&bad, b"right").is_err());
        }
        // The same content never gives the same bytes.
        assert_ne!(seal(b"x"), seal(b"x"));
    }
}
