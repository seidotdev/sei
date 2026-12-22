use super::StorePool;
use sei_types::{
    error::{ErrorCode, SeiError},
    store::{BlobStore, StoreResult},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

fn failed(error: impl ToString) -> SeiError {
    SeiError {
        code: ErrorCode::Internal,
        message: error.to_string(),
        retryable: false,
        details: None,
    }
}

fn shard(home: &Path, name: &str, create: bool) -> io::Result<PathBuf> {
    directory(home, &["blobs", &name[..2], &name[2..4]], create)
}

fn directory(home: &Path, parts: &[&str], create: bool) -> io::Result<PathBuf> {
    let mut dir = home.to_owned();
    for component in parts {
        dir.push(component);
        if create {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        if !fs::symlink_metadata(&dir)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid blob directory",
            ));
        }
    }
    Ok(dir)
}

pub(super) fn open_private(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid blob object",
        ));
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if opened.permissions().mode() & 0o777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "blob must be private",
            ));
        }
    }
    if !opened.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid blob object",
        ));
    }
    Ok(file)
}

fn read_verified(path: &Path, digest: &[u8; 32]) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    open_private(path)?.read_to_end(&mut content)?;
    if &<[u8; 32]>::from(Sha256::digest(&content)) != digest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "blob digest mismatch",
        ));
    }
    Ok(content)
}

/// So that nobody removes a file between finding it unused and somebody claiming it again.
static CLAIM: Mutex<()> = Mutex::new(());

/// Restart the collection grace period of an object that a new record may reference.
fn touch(path: &Path) -> io::Result<()> {
    let _claim = CLAIM.lock().unwrap();
    let mut options = File::options();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options
        .open(path)?
        .set_modified(std::time::SystemTime::now())
}

/// Remove an unreferenced object once it has been untouched for `grace`.
/// Return false while the grace period still runs.
pub(super) fn release(home: &Path, name: &str, grace: Duration) -> io::Result<bool> {
    let dir = match shard(home, name, false) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    let path = dir.join(name);
    let _claim = CLAIM.lock().unwrap();
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid blob object",
        ));
    }
    if meta.modified()?.elapsed().unwrap_or_default() < grace {
        return Ok(false);
    }
    fs::remove_file(&path)?;
    File::open(&dir)?.sync_all()?;
    Ok(true)
}

/// The stored files nobody wrote or claimed for `grace`, without archives. What a killed daemon
/// left half-written goes at once.
pub(super) fn untouched(home: &Path, grace: Duration) -> io::Result<HashSet<String>> {
    let hex = |name: &str, length| {
        name.len() == length && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let inside = |dir: &Path| -> io::Result<Vec<(String, fs::DirEntry)>> {
        let entries = match fs::read_dir(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?.collect::<io::Result<Vec<_>>>()?,
        };
        let named = |entry: fs::DirEntry| Some((entry.file_name().into_string().ok()?, entry));
        Ok(entries.into_iter().filter_map(named).collect())
    };
    let mut found = HashSet::new();
    for (first, outer) in inside(&home.join("blobs"))? {
        if !hex(&first, 2) || !outer.file_type()?.is_dir() {
            continue;
        }
        for (second, inner) in inside(&outer.path())? {
            if !hex(&second, 2) || !inner.file_type()?.is_dir() {
                continue;
            }
            for (name, file) in inside(&inner.path())? {
                let meta = file.metadata()?;
                if !meta.is_file() || meta.modified()?.elapsed().unwrap_or_default() < grace {
                    continue;
                }
                if name.starts_with(".tmp") {
                    fs::remove_file(file.path())?;
                } else if hex(&name, 64) && name.starts_with(&format!("{first}{second}")) {
                    found.insert(name);
                }
            }
        }
    }
    Ok(found)
}

fn put(home: &Path, bytes: &[u8]) -> io::Result<[u8; 32]> {
    let hash = Sha256::digest(bytes);
    let name = format!("{hash:x}");
    let digest = hash.into();
    let dir = shard(home, &name, true)?;
    let path = dir.join(name);
    let create = || -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        match file.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                read_verified(&path, &digest).map(drop)
            }
            Err(e) => Err(e.error),
        }
    };
    match read_verified(&path, &digest).and_then(|_| touch(&path)) {
        Ok(()) => {}
        // Collection may remove an unreferenced object at any time. Write it again.
        Err(e) if e.kind() == io::ErrorKind::NotFound => create()?,
        Err(e) => return Err(e),
    }
    sync_up(&dir, home)?;
    Ok(digest)
}

