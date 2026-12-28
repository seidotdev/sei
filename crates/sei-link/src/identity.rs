//! The Space's own keys, in `$SEI_HOME/host-identity.json`. They are made for this alone: never an
//! SSH key, never in the database, never in a keychain that would hold up an unattended start.
use crate::notice::Keys;
use data_encoding::BASE64;
pub use sei_client_core::keys::{broken, key};
use sei_crypto::Signer;
use sei_os::fs::private;
use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, IgnoredAny},
};
use std::{
    fs, io,
    io::{Read, Write},
    path::Path,
};

pub const FILE: &str = "host-identity.json";
/// That file as an earlier version left it, for going back to that version.
pub const BEFORE: &str = "host-identity.json.before-upgrade";

pub struct Host {
    /// The Space is known by its public half. It also signs who may use a relay to reach it.
    pub transport: Signer,
    pub signing: Signer,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    /// What the Space was known by in an earlier version. It opens nothing any more.
    #[serde(rename = "noise_x25519", default, skip_serializing)]
    _earlier: IgnoredAny,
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
                _earlier: IgnoredAny,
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
            transport: Signer::from_private(&transport),
            signing: Signer::from_private(&key(&stored.signing_ed25519)?),
        })
    }

    pub fn keys(&self) -> Keys {
        Keys {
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

/// Refuses a link, and a file that anybody else can read or that is somebody else's.
pub fn read_private<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    read_if(path, sei_os::fs::is_private_file)
}

/// The same for what a client keeps. On Windows, earlier versions left it to the user's profile to
/// keep others out, and what was paired then must stay so.
pub(crate) fn read_kept<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    #[cfg(unix)]
    return read_private(path);
    #[cfg(windows)]
    return read_if(path, |file| Ok(file.metadata()?.is_file()));
}

fn read_if<T: DeserializeOwned>(
    path: &Path,
    allowed: impl FnOnce(&fs::File) -> io::Result<bool>,
) -> io::Result<T> {
    let mut file = private(fs::OpenOptions::new().read(true)).open(path)?;
    if !allowed(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} holds private keys, so it must be your own file, and nobody else may read it",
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
        let mut file = sei_os::fs::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.sync_all()?;
        match replace {
            true => fs::rename(&tmp, path),
            false => fs::hard_link(&tmp, path),
        }?;
        sei_os::fs::sync_folder(path.parent().unwrap_or(Path::new(".")))
    })();
    let _ = fs::remove_file(&tmp);
    written
}

#[test]
fn the_keys_of_an_earlier_version_stay_and_a_way_back_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let dir = &crate::local::prepare_home(&dir.path().join("space")).unwrap();
    let signer = Signer::generate().unwrap();
    let old = serde_json::json!({
        "noise_x25519": BASE64.encode(&[7; 32]),
        "signing_ed25519": BASE64.encode(&*signer.private()),
    });
    write_private(&dir.join(FILE), &old, false).unwrap();
    // To look at it changes nothing.
    assert_eq!(signing(dir).unwrap(), BASE64.encode(&signer.public()));
    assert!(!dir.join(BEFORE).exists());
    let keys = Host::open(dir).unwrap().keys();
    assert_eq!(keys.signing, BASE64.encode(&signer.public()));
    assert_eq!(Host::open(dir).unwrap().keys(), keys);
    let kept: serde_json::Value = read_private(&dir.join(BEFORE)).unwrap();
    assert_eq!(kept, old);
}
