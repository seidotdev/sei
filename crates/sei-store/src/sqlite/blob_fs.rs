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

fn put(home: &Path, bytes: &[u8]) -> io::Result<[u8; 32]> {
    let hash = Sha256::digest(bytes);
    let name = format!("{hash:x}");
    let digest = hash.into();
    let dir = shard(home, &name, true)?;
    let path = dir.join(name);
    match read_verified(&path, &digest) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            file.write_all(bytes)?;
            file.as_file().sync_all()?;
            match file.persist_noclobber(&path) {
                Ok(_) => {}
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                    read_verified(&path, &digest)?;
                }
                Err(e) => return Err(e.error),
            }
        }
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
    fn check_blob_health(&self) -> StoreResult<()> {
        self.writer.health.check().map_err(|e| SeiError {
            code: e.code(),
            ..failed(e)
        })
    }
}
