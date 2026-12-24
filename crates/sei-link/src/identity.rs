//! The Space's own keys, in `$SEI_HOME/host-identity.json`. They are made for this alone: never an
//! SSH key, never in the database, never in a keychain that would hold up an unattended start.
use crate::notice::Keys;
use data_encoding::BASE64;
pub use sei_client_core::keys::{broken, key, route};
use sei_crypto::{Identity, Signer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs, io,
    io::{Read, Write},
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

    pub fn keys(&self) -> Keys {
        Keys {
            noise: BASE64.encode(&self.noise.public()),
            signing: BASE64.encode(&self.signing.public()),
        }
    }
}

/// How a file is opened that only this user may read. On Windows, a folder in the user's profile
/// already keeps others out.
pub(crate) fn private(options: &mut fs::OpenOptions) -> &mut fs::OpenOptions {
    #[cfg(unix)]
    {
        use nix::fcntl::OFlag;
        use std::os::unix::fs::OpenOptionsExt;
        (options.mode(0o600)).custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits());
    }
    options
}

#[cfg(unix)]
fn mine_alone(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file() && meta.mode() & 0o077 == 0 && meta.uid() == nix::unistd::geteuid().as_raw()
}

#[cfg(windows)]
fn mine_alone(meta: &fs::Metadata) -> bool {
    meta.is_file()
}

/// Refuses a link, and a file that anybody else can read or that is somebody else's.
pub fn read_private<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let mut file = private(fs::OpenOptions::new().read(true)).open(path)?;
    if !mine_alone(&file.metadata()?) {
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
pub fn write_private(path: &Path, value: &impl Serialize, replace: bool) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", ulid::Ulid::generate()));
    let written = (|| {
        let mut file = private(fs::OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.sync_all()?;
        match replace {
            true => fs::rename(&tmp, path),
            false => fs::hard_link(&tmp, path),
        }?;
        // Windows opens no folder as a file, and keeps the name by itself.
        match cfg!(unix) {
            true => fs::File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all(),
            false => Ok(()),
        }
    })();
    let _ = fs::remove_file(&tmp);
    written
}
