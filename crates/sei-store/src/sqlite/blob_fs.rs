use super::StorePool;
use sei_types::{
    error::{ErrorCode, SeiError},
    store::{BlobStore, StoreResult},
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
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
    let mut dir = home.to_owned();
    for component in ["blobs", &name[..2], &name[2..4]] {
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

/// Restart the collection grace period of an object that a new record may reference.
fn touch(path: &Path) -> io::Result<()> {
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
pub(super) fn release(home: &Path, name: &str, grace: std::time::Duration) -> io::Result<bool> {
    let dir = match shard(home, name, false) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    let path = dir.join(name);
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
    #[cfg(unix)]
    for ancestor in dir.ancestors() {
        File::open(ancestor)?.sync_all()?;
        if ancestor == home {
            break;
        }
    }
    Ok(digest)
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
