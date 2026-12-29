//! Packages of plugins: one file with a manifest, a signature if there is one, and everything the
//! manifest lists, in its order. So nothing can be in it that the manifest does not name, and a
//! digest of the manifest stands for all of it. Nothing here runs anything of a plugin.
use data_encoding::HEXLOWER;
use sei_crypto::{KEY_LEN, SIGNATURE_LEN, Signer, verify};
use sei_plugin::{File as Entry, Manifest, manifest};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 13] = b"sei-plugin 1\n";
const PURPOSE: &str = "sei plugin 1";

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// A package whose every byte was held against its manifest.
#[derive(Debug)]
pub struct Package {
    pub manifest: Manifest,
    /// Of the manifest, and through it of everything.
    pub digest: String,
    /// The key that signed it.
    pub publisher: Option<String>,
    text: Vec<u8>,
}

/// Read a package and check all of it.
pub fn open(path: &Path) -> io::Result<Package> {
    read(path, |_, _| Ok(io::sink()))
}

fn read<W: Write>(
    path: &Path,
    mut to: impl FnMut(&str, &Entry) -> io::Result<W>,
) -> io::Result<Package> {
    if !fs::metadata(path)?.is_file() {
        return Err(bad("that is no file"));
    }
    let mut from = io::BufReader::new(File::open(path)?);
    let short = |e: io::Error| match e.kind() {
        io::ErrorKind::UnexpectedEof => bad("the package is cut off"),
        _ => e,
    };
    let mut magic = [0; MAGIC.len()];
    let begins = from.read_exact(&mut magic);
    if begins.is_err() || magic != *MAGIC {
        return Err(bad(match magic.starts_with(b"sei-plugin ") {
            true => "this package was made for a later version of Sei",
            false => "that is no package of a plugin; make one with `sei plugin pack`",
        }));
    }
    let mut length = [0; 4];
    from.read_exact(&mut length).map_err(short)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > manifest::MOST {
        return Err(bad("plugin.json is larger than 1 MB"));
    }
    let mut text = vec![0; length];
    from.read_exact(&mut text).map_err(short)?;
    let mut signed = [0];
    from.read_exact(&mut signed).map_err(short)?;
    let publisher = match signed[0] {
        0 => None,
        1 => {
            let (mut key, mut signature) = ([0; KEY_LEN], [0; SIGNATURE_LEN]);
            from.read_exact(&mut key).map_err(short)?;
            from.read_exact(&mut signature).map_err(short)?;
            if !verify(&key, PURPOSE, &text, &signature) {
                return Err(bad("its signature is not good; do not use this package"));
            }
            Some(HEXLOWER.encode(&key))
        }
        _ => return Err(bad("the package is damaged")),
    };
    let manifest = Manifest::read(&text).map_err(|e| bad(e.0))?;
    for (path, entry) in &manifest.files {
        let mut sums = Summed(to(path, entry)?, Sha256::new());
        let size = io::copy(&mut (&mut from).take(entry.size), &mut sums)?;
        if size < entry.size {
            return Err(bad("the package is cut off"));
        }
        sums.0.flush()?;
        if HEXLOWER.encode(&sums.1.finalize()) != entry.sha256 {
            return Err(bad(format!("{path} is not what plugin.json says it is")));
        }
    }
    if from.read(&mut [0])? != 0 {
        return Err(bad("there is more in the package than plugin.json lists"));
    }
    let digest = HEXLOWER.encode(&Sha256::digest(&text));
    Ok(Package {
        manifest,
        digest,
        publisher,
        text,
    })
}

struct Summed<W>(W, Sha256);

impl<W: Write> Write for Summed<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.0.write(bytes)?;
        self.1.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Where a Space has what was approved.
pub fn place(space: &Path, digest: &str) -> PathBuf {
    space.join("plugins").join(digest)
}

/// Put what is in the package at `path` into `space`, if it still is what `digest` stands for.
pub fn unpack(path: &Path, digest: &str, space: &Path) -> io::Result<()> {
    let at = place(space, digest);
    let folder = |dir: &Path| sei_os::fs::home(dir);
    let all = space.join("plugins");
    folder(&all)?;
    let staged = tempfile::Builder::new().prefix(".new-").tempdir_in(&all)?;
    let write = |path: &str, executable| {
        #[cfg(windows)]
        let _: bool = executable;
        let to = staged.path().join(path);
        to.parent().map(folder).transpose()?;
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(
            &mut options,
            if executable { 0o500 } else { 0o400 },
        );
        options.write(true).create_new(true).open(to)
    };
    let package = read(path, |path, entry| write(path, entry.executable))?;
    if package.digest != digest {
        return Err(bad("the package is no longer the one that you looked at"));
    }
    write(manifest::NAME, false)?.write_all(&package.text)?;
    if intact(space, digest).is_ok() {
        return Ok(());
    }
    // What is left of an earlier one is of no use.
    match fs::remove_dir_all(&at) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::rename(staged.keep(), at)
}

