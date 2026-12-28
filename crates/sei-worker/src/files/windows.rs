//! What [`super::Workspace`] does with a folder, by its handle.
use super::{Entry, Kind, Refused, denied};
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsMaybeDirExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, Metadata, OpenOptions, OpenOptionsExt},
};
use std::{
    ffi::OsStr,
    io::{self, ErrorKind, Read, Write},
    path::Path,
};

/// Read and write, but not rename or remove: a folder keeps its place while it is worked in.
const SHARED: u32 = 1 | 2;

pub struct Folder(Dir);

/// Which file, how long, and when it was changed last.
#[derive(PartialEq, Eq)]
pub struct Stat(u64, u64, u64, Option<std::time::SystemTime>);

impl Stat {
    fn of(about: &Metadata) -> Self {
        let changed = about.modified().ok().map(|at| at.into_std());
        Self(about.dev(), about.ino(), about.len(), changed)
    }
}

/// How something is opened: itself, if it is a link.
fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.follow(FollowSymlinks::No).share_mode(SHARED);
    options
}

/// Windows takes some names for another file than the one that has this name, or for none at all.
fn plain(name: &OsStr) -> Result<&str, Refused> {
    let refused = || denied(format!("{} is not a usable name", name.display()));
    let text = name.to_str().ok_or_else(refused)?;
    let odd = |c: char| c < ' ' || r#"":*?<>|/\"#.contains(c);
    let stem = text.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_uppercase();
    let numbered = |of: &str| {
        (stem.strip_prefix(of)).is_some_and(|n| {
            let mut n = n.chars();
            n.next().is_some_and(|n| "123456789¹²³".contains(n)) && n.next().is_none()
        })
    };
    let device = ["CON", "PRN", "AUX", "NUL", "CLOCK$", "CONIN$", "CONOUT$"].contains(&&*stem)
        || numbered("COM")
        || numbered("LPT");
    match text.is_empty() || text.contains(odd) || text.ends_with([' ', '.']) || device {
        true => Err(refused()),
        false => Ok(text),
    }
}

fn failed(name: &OsStr, e: &io::Error) -> Refused {
    denied(format!("{}: {e}", name.display()))
}

impl Folder {
    pub fn open(at: &Path) -> io::Result<Self> {
        // The caller chose this one, so what leads to it may be a link.
        Ok(Self(Dir::open_ambient_dir(at, ambient_authority())?))
    }

    pub fn again(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    /// Windows also finds a file by a short name that it made up, such as `GIT~1`, and that no list
    /// shows. What a name stands for is decided by its text, so only the real one will do.
    fn real<'a>(&self, name: &'a OsStr) -> Result<&'a str, Refused> {
        let text = plain(name)?;
        if text.contains('~') && self.0.symlink_metadata(text).is_ok() {
            let mut entries = self.0.entries().map_err(|e| failed(name, &e))?;
            let same = |e: io::Result<cap_std::fs::DirEntry>| {
                e.is_ok_and(|e| super::same_name(&e.file_name(), text))
            };
            if !entries.any(same) {
                return Err(denied(format!("{text} is a short name; use the whole one")));
            }
        }
        Ok(text)
    }

    /// What has that name here, if anything has.
    pub fn what(&self, name: &OsStr) -> Result<Option<Kind>, Refused> {
        match self.0.symlink_metadata(self.real(name)?) {
            Ok(about) => Ok(Some(kind(&about))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(name, &e)),
        }
    }

    /// The folder `name` in this one, made first if `create`.
    pub fn enter(&self, name: &OsStr, create: bool) -> Result<Self, Refused> {
        let text = self.real(name)?;
        if create {
            match self.0.create_dir(text) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(failed(name, &e)),
                _ => {}
            }
        }
        let folder = (self.0.open_with(text, options().read(true).maybe_dir(true)))
            .map_err(|e| failed(name, &e))?;
        let about = folder.metadata().map_err(|e| failed(name, &e))?;
        match kind(&about) {
            Kind::Folder => Ok(Self(Dir::from_std_file(folder.into_std()))),
            Kind::Link => Err(linked(name)),
            _ => Err(denied(format!("{} is not a folder", name.display()))),
        }
    }

    pub fn entries(&self) -> Result<Vec<Entry>, Refused> {
        let whole = |e: io::Error| denied(e.to_string());
        let mut entries = Vec::new();
        for entry in self.0.entries().map_err(whole)? {
            let entry = entry.map_err(whole)?;
            let about = entry.metadata().ok();
            entries.push(Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                kind: about.as_ref().map_or(Kind::Other, kind),
                byte_length: about.map_or(0, |about| about.len()),
            });
        }
        Ok(entries)
    }

    /// All of the file `name`, if that is not more than `most`.
    pub fn load(&self, name: &OsStr, most: u64) -> Result<(Stat, Vec<u8>), Refused> {
        let file = (self.0)
            .open_with(self.real(name)?, options().read(true).maybe_dir(true))
            .map_err(|e| failed(name, &e))?;
        let about = file.metadata().map_err(|e| failed(name, &e))?;
        match kind(&about) {
            Kind::File => {}
            Kind::Link => return Err(linked(name)),
            _ => return Err(denied(format!("{} is not a file", name.display()))),
        }
        let mut bytes = Vec::new();
        (file.take(most + 1).read_to_end(&mut bytes)).map_err(|e| failed(name, &e))?;
        if bytes.len() as u64 > most {
            return Err(denied(format!("{} is too large", name.display())));
        }
        Ok((Stat::of(&about), bytes))
    }

    /// See [`super::Workspace::write`].
    pub fn put(&self, name: &OsStr, content: &[u8], read: Option<&Stat>) -> Result<(), Refused> {
        let text = self.real(name)?;
        let there = || match self.0.symlink_metadata(text) {
            Ok(about) if kind(&about) == Kind::File => Ok(Some(Stat::of(&about))),
            Ok(_) => Err(denied(format!("{text} is not a file"))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(name, &e)),
        };
        there()?;
        let temporary = format!(".sei-{}", uuid::Uuid::new_v4());
        let mut file = (self.0)
            .open_with(&temporary, options().write(true).create_new(true))
            .map_err(|e| failed(name, &e))?;
        let replaced = (|| {
            (file.write_all(content).and_then(|()| file.sync_all()))
                .map_err(|e| failed(name, &e))?;
            drop(file);
            if let Some(read) = read
                && there()?.as_ref() != Some(read)
            {
                return Err(denied("the file changed meanwhile; read it again"));
            }
            (self.0.rename(&temporary, &self.0, text)).map_err(|e| failed(name, &e))
        })();
        if replaced.is_err() {
            let _ = self.0.remove_file(&temporary);
        }
        replaced
    }
}

