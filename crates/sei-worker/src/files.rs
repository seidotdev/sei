//! File access for a harness without a sandbox of its own. Every path is walked from an open
//! handle on the workspace, one name at a time, and never through a symbolic link. What was
//! checked is what is read or replaced: nothing is looked up by path a second time.
use serde::Serialize;
use serde_json::Value;
use std::{
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
};
pub use system::{Folder, Stat};

#[cfg(unix)]
#[path = "files/unix.rs"]
mod system;
#[cfg(windows)]
#[path = "files/windows.rs"]
mod system;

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
    root: Folder,
    /// The path as given and with its links resolved: a harness may use either.
    names: [PathBuf; 2],
}

impl Workspace {
    pub fn open(root: &Path) -> std::io::Result<Self> {
        Ok(Self {
            root: Folder::open(root)?,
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
    fn folder(&self, parts: &[OsString], create: bool) -> Result<Folder, Refused> {
        let mut folder = self.root.again().map_err(|e| denied(e.to_string()))?;
        for part in parts {
            folder = folder.enter(part, create)?;
        }
        Ok(folder)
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
        let mut entries = self.folder(parts, false)?.entries()?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    fn load(&self, parts: &[OsString]) -> Result<(Folder, Stat, Vec<u8>), Refused> {
        let (name, folder) = parts.split_last().ok_or_else(|| denied("is a folder"))?;
        let folder = self.folder(folder, false)?;
        let (stat, bytes) = folder.load(name, MAX_FILE)?;
        Ok((folder, stat, bytes))
    }

    fn text(&self, parts: &[OsString]) -> Result<(Stat, String), Refused> {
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
        read: Option<&Stat>,
    ) -> Result<String, Refused> {
        let (name, folder) = parts.split_last().ok_or_else(|| denied("is a folder"))?;
        if content.len() as u64 > MAX_FILE {
            return Err(denied("the text is too large"));
        }
        self.folder(folder, read.is_none())?
            .put(name, content, read)?;
        Ok("done".into())
    }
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