/// Whether everything of an approved plugin is still there as it was approved.
pub fn intact(space: &Path, digest: &str) -> io::Result<Manifest> {
    let at = place(space, digest);
    let text = fs::read(at.join(manifest::NAME))?;
    if HEXLOWER.encode(&Sha256::digest(&text)) != digest {
        return Err(bad("plugin.json was changed after you approved it"));
    }
    let manifest = Manifest::read(&text).map_err(|e| bad(e.0))?;
    for (path, entry) in &manifest.files {
        let file = at.join(path);
        // Nothing in it may lead elsewhere.
        if !fs::symlink_metadata(&file)?.is_file() {
            return Err(bad(format!("{path} was changed after you approved it")));
        }
        let mut sums = Summed(io::sink(), Sha256::new());
        io::copy(&mut File::open(&file)?, &mut sums)?;
        if HEXLOWER.encode(&sums.1.finalize()) != entry.sha256 {
            return Err(bad(format!("{path} was changed after you approved it")));
        }
    }
    Ok(manifest)
}

/// Delete what is of none of these.
pub fn tidy(space: &Path, used: &[String]) {
    for one in fs::read_dir(space.join("plugins"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !(used.iter()).any(|digest| one.file_name() == digest.as_str()) {
            let _ = fs::remove_dir_all(one.path());
        }
    }
}

/// Make a package of `dir`. Its `plugin.json` lists the paths of what goes in; what they hold is
/// added here.
pub fn pack(dir: &Path, key: Option<&Signer>, out: &Path) -> io::Result<Package> {
    let name = dir.join(manifest::NAME);
    let mut author: serde_json::Value = serde_json::from_slice(&fs::read(&name)?)
        .map_err(|e| bad(format!("{}: {e}", name.display())))?;
    let paths: Vec<String> = serde_json::from_value(author["files"].take()).map_err(|_| {
        bad("`files` in plugin.json is a list of the paths that go into the package")
    })?;
    let mut files = BTreeMap::new();
    for path in &paths {
        let from = dir.join(path);
        let about = fs::symlink_metadata(&from).map_err(|e| bad(format!("{path}: {e}")))?;
        if !about.is_file() {
            return Err(bad(format!("{path} is no plain file")));
        }
        let mut sums = Summed(io::sink(), Sha256::new());
        let size = io::copy(&mut File::open(&from)?, &mut sums)?;
        let entry = Entry {
            sha256: HEXLOWER.encode(&sums.1.finalize()),
            size,
            executable: executable(&from, &about),
        };
        files.insert(path.clone(), entry);
    }
    author["files"] = serde_json::to_value(&files)?;
    let text = serde_json::to_vec_pretty(&author)?;
    let manifest = Manifest::read(&text).map_err(|e| bad(e.0))?;
    let beside = out.parent().filter(|dir| !dir.as_os_str().is_empty());
    let mut to = tempfile::NamedTempFile::new_in(beside.unwrap_or(Path::new(".")))?;
    to.write_all(MAGIC)?;
    to.write_all(&(text.len() as u32).to_be_bytes())?;
    to.write_all(&text)?;
    match key {
        None => to.write_all(&[0])?,
        Some(key) => {
            to.write_all(&[1])?;
            to.write_all(&key.public())?;
            to.write_all(&key.sign(PURPOSE, &text))?;
        }
    }
    for path in manifest.files.keys() {
        io::copy(&mut File::open(dir.join(path))?, &mut to)?;
    }
    // As anybody who gets it will read it.
    let package = open(to.path())?;
    to.as_file().sync_all()?;
    #[cfg(unix)]
    fs::set_permissions(
        to.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )?;
    to.persist(out).map_err(|e| e.error)?;
    Ok(package)
}

#[cfg(unix)]
fn executable(_: &Path, about: &fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&about.permissions()) & 0o100 != 0
}

/// Windows does not say. What a system starts by itself begins like this.
#[cfg(windows)]
fn executable(at: &Path, _: &fs::Metadata) -> bool {
    let mut start = [0; 4];
    let read = File::open(at).and_then(|mut file| file.read(&mut start));
    read.is_ok_and(|_| start.starts_with(b"#!") || start.starts_with(b"MZ") || start == *b"\x7fELF")
}

