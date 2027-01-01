//! Files and folders that no other user of this computer gets at.
//!
//! On Unix each has a mode of its own. On Windows a new one lets in whom the folder that it is in lets
//! in, and there [`home`] makes the outermost one, for this user and Windows itself. That is no
//! proof later: whoever knows the name of something gets there also where its folder lets nobody in.
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

#[cfg(unix)]
mod system {
    use super::*;
    use nix::fcntl::OFlag;
    use std::fs::DirBuilder;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    pub fn folder(at: &Path) -> io::Result<()> {
        match DirBuilder::new().mode(0o700).create(at) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            made => made,
        }
    }

    pub fn home(at: &Path) -> io::Result<()> {
        DirBuilder::new().mode(0o700).recursive(true).create(at)
    }

    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        options
            .mode(0o600)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
    }

    pub fn create(at: &Path) -> io::Result<File> {
        private(OpenOptions::new().read(true).write(true).create_new(true)).open(at)
    }

    fn is_ours(about: &fs::Metadata) -> bool {
        about.mode() & 0o077 == 0 && about.uid() == nix::unistd::geteuid().as_raw()
    }

    pub fn is_private(at: &Path) -> io::Result<bool> {
        Ok(is_ours(&fs::symlink_metadata(at)?))
    }

    pub fn is_private_folder(at: &Path) -> io::Result<bool> {
        let about = fs::symlink_metadata(at)?;
        Ok(about.is_dir() && is_ours(&about))
    }

    /// In one that is private, so its mode does not matter.
    pub fn is_own_folder(at: &Path) -> io::Result<bool> {
        let about = fs::symlink_metadata(at)?;
        Ok(about.is_dir() && about.uid() == nix::unistd::geteuid().as_raw())
    }

    pub fn is_private_file(file: &File) -> io::Result<bool> {
        Ok(is_ours(&file.metadata()?))
    }

    pub fn id(at: &Path) -> io::Result<(u64, u64)> {
        let about = fs::symlink_metadata(at)?;
        Ok((about.dev(), about.ino()))
    }

    pub fn sync_folder(at: &Path) -> io::Result<()> {
        File::open(at)?.sync_all()
    }
}

#[cfg(windows)]
mod system {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_permissions::{
        LocalBox, SecurityDescriptor, Sid,
        constants::{AceType, SeObjectType, SecurityInformation},
        utilities::current_process_sid,
        wrappers::{ConvertSidToStringSid, GetSecurityInfo, SetSecurityInfo},
    };

    /// Open a link and not what it leads to.
    const REPARSE_POINT: u32 = 0x0020_0000;
    /// Without this no folder is opened.
    const FOLDER_TOO: u32 = 0x0200_0000;
    const READ_CONTROL: u32 = 0x0002_0000;
    const WRITE_OWNER: u32 = 0x0008_0000;
    const CHANGE_CONTROL: u32 = READ_CONTROL | 0x0004_0000;
    const READ_AND_WRITE: u32 = 0xC000_0000;
    const LIST: u32 = 1;

    pub fn folder(at: &Path) -> io::Result<()> {
        make(at, |new| own(&mut look(new, READ_CONTROL | WRITE_OWNER)?))
    }

    pub fn home(at: &Path) -> io::Result<()> {
        fs::create_dir_all(parent(at))?;
        make(at, keep_to_us)
    }

