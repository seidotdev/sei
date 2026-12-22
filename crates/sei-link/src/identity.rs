//! The Space's own keys, in `$SEI_HOME/host-identity.json`. They are made for this alone: never an
//! SSH key, never in the database, never in a keychain that would hold up an unattended start.
use data_encoding::{BASE64, BASE64URL_NOPAD};
use sei_crypto::{Identity, KEY_LEN, PublicKey, Signer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

pub const FILE: &str = "host-identity.json";

pub struct Host {
    pub noise: Identity,
    pub signing: Signer,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    noise_x25519: String,
    signing_ed25519: String,
}

impl Host {
    /// Read the Space's keys, or make them the first time.
    pub fn open(home: &Path) -> io::Result<Self> {
        let path = home.join(FILE);
        if fs::symlink_metadata(&path).is_err() {
            let stored = Stored {
                noise_x25519: BASE64.encode(&*Identity::generate().map_err(broken)?.private()),
                signing_ed25519: BASE64.encode(&*Signer::generate().map_err(broken)?.private()),
            };
            match write_private(&path, &stored, false) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                made => made?,
            }
        }
        let stored: Stored = read_private(&path)?;
        Ok(Self {
            noise: Identity::from_private(&key(&stored.noise_x25519)?),
            signing: Signer::from_private(&key(&stored.signing_ed25519)?),
        })
    }

    /// Where a relay finds this Space. It says nothing about the Space's other key.
    pub fn route(&self) -> String {
        route(&self.signing.public())
    }
}

pub fn route(signing: &PublicKey) -> String {
    BASE64URL_NOPAD.encode(&Sha256::digest(signing)[..16])
}

pub(crate) fn broken(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn key(text: &str) -> io::Result<[u8; KEY_LEN]> {
    let bytes = BASE64.decode(text.as_bytes()).map_err(broken)?;
    bytes.try_into().map_err(|_| broken("a key has 32 bytes"))
}

/// Refuses a link, and a file that anybody else can read or that is somebody else's.
pub(crate) fn read_private<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits() | nix::fcntl::OFlag::O_NONBLOCK.bits())
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.uid() != nix::unistd::geteuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} holds private keys, so it must be your own file with mode 0600",
                path.display()
            ),
        ));
    }
    let mut text = Vec::new();
    file.read_to_end(&mut text)?;
    // The parser's message could quote a key.
    serde_json::from_slice(&text).map_err(|_| broken(format!("{} is damaged", path.display())))
}

/// Complete under its name or not there at all. Without `replace`, an existing file stays.
pub(crate) fn write_private(path: &Path, value: &impl Serialize, replace: bool) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", ulid::Ulid::generate()));
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.sync_all()?;
        match replace {
            true => fs::rename(&tmp, path),
            false => fs::hard_link(&tmp, path),
        }?;
        fs::File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()
    })();
    let _ = fs::remove_file(&tmp);
    written
}