fn linked(name: &OsStr) -> Refused {
    denied(format!(
        "{}: is a link, which is not followed",
        name.display()
    ))
}

/// A junction is a link too.
fn kind(about: &Metadata) -> Kind {
    let of = about.file_type();
    match () {
        () if of.is_symlink() => Kind::Link,
        () if of.is_dir() => Kind::Folder,
        () if of.is_file() => Kind::File,
        () => Kind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use serde_json::json;
    use std::{fs, process::Command};

    #[test]
    fn no_name_leads_out_of_the_workspace_or_to_protected_files() {
        let dir = tempfile::tempdir().unwrap();
        let (work, outside) = (dir.path().join("work"), dir.path().join("outside"));
        for made in ["work/.git", "work/sub", "outside"] {
            fs::create_dir_all(dir.path().join(made)).unwrap();
        }
        for (at, what) in [
            ("work/.git/config", "git"),
            ("work/sub/a.txt", "a"),
            ("work/sei.json", "{}"),
            ("outside/secret", "secret"),
        ] {
            fs::write(dir.path().join(at), what).unwrap();
        }
        let junction = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([work.join("j"), outside.clone()])
            .output();
        assert!(junction.unwrap().status.success());
        // Making this one takes a right that not every user has.
        let linked = std::os::windows::fs::symlink_file(outside.join("secret"), work.join("s"));
        fs::hard_link(outside.join("secret"), work.join("h")).unwrap();
        let workspace = Workspace::open(&work).unwrap();
        let does = |tool: &str, path: &str| {
            let params = json!({ "path": path, "content": "x", "old": "e", "new": "x" });
            workspace.call(tool, &params)
        };
        let mut never = vec![
            "j",
            "j/secret",
            ".git/config",
            ".GIT/config",
            ".git::$INDEX_ALLOCATION/config",
            "sub/a.txt:hidden",
            "sub/a.txt::$DATA",
            "sub/a.txt.",
            "sub/a.txt ",
            ".git./config",
            "NUL",
            "sub/nul.txt",
            "COM1",
            "..\\outside\\secret",
            "sub/../../outside/secret",
            "\\\\?\\C:\\Windows\\win.ini",
            "C:\\Windows\\win.ini",
            "C:sub",
            "//localhost/c$/Windows/win.ini",
        ];
        if linked.is_ok() {
            never.push("s");
        }
        // Not every disk makes short names. Where it does not, these are names like any other.
        if fs::metadata(work.join("GIT~1")).is_ok() {
            never.extend(["GIT~1", "GIT~1/config", "sub/../git~1/config"]);
            assert!(does("sei_write", "SEI~1.JSO").is_err());
            println!("this disk makes short names");
        }
        for path in never {
            for tool in ["sei_read", "sei_write", "sei_edit", "sei_list"] {
                // A stream or a device could also answer.
                assert!(does(tool, path).is_err(), "{tool} {path}");
            }
        }
        for path in ["sei.json", "SEI.JSON", ".Sei/new"] {
            assert!(does("sei_write", path).is_err(), "{path}");
        }
        assert_eq!(fs::read(work.join(".git/config")).unwrap(), b"git");
        assert_eq!(fs::read(work.join("sei.json")).unwrap(), b"{}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);

        // What is meant for the workspace works, whatever way it is written.
        let absolute = work.join("sub").join("a.txt");
        for path in ["sub/a.txt", "sub\\A.txt", absolute.to_str().unwrap()] {
            assert_eq!(does("sei_read", path).unwrap(), "a", "{path}");
        }
        for path in ["new/deep/b.txt", "b~1.txt", "sub/a.txt", "h"] {
            assert_eq!(does("sei_write", path).unwrap(), "done", "{path}");
            assert_eq!(does("sei_read", path).unwrap(), "x", "{path}");
        }
        // The other name of that file still has what it had.
        assert_eq!(fs::read(outside.join("secret")).unwrap(), b"secret");
        let names = workspace.call("sei_list", &json!({})).unwrap();
        assert!(names.contains("j@") && names.contains("sub/"), "{names}");
        assert!(!names.contains(".sei-"), "{names}");
    }
}
