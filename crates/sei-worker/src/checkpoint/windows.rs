//! Git for Windows treats a junction as an ordinary directory. Keep each directory in place
//! from the first lookup through the last Git command, even for writers outside this daemon.
use super::{ScratchIndex, git};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Seek, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const REPARSE_POINT: u32 = 0x400;

fn denied(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why)
}

fn text(name: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn names(list: &[u8]) -> impl Iterator<Item = io::Result<&str>> {
    list.split(|b| *b == 0).filter(|n| !n.is_empty()).map(text)
}

/// Neither deletion nor changing a directory into a reparse point is shared.
fn pin(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err(denied(format!(
            "{} is not an ordinary directory",
            path.display()
        )));
    }
    Ok(file)
}

/// Windows reports both directory symlinks and junctions as links. Ask Git how it sees
/// this leaf today, without an index entry that could hide the change. Directories end in '/'.
fn git_link(root: &Path, name: &str) -> io::Result<bool> {
    let empty = ScratchIndex::new(root)?;
    let args = [
        "--literal-pathspecs",
        "ls-files",
        "-z",
        "--others",
        "--directory",
        "--",
        name,
    ];
    let listed = git(root, &empty.env(), &args)?;
    Ok(listed.strip_suffix(&[0]) == Some(name.as_bytes()))
}

pub(crate) struct Folders<'a> {
    root: &'a Path,
    pinned: BTreeMap<String, File>,
    prune: BTreeSet<String>,
    links: BTreeSet<String>,
}

impl Drop for Folders<'_> {
    fn drop(&mut self) {
        // Git could not remove the directories it emptied. Release each child before its parent.
        while let Some(name) = self.prune.pop_last() {
            if let Some(handle) = self.pinned.remove(&name) {
                drop(handle);
                let _ = fs::remove_dir(self.root.join(name));
            }
        }
    }
}

impl<'a> Folders<'a> {
    fn new(root: &'a Path) -> io::Result<Self> {
        Ok(Self {
            root,
            prune: BTreeSet::new(),
            links: BTreeSet::new(),
            pinned: BTreeMap::from([(String::new(), pin(root)?)]),
        })
    }

    /// Stage only present files. For a write, make and pin missing parents and refuse links.
    fn inspect(&mut self, name: &str, writing: bool) -> io::Result<bool> {
        if name.contains(['\\', ':'])
            || name.split('/').any(|part| {
                part.is_empty() || part.ends_with([' ', '.']) || part.eq_ignore_ascii_case(".git")
            })
        {
            return Err(denied(format!("{name} is not a plain Git path")));
        }
        let ends = name
            .match_indices('/')
            .map(|(end, _)| end)
            .chain([name.len()]);
        for end in ends {
            let at = &name[..end];
            let leaf = end == name.len();
            if self.pinned.contains_key(at) {
                if writing && leaf {
                    return Err(denied(format!("{at} is a directory")));
                }
                continue;
            }
            let path = self.root.join(at);
            match fs::symlink_metadata(&path) {
                Ok(meta) if leaf && meta.is_symlink() && git_link(self.root, at)? => break,
                Ok(meta) if meta.file_attributes() & REPARSE_POINT != 0 => {
                    if writing {
                        return Err(denied(format!(
                            "{at} is a link to another folder, and nothing is changed there; remove it first"
                        )));
                    }
                    self.links.insert(at.to_owned());
                    return Ok(false);
                }
                Ok(meta) if leaf => {
                    if writing && meta.is_dir() {
                        return Err(denied(format!("{at} is a directory")));
                    }
                    if !meta.is_dir() {
                        if writing {
                            for (i, _) in name.match_indices('/') {
                                self.prune.insert(name[..i].to_owned());
                            }
                        }
                        break;
                    }
                }
                Ok(meta) if !meta.is_dir() && !writing => return Ok(false),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if !writing {
                        return Ok(false);
                    }
                    if leaf {
                        break;
                    }
                    // Git must never create an unchecked ancestor after preflight.
                    fs::create_dir(&path)?;
                    self.prune.insert(at.to_owned());
                }
                Err(e) => return Err(e),
            }
            self.pinned.insert(at.to_owned(), pin(&path)?);
        }
        Ok(true)
    }

    pub(super) fn files(root: &'a Path, paths: &[String]) -> io::Result<Self> {
        let mut folders = Self::new(root)?;
        for path in paths {
            folders.inspect(path, true)?;
        }
        Ok(folders)
    }
}