fn sync_up(dir: &Path, home: &Path) -> io::Result<()> {
    #[cfg(unix)]
    for ancestor in dir.ancestors() {
        File::open(ancestor)?.sync_all()?;
        if ancestor == home {
            break;
        }
    }
    Ok(())
}

/// Where an archive waits, besides its own name, until the database names it or it is dropped.
const STAGED: &str = "next";

/// Write an archive under both names.
pub(super) fn place_seal(home: &Path, key: &str, bytes: &[u8]) -> io::Result<()> {
    let staged = directory(home, &["blobs", "seals"], true)?.join(STAGED);
    let parts: Vec<&str> = ["blobs"].into_iter().chain(key.split('/')).collect();
    let (name, parts) = parts.split_last().expect("a key names a file");
    let dir = directory(home, parts, true)?;
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&staged)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    sync_up(staged.parent().expect("it is in a directory"), home)?;
    fs::hard_link(&staged, dir.join(name))?;
    sync_up(&dir, home)
}

pub(super) fn staged_seal(home: &Path) -> io::Result<Option<Vec<u8>>> {
    let missing = |e: io::Error| match e.kind() {
        io::ErrorKind::NotFound => Ok(None),
        _ => Err(e),
    };
    let staged = match directory(home, &["blobs", "seals"], false) {
        Ok(dir) => dir.join(STAGED),
        Err(e) => return missing(e),
    };
    let mut bytes = Vec::new();
    match open_private(&staged).and_then(|mut f| f.read_to_end(&mut bytes)) {
        Ok(_) => Ok(Some(bytes)),
        Err(e) => missing(e),
    }
}

/// Take away the staged name, after the archive itself if nothing names that.
pub(super) fn settle_seal(home: &Path, unnamed: Option<&String>) -> io::Result<()> {
    let seals = directory(home, &["blobs", "seals"], false)?;
    if let Some(key) = unnamed {
        let path = home.join("blobs").join(key);
        match fs::remove_file(&path) {
            Ok(()) => sync_up(path.parent().expect("it is in a directory"), home)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    fs::remove_file(seals.join(STAGED))?;
    File::open(seals)?.sync_all()
}

impl BlobStore for StorePool {
    async fn put(&self, bytes: &[u8]) -> StoreResult<[u8; 32]> {
        self.check_blob_health()?;
        let home = self.path.with_file_name("");
        let bytes = bytes.to_owned();
        let id = blocking::unblock(move || put(&home, &bytes))
            .await
            .map_err(failed)?;
        self.check_blob_health()?;
        Ok(id)
    }
    async fn get(&self, digest: &[u8; 32]) -> StoreResult<Option<Vec<u8>>> {
        self.check_blob_health()?;
        let home = self.path.with_file_name("");
        let digest = *digest;
        let data = match blocking::unblock(move || {
            let name = format!("{:x}", sha2::digest::Output::<Sha256>::from(digest));
            read_verified(&shard(&home, &name, false)?.join(name), &digest)
        })
        .await
        {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(failed(e)),
        };
        self.check_blob_health()?;
        Ok(data)
    }
}

impl StorePool {
    /// An object to read piece by piece, with its length. Nothing verified it yet: whoever reads
    /// it compares its digest at the end.
    pub async fn open_blob(&self, digest: &[u8; 32]) -> StoreResult<Option<(File, u64)>> {
        self.check_blob_health()?;
        let home = self.path.with_file_name("");
        let name = format!("{:x}", sha2::digest::Output::<Sha256>::from(*digest));
        let opened = blocking::unblock(move || {
            let file = open_private(&shard(&home, &name, false)?.join(name))?;
            let length = file.metadata()?.len();
            Ok::<_, io::Error>((file, length))
        });
        match opened.await {
            Ok(opened) => Ok(Some(opened)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(e)),
        }
    }

    fn check_blob_health(&self) -> StoreResult<()> {
        self.writer.health.check().map_err(|e| SeiError {
            code: e.code(),
            ..failed(e)
        })
    }
}