    fn parent(at: &Path) -> &Path {
        match at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        }
    }

    /// Complete under its name or not there at all, so that nobody sees it before it is private.
    fn make(at: &Path, finish: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
        if fs::symlink_metadata(at).is_ok() {
            return Ok(());
        }
        let number = getrandom::u64().map_err(io::Error::other)?;
        let new = parent(at).join(format!(".new-{number:016x}"));
        fs::create_dir(&new)?;
        let made = finish(&new).and_then(|()| fs::rename(&new, at));
        if made.is_err() {
            let _ = fs::remove_dir(&new);
            // Another process was faster.
            if fs::symlink_metadata(at).is_ok() {
                return Ok(());
            }
        }
        made
    }

    /// Let in us and Windows itself and nobody else, whatever the folder above allows.
    fn protect(it: &mut File, passed_on: &str) -> io::Result<()> {
        own(it)?;
        let us = current_process_sid()?;
        let us = ConvertSidToStringSid(&us)?;
        let us = us.to_string_lossy();
        let wanted = format!("D:P(A;{passed_on};FA;;;{us})(A;{passed_on};FA;;;SY)");
        let wanted: LocalBox<SecurityDescriptor> = wanted.parse()?;
        SetSecurityInfo(
            it,
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
            None,
            None,
            wanted.dacl(),
            None,
        )
    }

    /// An owner may always say who gets in, but not who owns it: that takes a right of its own, which
    /// only an elevated process needs.
    fn to_change(options: &mut OpenOptions, at: &Path, access: u32) -> io::Result<File> {
        match options.access_mode(access | WRITE_OWNER).open(at) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                options.access_mode(access).open(at)
            }
            opened => opened,
        }
    }

    /// Nobody else can have it open meanwhile, or have put anything in before.
    fn keep_to_us(at: &Path) -> io::Result<()> {
        let mut options = OpenOptions::new();
        options
            .share_mode(0)
            .custom_flags(FOLDER_TOO | REPARSE_POINT);
        let mut folder = to_change(&mut options, at, CHANGE_CONTROL | LIST)?;
        protect(&mut folder, "OICI")?;
        drop(folder);
        match fs::read_dir(at)?.next() {
            None => Ok(()),
            Some(_) => Err(io::ErrorKind::DirectoryNotEmpty.into()),
        }
    }

    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        options.custom_flags(REPARSE_POINT)
    }

    /// Of what an elevated process makes, Windows calls the administrators the owner, and an owner
    /// may always let others in.
    pub fn create(at: &Path) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = to_change(private(&mut options), at, READ_AND_WRITE)?;
        match own(&mut file).and_then(|()| is_private_file(&file)) {
            Ok(true) => return Ok(file),
            made => {
                drop(file);
                fs::remove_file(at)?;
                made?;
            }
        }
        // In a folder that others get at. Nobody can have it open before it is ours alone.
        let mut file = to_change(options.share_mode(0), at, CHANGE_CONTROL)?;
        let made = protect(&mut file, "");
        drop(file);
        let made = made.and_then(|()| {
            let file = private(OpenOptions::new().read(true).write(true)).open(at)?;
            match is_private_file(&file)? {
                true => Ok(file),
                false => Err(io::ErrorKind::PermissionDenied.into()),
            }
        });
        if made.is_err() {
            let _ = fs::remove_file(at);
        }
        made
    }

    fn own(file: &mut File) -> io::Result<()> {
        let us = current_process_sid()?;
        let (kind, owner) = (SeObjectType::SE_FILE_OBJECT, SecurityInformation::Owner);
        if GetSecurityInfo(file, kind, owner)?.owner() == Some(&us) {
            return Ok(());
        }
        SetSecurityInfo(file, kind, owner, Some(&us), None, None, None)
    }

    pub fn is_private(at: &Path) -> io::Result<bool> {
        is_private_file(&look(at, READ_CONTROL)?)
    }

    pub fn is_private_folder(at: &Path) -> io::Result<bool> {
        let folder = look(at, READ_CONTROL)?;
        Ok(folder.metadata()?.is_dir() && is_private_file(&folder)?)
    }

    pub use is_private_folder as is_own_folder;

    /// Whether it is ours, and nobody but us and Windows itself gets at it.
    pub fn is_private_file(file: &File) -> io::Result<bool> {
        let us = current_process_sid()?;
        let about = GetSecurityInfo(
            file,
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Owner | SecurityInformation::Dacl,
        )?;
        let system: LocalBox<Sid> = "S-1-5-18".parse()?;
        // Without a list everybody may do everything.
        let Some(list) = about.dacl() else {
            return Ok(false);
        };
        let allows_nobody_else = (0..list.len()).all(|n| {
            list.get_ace(n).is_some_and(|entry| {
                entry.ace_type() == AceType::ACCESS_DENIED_ACE_TYPE
                    || (entry.sid()).is_some_and(|who| *who == *us || *who == *system)
            })
        });
        // They own what an elevated process makes, also what SQLite makes there by itself. That lets in
        // nobody more: only an elevated process counts as one of them, and none is kept out anyway.
        let administrators: LocalBox<Sid> = "S-1-5-32-544".parse()?;
        let is_owned = (about.owner()).is_some_and(|who| *who == *us || *who == *administrators);
        Ok(allows_nobody_else && is_owned)
    }

    /// Also a socket, which cannot be opened to read it.
    fn look(at: &Path, access: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(access)
            .custom_flags(FOLDER_TOO | REPARSE_POINT)
            .open(at)
    }

    pub fn id(at: &Path) -> io::Result<(u64, u64)> {
        let about = winapi_util::file::information(look(at, 0)?)?;
        Ok((about.volume_serial_number(), about.file_index()))
    }

    /// Windows opens no folder to flush it, and keeps the names in it by itself.
    pub fn sync_folder(_: &Path) -> io::Result<()> {
        Ok(())
    }
}

