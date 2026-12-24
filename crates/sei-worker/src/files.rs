//! File access for a harness without a sandbox of its own. Every path is walked from an open
//! handle on the workspace, one name at a time, and never through a symbolic link. What was
//! checked is what is read or replaced: nothing is looked up by path a second time.
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat, renameat},
    sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, mkdirat},
    unistd::{UnlinkatFlags, unlinkat},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{Read, Write},
    os::fd::{AsFd, OwnedFd},
    path::{Component, Path, PathBuf},
};

/// Largest file read, edited or written.
const MAX_FILE: u64 = 8 * 1024 * 1024;
/// Most text one answer carries.
const MAX_ANSWER: usize = 50 * 1024;
const MAX_ENTRIES: usize = 2000;

/// Names that hold credentials or decide what runs outside the harness. Nothing below them is
/// written, wherever they are in the workspace.
const PROTECTED: [&str; 13] = [
    ".git",
    ".gitmodules",
    "sei.json",
    ".sei",
    ".mcp.json",
    ".claude",
    ".codex",
    ".cursor",
    ".agents",
    ".pi",
    ".vscode",
    ".idea",
    ".husky",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The path names something outside the workspace.
    Outside,
    /// Not done, and why. The harness may go on and try something else.
    Denied(String),
}

fn denied(why: impl Into<String>) -> Refused {
    Refused::Denied(why.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Folder,
    /// Never followed.
    Link,
    Other,
}

/// What a folder holds under one name.
#[derive(Debug, Serialize)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub byte_length: u64,
}

/// Whether the call changes a file.
pub fn writes(tool: &str) -> bool {
    matches!(tool, "sei_write" | "sei_edit")
}

/// A workspace, held open so that it stays the same folder whatever its path later names.
pub struct Workspace {
    root: OwnedFd,
    /// The path as given and with its links resolved: a harness may use either.
    names: [PathBuf; 2],
}

impl Workspace {
    pub fn open(root: &Path) -> std::io::Result<Self> {
        Ok(Self {
            root: File::open(root)?.into(),
            names: [root.to_owned(), root.canonicalize()?],
        })
    }

    /// Carry out one call. The text is the answer for the model.
    pub fn call(&self, tool: &str, params: &Value) -> Result<String, Refused> {
        let text = |key: &str| {
            params[key]
                .as_str()
                .ok_or_else(|| denied(format!("`{key}` must be text")))
        };
        let path = match (tool, &params["path"]) {
            ("sei_list", Value::Null) => ".",
            _ => text("path")?,
        };
        let parts = self.parts(path)?;
        let named = |name: &str| parts.iter().any(|part| same_name(part, name));
        if writes(tool) && PROTECTED.iter().any(|name| named(name)) {
            return Err(denied("this file is protected and is not changed"));
        }
        match tool {
            "sei_list" => self.list(&parts),
            "sei_read" => self.read(&parts, params["offset"].as_u64().unwrap_or(1)),
            "sei_write" => self.write(&parts, text("content")?.as_bytes(), None),
            "sei_edit" => self.edit(&parts, text("old")?, text("new")?),
            _ => Err(denied("not authorized")),
        }
    }

    /// What is in the folder `path`, sorted by name, without Git's own files.
    pub fn entries(&self, path: &str) -> Result<Vec<Entry>, Refused> {
        let mut entries = self.within(&self.parts(path)?)?;
        entries.retain(|entry| !same_name(OsStr::new(&entry.name), ".git"));
        Ok(entries)
    }

    /// All of the file `path`.
    pub fn bytes(&self, path: &str) -> Result<Vec<u8>, Refused> {
        self.load(&self.parts(path)?).map(|(_, _, bytes)| bytes)
    }

    /// The names from the workspace down to `path`, with `.` and `..` worked out as text.
    fn parts(&self, path: &str) -> Result<Vec<OsString>, Refused> {
        let mut path = Path::new(path);
        if path.is_absolute() {
            path = (self.names.iter())
                .find_map(|name| path.strip_prefix(name).ok())
                .ok_or(Refused::Outside)?;
        }
        let mut parts = Vec::new();
        for part in path.components() {
            match part {
                Component::Normal(name) => parts.push(name.to_owned()),
                Component::CurDir => {}
                Component::ParentDir => drop(parts.pop().ok_or(Refused::Outside)?),
                _ => return Err(Refused::Outside),
            }
        }
        if parts.iter().any(|part| same_name(part, ".git")) {
            return Err(denied("Git's own files are not available"));
        }
        Ok(parts)
    }

