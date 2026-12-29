//! What [`super::Workspace`] does with a folder, by its handle.
use super::{Entry, Kind, Refused, denied};
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat, renameat},
    sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, mkdirat},
    unistd::{UnlinkatFlags, unlinkat},
};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsFd, OwnedFd},
    path::Path,
};

pub struct Folder(OwnedFd);
pub type Stat = FileStat;

impl Folder {
    pub fn open(at: &Path) -> io::Result<Self> {
        Ok(Self(File::open(at)?.into()))
    }

    pub fn again(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    /// The folder `name` in this one, made first if `create`.
    pub fn enter(&self, name: &OsStr, create: bool) -> Result<Self, Refused> {
        if create {
            match mkdirat(&self.0, name, Mode::from_bits_truncate(0o777)) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(failed(name, e)),
            }
        }
        open(&self.0, name, OFlag::O_RDONLY | OFlag::O_DIRECTORY).map(Self)
    }

    pub fn entries(&self) -> Result<Vec<Entry>, Refused> {
        // Opened anew: reading a folder moves the position its handles share.
        let folder = openat(
            &self.0,
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| denied(e.desc()))?;
        let mut entries = Vec::new();
        for entry in Dir::from_fd(folder).map_err(|e| denied(e.desc()))?.iter() {
            let entry = entry.map_err(|e| denied(e.desc()))?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let stat = fstatat(&self.0, name, AtFlags::AT_SYMLINK_NOFOLLOW).ok();
            entries.push(Entry {
                name: name.to_string_lossy().into_owned(),
                kind: match stat.as_ref().map(kind) {
                    Some(SFlag::S_IFDIR) => Kind::Folder,
                    Some(SFlag::S_IFLNK) => Kind::Link,
                    Some(SFlag::S_IFREG) => Kind::File,
                    _ => Kind::Other,
                },
                byte_length: stat.map_or(0, |stat| stat.st_size.unsigned_abs()),
            });
        }
        Ok(entries)
    }

    /// All of the file `name`, if that is not more than `most`.
    pub fn load(&self, name: &OsStr, most: u64) -> Result<(Stat, Vec<u8>), Refused> {
        // Without O_NONBLOCK, opening a pipe would wait for a writer.
        let fd = open(&self.0, name, OFlag::O_RDONLY | OFlag::O_NONBLOCK)?;
        let stat = fstat(&fd).map_err(|e| failed(name, e))?;
        if kind(&stat) != SFlag::S_IFREG {
            return Err(denied(format!("{} is not a file", name.display())));
        }
        let mut bytes = Vec::new();
        File::from(fd)
            .take(most + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| denied(e.to_string()))?;
        if bytes.len() as u64 > most {
            return Err(denied(format!("{} is too large", name.display())));
        }
        Ok((stat, bytes))
    }

    /// See [`super::Workspace::write`].
    pub fn put(&self, name: &OsStr, content: &[u8], read: Option<&Stat>) -> Result<(), Refused> {
        let there = || match fstatat(&self.0, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) if kind(&stat) == SFlag::S_IFREG => Ok(Some(stat)),
            Ok(_) => Err(denied(format!("{} is not a file", name.display()))),
            Err(Errno::ENOENT) => Ok(None),
            Err(e) => Err(failed(name, e)),
        };
        let mode = there()?.map(|stat| Mode::from_bits_truncate(stat.st_mode & 0o777));
        let temporary = format!(".sei-{}", uuid::Uuid::new_v4());
        let fd = openat(
            &self.0,
            temporary.as_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o666),
        )
        .map_err(|e| failed(name, e))?;
        let replaced = (|| {
            if let Some(mode) = mode {
                nix::sys::stat::fchmod(&fd, mode).map_err(|e| failed(name, e))?;
            }
            let mut file = File::from(fd);
            file.write_all(content)
                .and_then(|()| file.sync_all())
                .map_err(|e| denied(format!("{}: {e}", name.display())))?;
            if let Some(read) = read
                && !there()?.is_some_and(|now| unchanged(read, &now))
            {
                return Err(denied("the file changed meanwhile; read it again"));
            }
            renameat(&self.0, temporary.as_str(), &self.0, name).map_err(|e| failed(name, e))
        })();
        if replaced.is_err() {
            let _ = unlinkat(&self.0, temporary.as_str(), UnlinkatFlags::NoRemoveDir);
        }
        replaced
    }
}

fn open(at: impl AsFd, name: &OsStr, flags: OFlag) -> Result<OwnedFd, Refused> {
    let flags = flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    openat(at, name, flags, Mode::empty()).map_err(|e| failed(name, e))
}

fn failed(name: &OsStr, e: Errno) -> Refused {
    let why = match e {
        Errno::ELOOP | Errno::EMLINK => "is a symbolic link, which is not followed",
        Errno::ENOTDIR => "is not a folder, or is a symbolic link, which is not followed",
        e => e.desc(),
    };
    denied(format!("{}: {why}", name.display()))
}

fn kind(stat: &FileStat) -> SFlag {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
}

fn unchanged(a: &FileStat, b: &FileStat) -> bool {
    let of = |s: &FileStat| {
        let at = (s.st_mtime, s.st_mtime_nsec, s.st_ctime, s.st_ctime_nsec);
        (s.st_dev, s.st_ino, s.st_size, at)
    };
    of(a) == of(b)
}