/// Make the folder `at` for this user alone, inside of one that is. One that is there stays as it is.
pub fn folder(at: &Path) -> io::Result<()> {
    system::folder(at)
}

/// Make the folder `at` for this user alone, and what it is in. One that is there stays as it is.
pub fn home(at: &Path) -> io::Result<()> {
    system::home(at)
}

/// Make the folders that `path` names, one in another, in `home`, which is this user's alone. Fails if
/// one of them is a link or somebody else's: it could lead anywhere, and what is in it is removed.
pub fn below(home: &Path, path: &str) -> io::Result<PathBuf> {
    let mut at = home.to_owned();
    for name in path.split('/') {
        at.push(name);
        folder(&at)?;
        if !system::is_own_folder(&at)? {
            let why = format!(
                "{} is a link or not yours alone; remove it and try again",
                at.display()
            );
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        }
    }
    Ok(at)
}

/// Open a file for this user alone, inside of a folder that is. A link is not followed.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    system::private(options)
}

/// Make a file for this user alone, to read and to write. Fails if there is anything of this name.
pub fn create(at: &Path) -> io::Result<File> {
    system::create(at)
}

/// Open a file for this user alone to add to it. It is made if there is none.
pub fn append(at: &Path) -> io::Result<File> {
    match create(at) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => private(OpenOptions::new().append(true)).open(at),
    }
}

/// Whether the file or folder `at` is this user's, and nobody else gets at it. A link is not
/// followed.
pub fn is_private(at: &Path) -> io::Result<bool> {
    system::is_private(at)
}

/// The same, and it is a folder.
pub fn is_private_folder(at: &Path) -> io::Result<bool> {
    system::is_private_folder(at)
}

/// Whether an open file is a regular one that was made here, and nobody else gets at it.
pub fn is_private_file(file: &File) -> io::Result<bool> {
    Ok(file.metadata()?.is_file() && system::is_private_file(file)?)
}

/// The one full name of what is at `at`, without links. On Windows as programs there take it: many do
/// not know the form that begins with `\\?\`.
pub fn full(at: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    return at.canonicalize();
    #[cfg(windows)]
    return dunce::canonicalize(at);
}

/// Make `at` a link to `target`.
pub fn link(target: &Path, at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, at);
    // An ordinary user of Windows may not make one.
    #[cfg(windows)]
    return Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "{} cannot be made a link to {}",
            at.display(),
            target.display()
        ),
    ));
}

/// Which file or folder has this name now. A link is not followed.
pub fn id(at: &Path) -> io::Result<(u64, u64)> {
    system::id(at)
}

/// How many bytes this user can still write where `at` is.
#[cfg(unix)]
pub fn free(at: &Path) -> io::Result<u64> {
    let space = nix::sys::statvfs::statvfs(at)?;
    #[allow(clippy::unnecessary_cast)] // it is narrower on macOS
    Ok(space.blocks_available() as u64 * space.fragment_size() as u64)
}

/// How many bytes this user can still write where `at` is.
#[cfg(windows)]
pub fn free(at: &Path) -> io::Result<u64> {
    fs2::available_space(at)
}

/// Make sure that the names in the folder `at` outlive a power failure.
pub fn sync_folder(at: &Path) -> io::Result<()> {
    system::sync_folder(at)
}