/// A new key to sign packages with, in a file of its own.
pub fn new_key(path: &Path) -> io::Result<String> {
    let key = Signer::generate().map_err(io::Error::other)?;
    let mut to = sei_os::fs::create(path)?;
    writeln!(to, "{}", HEXLOWER.encode(&*key.private()))?;
    to.sync_all()?;
    Ok(HEXLOWER.encode(&key.public()))
}

pub fn read_key(path: &Path) -> io::Result<Signer> {
    let text = fs::read_to_string(path)?;
    let private = HEXLOWER.decode(text.trim().as_bytes()).ok();
    (private.and_then(|private| private.try_into().ok()))
        .map(|private| Signer::from_private(&private))
        .ok_or_else(|| {
            bad(format!(
                "{} holds no key; make one with `sei plugin key`",
                path.display()
            ))
        })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn author(dir: &Path) {
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("bin/ci"), "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(dir.join("bin/ci"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("notes.txt"), "text").unwrap();
        fs::write(dir.join("secret"), "never listed").unwrap();
        let manifest = json!({
            "sei_plugin": "1.0", "id": "example/ci", "version": "1", "source": "https://example.com",
            "about": "CI", "run": { "any": "bin/ci" }, "files": ["notes.txt", "bin/ci"]
        });
        fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
    }

    #[test]
    fn a_package_holds_what_it_lists_and_any_other_byte_makes_it_useless() {
        let dir = tempfile::tempdir().unwrap();
        let (made, space) = (dir.path().join("made"), dir.path().join("space"));
        author(&made);
        fs::create_dir(&space).unwrap();
        let (plain, signed) = (dir.path().join("plain"), dir.path().join("signed"));
        let key = dir.path().join("key");
        let public = new_key(&key).unwrap();
        assert!(new_key(&key).is_err(), "it is never overwritten");
        let first = pack(&made, None, &plain).unwrap();
        let second = pack(&made, Some(&read_key(&key).unwrap()), &signed).unwrap();
        assert_eq!((&first.publisher, second.publisher), (&None, Some(public)));
        assert_eq!(first.digest, second.digest);
        let bytes = fs::read(&signed).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("never listed"));

        // Each byte counts, and so does each one less or more.
        let copy = dir.path().join("copy");
        for at in 0..bytes.len() {
            let mut bytes = bytes.clone();
            bytes[at] ^= 1;
            fs::write(&copy, bytes).unwrap();
            assert!(open(&copy).is_err(), "byte {at}");
        }
        for changed in [&bytes[..bytes.len() - 1], &[&bytes[..], b"x"].concat()] {
            fs::write(&copy, changed).unwrap();
            assert!(open(&copy).is_err());
        }

        assert!(unpack(&plain, &"0".repeat(64), &space).is_err());
        assert_eq!(fs::read_dir(space.join("plugins")).unwrap().count(), 0);
        unpack(&plain, &first.digest, &space).unwrap();
        unpack(&signed, &first.digest, &space).unwrap();
        let at = place(&space, &first.digest);
        assert_eq!(intact(&space, &first.digest).unwrap(), first.manifest);
        let mode = |file: &str| fs::metadata(at.join(file)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("bin/ci"), mode("notes.txt")), (0o500, 0o400));

        // What changed on disk no longer counts, and the package puts it right.
        for file in ["bin/ci", manifest::NAME] {
            let mut text = fs::read(at.join(file)).unwrap();
            // Still a script and still JSON, so only what was approved tells the difference.
            text.push(b'\n');
            fs::remove_file(at.join(file)).unwrap();
            fs::write(at.join(file), text).unwrap();
            assert!(intact(&space, &first.digest).is_err(), "{file}");
            unpack(&plain, &first.digest, &space).unwrap();
        }
        fs::remove_file(at.join("notes.txt")).unwrap();
        symlink(made.join("notes.txt"), at.join("notes.txt")).unwrap();
        assert!(intact(&space, &first.digest).is_err());
        unpack(&plain, &first.digest, &space).unwrap();
        intact(&space, &first.digest).unwrap();
        tidy(&space, std::slice::from_ref(&first.digest));
        assert!(at.exists());
        tidy(&space, &[]);
        assert!(!at.exists());

        // Nothing gets into a package by way of a link.
        fs::remove_file(made.join("notes.txt")).unwrap();
        symlink(made.join("secret"), made.join("notes.txt")).unwrap();
        assert!(pack(&made, None, &plain).is_err());
        assert_eq!(
            open(&plain).unwrap().digest,
            first.digest,
            "the one before stays"
        );
    }
}