    /// Open the folder `parts` names, creating what is missing if `create`.
    fn folder(&self, parts: &[OsString], create: bool) -> Result<OwnedFd, Refused> {
        let mut fd = self.root.try_clone().map_err(|e| denied(e.to_string()))?;
        for part in parts {
            if create {
                match mkdirat(&fd, part.as_os_str(), Mode::from_bits_truncate(0o777)) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(e) => return Err(failed(part, e)),
                }
            }
            fd = open(&fd, part, OFlag::O_RDONLY | OFlag::O_DIRECTORY)?;
        }
        Ok(fd)
    }

    fn list(&self, parts: &[OsString]) -> Result<String, Refused> {
        let entries = self.within(parts)?;
        let mark = |kind| match kind {
            Kind::Folder => "/",
            Kind::Link => "@",
            _ => "",
        };
        let names = entries.iter().take(MAX_ENTRIES);
        let mut names: Vec<_> = names
            .map(|e| format!("{}{}", e.name, mark(e.kind)))
            .collect();
        let more = entries.len() - names.len();
        if more > 0 {
            names.push(format!("[{more} more entries are not shown]"));
        }
        Ok(names.join("\n"))
    }

    fn within(&self, parts: &[OsString]) -> Result<Vec<Entry>, Refused> {
        // Opened anew: reading a folder moves the position its handles share.
        let folder = openat(
            self.folder(parts, false)?,
            ".",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| denied(e.desc()))?;
        let at = folder.try_clone().map_err(|e| denied(e.to_string()))?;
        let mut entries = Vec::new();
        for entry in Dir::from_fd(folder).map_err(|e| denied(e.desc()))?.iter() {
            let entry = entry.map_err(|e| denied(e.desc()))?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let stat = fstatat(&at, name, AtFlags::AT_SYMLINK_NOFOLLOW).ok();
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
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn load(&self, parts: &[OsString]) -> Result<(OwnedFd, FileStat, Vec<u8>), Refused> {
        let (name, folder) = parts.split_last().ok_or_else(|| denied("is a folder"))?;
        let folder = self.folder(folder, false)?;
        // Without O_NONBLOCK, opening a pipe would wait for a writer.
        let fd = open(&folder, name, OFlag::O_RDONLY | OFlag::O_NONBLOCK)?;
        let stat = fstat(&fd).map_err(|e| failed(name, e))?;
        if kind(&stat) != SFlag::S_IFREG {
            return Err(denied(format!("{} is not a file", name.display())));
        }
        let mut bytes = Vec::new();
        File::from(fd)
            .take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| denied(e.to_string()))?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(denied(format!("{} is too large", name.display())));
        }
        Ok((folder, stat, bytes))
    }

    fn text(&self, parts: &[OsString]) -> Result<(FileStat, String), Refused> {
        let (_, stat, bytes) = self.load(parts)?;
        let text = String::from_utf8(bytes).map_err(|_| denied("this is not UTF-8 text"))?;
        Ok((stat, text))
    }

    fn read(&self, parts: &[OsString], first: u64) -> Result<String, Refused> {
        let (_, text) = self.text(parts)?;
        let mut answer = String::new();
        for (number, line) in (1..).zip(text.split_inclusive('\n')) {
            if number < first.max(1) {
                continue;
            }
            if answer.len() + line.len() <= MAX_ANSWER {
                answer.push_str(line);
                continue;
            }
            if answer.is_empty() {
                // One line longer than an answer: its start is all there is to show.
                answer.push_str(&line[..line.floor_char_boundary(MAX_ANSWER)]);
                answer.push_str(&format!("\n[line {number} is cut off here]"));
            } else {
                answer.push_str(&format!("[more follows; go on with offset {number}]"));
            }
            break;
        }
        Ok(answer)
    }

    fn edit(&self, parts: &[OsString], old: &str, new: &str) -> Result<String, Refused> {
        let (stat, text) = self.text(parts)?;
        match text.matches(old).count() {
            1 if !old.is_empty() => {}
            found => {
                return Err(denied(format!(
                    "`old` must occur exactly once, not {found} times"
                )));
            }
        }
        self.write(parts, text.replacen(old, new, 1).as_bytes(), Some(&stat))
    }

    /// Put `content` in place of the file in one step. The name is replaced, never followed, so
    /// neither a link nor another name of the old file is written through. `read` is the file
    /// the content was made from; one that changed since is left alone.
    fn write(
        &self,
        parts: &[OsString],
        content: &[u8],
        read: Option<&FileStat>,
    ) -> Result<String, Refused> {
        let (name, folder) = parts.split_last().ok_or_else(|| denied("is a folder"))?;
        if content.len() as u64 > MAX_FILE {
            return Err(denied("the text is too large"));
        }
        let folder = self.folder(folder, read.is_none())?;
        let there = || match fstatat(&folder, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) if kind(&stat) == SFlag::S_IFREG => Ok(Some(stat)),
            Ok(_) => Err(denied(format!("{} is not a file", name.display()))),
            Err(Errno::ENOENT) => Ok(None),
            Err(e) => Err(failed(name, e)),
        };
        let mode = there()?.map(|stat| Mode::from_bits_truncate(stat.st_mode & 0o777));
        let temporary = format!(".sei-{}", uuid::Uuid::new_v4());
        let fd = openat(
            &folder,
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
            renameat(&folder, temporary.as_str(), &folder, name.as_os_str())
                .map_err(|e| failed(name, e))
        })();
        if replaced.is_err() {
            let _ = unlinkat(&folder, temporary.as_str(), UnlinkatFlags::NoRemoveDir);
        }
        replaced.map(|()| "done".into())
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

/// macOS and Windows disks find a file under other cases of its name, some of them outside
/// ASCII, such as `ſ` for `s`. HFS+ also ignores invisible characters in it.
fn same_name(part: &OsStr, name: &str) -> bool {
    let mut part = part.to_string_lossy().into_owned();
    part.retain(|c| {
        !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{206a}'..='\u{206f}' | '\u{feff}')
    });
    part.to_uppercase() == name.to_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_changed_since_it_was_read_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a");
        std::fs::write(&file, "one").unwrap();
        let workspace = Workspace::open(dir.path()).unwrap();
        let parts = [OsString::from("a")];
        let (_, read, _) = workspace.load(&parts).unwrap();
        std::fs::write(&file, "someone else's").unwrap();
        let late = workspace.write(&parts, b"two", Some(&read));
        assert!(matches!(late, Err(Refused::Denied(_))));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "someone else's");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
