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
/// That file as an earlier version left it, for going back to that version.
pub const BEFORE: &str = "host-identity.json.before-upgrade";

pub struct Host {
    pub noise: Identity,
    /// The Space is known by its public half. It also signs who may use a relay to reach it.
    pub transport: Signer,
    pub signing: Signer,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    noise_x25519: String,
    signing_ed25519: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transport_ed25519: Option<String>,
}

impl Host {
    /// Read the Space's keys, or make them the first time.
    pub fn open(home: &Path) -> io::Result<Self> {
        let path = home.join(FILE);
        let transport = || -> io::Result<_> { Ok(Signer::generate().map_err(broken)?.private()) };
        if fs::symlink_metadata(&path).is_err() {
            let stored = Stored {
                noise_x25519: BASE64.encode(&*Identity::generate().map_err(broken)?.private()),
                signing_ed25519: BASE64.encode(&*Signer::generate().map_err(broken)?.private()),
                transport_ed25519: Some(BASE64.encode(&*transport()?)),
            };
            match write_private(&path, &stored, false) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                made => made?,
            }
        }
        let mut stored: Stored = read_private(&path)?;
        let transport = match &stored.transport_ed25519 {
            Some(transport) => key(transport)?,
            None => {
                let new = *transport()?;
                stored.transport_ed25519 = Some(BASE64.encode(&new));
                match fs::hard_link(&path, home.join(BEFORE)) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    kept => kept?,
                }
                write_private(&path, &stored, true)?;
                new
            }
        };
        Ok(Self {
            noise: Identity::from_private(&key(&stored.noise_x25519)?),
            transport: Signer::from_private(&transport),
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
            endpoint: BASE64.encode(&self.transport.public()),
            signing: BASE64.encode(&self.signing.public()),
        }
    }
}

/// The key that signs for the Space in `home`, which may belong to another version: nothing there is
/// changed.
pub fn signing(home: &Path) -> io::Result<String> {
    let stored: Stored = read_private(&home.join(FILE))?;
    let signer = Signer::from_private(&key(&stored.signing_ed25519)?);
    Ok(BASE64.encode(&signer.public()))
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

#[test]
fn the_keys_of_an_earlier_version_stay_and_a_way_back_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (noise, signer) = (Identity::generate().unwrap(), Signer::generate().unwrap());
    let old = serde_json::json!({
        "noise_x25519": BASE64.encode(&*noise.private()),
        "signing_ed25519": BASE64.encode(&*signer.private()),
    });
    write_private(&dir.path().join(FILE), &old, false).unwrap();
    // To look at it changes nothing.
    assert_eq!(
        signing(dir.path()).unwrap(),
        BASE64.encode(&signer.public())
    );
    assert!(!dir.path().join(BEFORE).exists());
    let keys = Host::open(dir.path()).unwrap().keys();
    assert_eq!(keys.signing, BASE64.encode(&signer.public()));
    assert_eq!(keys.noise, BASE64.encode(&noise.public()));
    assert_eq!(Host::open(dir.path()).unwrap().keys(), keys);
    let kept: serde_json::Value = read_private(&dir.path().join(BEFORE)).unwrap();
    assert_eq!(kept, old);
}