/// A reset may refresh even an entry whose blob did not change.
pub(crate) fn may_become<'a>(root: &'a Path, from: &str, to: &str) -> io::Result<Folders<'a>> {
    let mut folders = Folders::new(root)?;
    for tree in [from, to] {
        let all = ["ls-tree", "-r", "-z", "--name-only", "--full-tree", tree];
        for name in names(&git(root, &[], &all)?) {
            folders.inspect(name?, true)?;
        }
    }
    Ok(folders)
}

/// A fast-forward only needs the changed paths. An unrelated dirty folder stays as it is.
pub(crate) fn merging<'a>(root: &'a Path, to: &str) -> io::Result<Folders<'a>> {
    let mut folders = Folders::new(root)?;
    let changed = [
        "diff",
        "--no-renames",
        "--no-relative",
        "--name-only",
        "-z",
        "HEAD",
        to,
        "--",
    ];
    for name in names(&git(root, &[], &changed)?) {
        folders.inspect(name?, true)?;
    }
    Ok(folders)
}

pub(super) fn restoring<'a, 'p>(
    repo: &Path,
    commit: &str,
    into: &'a Path,
    paths: &'p [String],
) -> io::Result<(Folders<'a>, Vec<&'p String>)> {
    let folders = Folders::files(into, paths)?;
    let mut present = BTreeSet::new();
    // Even a literal pathspec expands a tree in the source when the destination is absent.
    if !paths.is_empty() {
        let mut args = vec![
            "--literal-pathspecs",
            "ls-tree",
            "--full-tree",
            "-z",
            commit,
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        for item in names(&git(repo, &[], &args)?) {
            let (entry, name) = item?.split_once('\t').ok_or(io::ErrorKind::InvalidData)?;
            if entry.split_whitespace().nth(1) != Some("blob") {
                return Err(denied(format!("{name} is not a file")));
            }
            present.insert(name.to_owned());
        }
    }
    let there = paths.iter().filter(|p| present.contains(*p)).collect();
    Ok((folders, there))
}

pub(super) fn stage(root: &Path, index: &ScratchIndex) -> io::Result<()> {
    let mut folders = Folders::new(root)?;
    let mut look = Vec::new();
    let tracked = git(root, &index.env(), &["ls-files", "-z"])?;
    let new = git(
        root,
        &index.env(),
        &["ls-files", "-z", "-o", "--directory", "--exclude-standard"],
    )?;
    let mut removed = tempfile::tempfile()?;
    let mut added = tempfile::tempfile()?;
    for name in names(&tracked) {
        let name = name?;
        let dest = if folders.inspect(name, false)? {
            &mut added
        } else {
            &mut removed
        };
        write!(dest, "{name}\0")?;
    }
    for name in names(&new) {
        let name = name?;
        let path = name.trim_end_matches('/');
        if folders.inspect(path, false)? && name.ends_with('/') && folders.pinned.contains_key(path)
        {
            look.push(path.to_owned());
        }
    }
    // Git lists each new directory once, without its contents.
    while let Some(folder) = look.pop() {
        for entry in fs::read_dir(root.join(&folder))? {
            let entry = entry?;
            let file = entry.file_name();
            let part = file.to_str().ok_or(io::ErrorKind::InvalidData)?;
            let name = format!("{folder}/{part}");
            if folders.inspect(&name, false)? && folders.pinned.contains_key(&name) {
                look.push(name);
            }
        }
    }
    // Stage only checked leaves. A recursive add could discover another junction after the walk.
    let exclude: Vec<_> = folders
        .links
        .iter()
        .map(|p| format!(":(exclude,literal){p}"))
        .collect();
    let mut args = vec!["ls-files", "-z", "-o", "--exclude-standard", "--", "."];
    args.extend(exclude.iter().map(String::as_str));
    for name in names(&git(root, &index.env(), &args)?) {
        let name = name?.trim_end_matches('/');
        if folders.inspect(name, false)? {
            write!(added, "{name}\0")?;
        }
    }
    // Keep existing index modes, in particular executable bits Windows cannot supply.
    update(root, index, "--force-remove", removed)?;
    update(root, index, "--add", added)
}

fn update(root: &Path, index: &ScratchIndex, action: &str, mut input: File) -> io::Result<()> {
    if input.stream_position()? == 0 {
        return Ok(());
    }
    input.rewind()?;
    let out = crate::process::git(root)?
        .env("GIT_INDEX_FILE", &index.0)
        .args(["update-index", action, "-z", "--stdin"])
        .stdin(input)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(super::text(out.stderr)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_directories_cannot_be_replaced_until_git_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("src");
        fs::create_dir(&src).unwrap();
        let paths = ["src/new/file".into()];
        let guard = Folders::files(root, &paths).unwrap();
        for path in [src.clone(), src.join("new")] {
            assert!(fs::rename(&path, root.join("moved")).is_err());
        }
        fs::write(src.join("new/file"), "written").unwrap();
        drop(guard);
        fs::rename(src.join("new"), root.join("moved")).unwrap();
        fs::rename(&src, root.join("other")).unwrap();
    }

    #[test]
    fn an_uninspectable_directory_stops_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("src");
        fs::create_dir(&src).unwrap();
        let lock = File::options()
            .read(true)
            .share_mode(0)
            .custom_flags(BACKUP_SEMANTICS)
            .open(src)
            .unwrap();
        let paths = ["src/missing/file".into()];
        assert!(Folders::files(root, &paths).is_err());
        assert!(!root.join("src/missing").exists());
        drop(lock);
        Folders::files(root, &paths).unwrap();
    }

    #[test]
    fn an_invalid_git_name_cannot_alias_a_real_file() {
        let mut paths = names(b"\xef\xbf\xbd/file\0\xff/file\0");
        assert_eq!(paths.next().unwrap().unwrap(), "�/file");
        assert_eq!(
            paths.next().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn a_tracked_symbolic_link_stays_in_a_snapshot() {
        tracked_link(false);
    }

    #[test]
    fn a_directory_symlink_is_a_leaf_and_never_a_parent() {
        tracked_link(true);
    }

    fn tracked_link(directory: bool) {
        use super::super::{capture, restore_in_place};
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let dir = tempfile::tempdir().unwrap();
        let root = &dir.path().join("repo");
        fs::create_dir(root).unwrap();
        let run = |args: &[&str]| {
            let id = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            git(root, &[], &[&id[..], args].concat()).unwrap()
        };
        run(&["init", "-q"]);
        run(&["config", "core.symlinks", "true"]);
        let alias = root.join("alias");
        let outside = dir.path().join("outside");
        let target = if directory {
            "../outside"
        } else {
            "../outside/mine"
        };
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("mine"), "original").unwrap();
        let linked = if directory {
            symlink_dir(target, &alias)
        } else {
            symlink_file(target, &alias)
        };
        if let Err(e) = &linked
            && e.raw_os_error() == Some(1314)
        {
            eprintln!("creating a symbolic link requires Developer Mode or the symlink privilege");
            return;
        }
        linked.unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-qm", "first"]);
        let head = run(&["ls-tree", "-r", "HEAD"]);
        assert!(head.starts_with(b"120000 "));
        let before = capture(root, "before", None).unwrap();
        assert_eq!(run(&["ls-tree", "-r", &before.tree]), head);
        assert!(Folders::files(root, &["alias/mine".into()]).is_err());
        may_become(root, "HEAD", &before.commit).unwrap();

        if directory {
            fs::remove_dir(&alias).unwrap();
        } else {
            fs::remove_file(&alias).unwrap();
        }
        fs::write(&alias, "regular").unwrap();
        let after = capture(root, "after", None).unwrap();
        restore_in_place(&before, &after).unwrap();
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new(target));
        restore_in_place(&after, &before).unwrap();
        assert_eq!(fs::read(&alias).unwrap(), b"regular");
        assert_eq!(fs::read(outside.join("mine")).unwrap(), b"original");
    }
}
