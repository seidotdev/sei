//! Workspace snapshots on disk. A Git snapshot is a commit built in a private index and kept
//! alive by a `refs/sei/checkpoints/*` ref, so the user's index, status, branch and history never
//! change. A plain directory is a manifest of regular files and in-tree links; its bytes live in
//! the Space's blob store, which the caller owns.
use crate::sandbox::Sandbox;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
};

/// `git -C dir args` with the base environment plus `extra`. Raw stdout, so `-z` paths survive.
fn git(dir: &Path, extra: &[(&str, &OsString)], args: &[&str]) -> io::Result<Vec<u8>> {
    let out = crate::process::git(dir)?
        .envs(extra.iter().map(|(k, v)| (k, v)))
        // A snapshot commit needs an identity even where the user configured none.
        .args([
            "-c",
            "user.name=Sei",
            "-c",
            "user.email=checkpoint@sei.invalid",
        ])
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

/// A private index file in the repository's Git directory, removed when dropped.
struct ScratchIndex(OsString);

impl ScratchIndex {
    fn new(repo: &Path) -> io::Result<Self> {
        let name = format!("sei-checkpoint-{}.index", ulid::Ulid::generate());
        let path = text(git(
            repo,
            &[],
            &["rev-parse", "--path-format=absolute", "--git-path", &name],
        )?);
        Ok(Self(path.into()))
    }
    fn env(&self) -> [(&'static str, &OsString); 1] {
        [("GIT_INDEX_FILE", &self.0)]
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// One repository's snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitSnapshot {
    pub repo_path: String,
    /// The ref that keeps the snapshot alive.
    #[serde(default)]
    pub git_ref: String,
    pub commit: String,
    pub tree: String,
    /// The branch commit the snapshot was taken on, `None` before the first commit.
    #[serde(alias = "head")]
    pub head_sha: Option<String>,
    /// Changes since the snapshot before it in the same series, or since `head_sha`.
    #[serde(default)]
    pub files_changed: u64,
    #[serde(default)]
    pub insertions: u64,
    #[serde(default)]
    pub deletions: u64,
}

/// The repository root containing `dir`.
pub fn toplevel(dir: &Path) -> io::Result<PathBuf> {
    // In a sandbox the repository's own settings could name another directory.
    if let Some(sandbox) = Sandbox::of(dir)? {
        return Ok(sandbox.repo().to_owned());
    }
    // Git has its own way to write one on Windows, and this is compared with others.
    let top = text(git(dir, &[], &["rev-parse", "--show-toplevel"])?);
    sei_os::fs::full(Path::new(&top))
}

/// Which of `paths` below `dir` Git leaves out of everything it records.
pub fn ignored(dir: &Path, paths: &[String]) -> io::Result<Vec<String>> {
    use std::io::Write;
    let mut asked = crate::process::git(dir)?
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut input = asked.stdin.take().expect("just piped");
    // From a thread of its own: Git answers before it has read everything.
    let all = paths.join("\0");
    let told = std::thread::spawn(move || input.write_all(all.as_bytes()));
    let out = asked.wait_with_output()?;
    let _ = told.join();
    // It ends with 1 where it ignores none of them.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(io::Error::other(text(out.stderr)));
    }
    let names = out
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty());
    Ok(names
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect())
}

/// True while another Git process holds the user's index lock.
pub fn index_locked(repo: &Path) -> io::Result<bool> {
    let lock = text(git(
        repo,
        &[],
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index.lock",
        ],
    )?);
    Ok(Path::new(&lock).exists())
}

/// Let go of a snapshot. Git itself removes what is in it at its next cleanup. A directory that is
/// no repository any more keeps none.
pub fn forget(repo: &Path, id: &str) -> io::Result<()> {
    if git(repo, &[], &["rev-parse", "--git-dir"]).is_err() {
        return Ok(());
    }
    let name = format!("refs/sei/checkpoints/{id}");
    git(repo, &[], &["update-ref", "-d", &name]).map(drop)
}

/// Snapshot the work tree, tracked and untracked files alike, minus ignored ones, and pin it
/// under `refs/sei/checkpoints/<id>`.
// shortcut: hashes every changed and untracked file on each capture; keep the scratch index
// between captures when large trees make this slow.
pub fn capture(repo: &Path, id: &str, previous: Option<&str>) -> io::Result<GitSnapshot> {
    let root = toplevel(repo)?;
    let head = head_of(&root);
    let tree = tree_of(&root, head.as_deref())?;
    let message = format!("sei checkpoint {id}");
    let mut args = vec!["commit-tree", tree.as_str(), "-m", message.as_str()];
    if let Some(h) = &head {
        args.extend(["-p", h.as_str()]);
    }
    let commit = text(git(&root, &[], &args)?);
    let git_ref = format!("refs/sei/checkpoints/{id}");
    git(&root, &[], &["update-ref", &git_ref, &commit])?;
    // A previous snapshot that is gone falls back to the branch commit.
    let base = previous
        .filter(|p| present(&root, p))
        .map(str::to_owned)
        .or_else(|| head.clone())
        .unwrap_or_else(|| EMPTY_TREE.into());
    let diff = changes(&root, &base, &commit)?;
    Ok(GitSnapshot {
        repo_path: root.to_string_lossy().into_owned(),
        git_ref,
        commit,
        tree,
        head_sha: head,
        files_changed: diff.len() as u64,
        insertions: diff.iter().filter_map(|c| c.insertions).sum(),
        deletions: diff.iter().filter_map(|c| c.deletions).sum(),
    })
}

fn head_of(root: &Path) -> Option<String> {
    git(
        root,
        &[],
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )
    .ok()
    .map(text)
    .filter(|h| !h.is_empty())
}

fn tree_of(root: &Path, head: Option<&str>) -> io::Result<String> {
    let index = ScratchIndex::new(root)?;
    match head {
        Some(h) => git(root, &index.env(), &["read-tree", h])?,
        None => git(root, &index.env(), &["read-tree", "--empty"])?,
    };
    let away = junctions(root, &index)?;
    let out: Vec<_> = (away.iter())
        .map(|name| format!(":(exclude,literal){name}"))
        .collect();
    if !away.is_empty() {
        // What it had there before has made room for the junction.
        let mut args = vec!["--literal-pathspecs", "rm", "-r", "-q", "--cached"];
        args.extend(["--ignore-unmatch", "--"]);
        args.extend(away.iter().map(String::as_str));
        git(root, &index.env(), &args)?;
    }
    let mut args = vec!["add", "-A", "--", "."];
    args.extend(out.iter().map(String::as_str));
    git(root, &index.env(), &args)?;
    Ok(text(git(root, &index.env(), &["write-tree"])?))
}

/// The junctions in the work tree that Git would go through. It takes one for a folder, so what it
/// leads to would be recorded, and later changed and deleted, as if it were in the repository.
// shortcut: all of them go on one command line, which fails on Windows from about 32,000
// characters; give them to Git in a file if anybody has that many outside of ignored folders.
fn junctions(root: &Path, index: &ScratchIndex) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    if cfg!(unix) {
        return Ok(found);
    }
    let names = git(root, &index.env(), &["ls-files", "-z"])?;
    let new = ["ls-files", "-z", "-o", "--directory", "--exclude-standard"];
    let new = git(root, &index.env(), &new)?;
    let mut seen = BTreeMap::new();
    let mut look: Vec<String> = Vec::new();
    for name in listed(&names).chain(listed(&new)) {
        match junction_on(root, &name, &mut seen) {
            Some(at) => found.push(at),
            None if name.ends_with('/') => look.push(name),
            None => {}
        }
    }
    // Git says of a new folder only that it is there.
    while let Some(folder) = look.pop() {
        for entry in fs::read_dir(root.join(&folder))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = format!("{folder}{}", entry.file_name().to_string_lossy());
            if kind.is_symlink() {
                found.push(name);
            } else if kind.is_dir() {
                look.push(name + "/");
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

fn listed(names: &[u8]) -> impl Iterator<Item = String> {
    let names = names.split(|byte| *byte == 0).filter(|n| !n.is_empty());
    names.map(|name| String::from_utf8_lossy(name).into_owned())
}

/// The first folder on the way to `name` that is really a link to another one.
fn junction_on(root: &Path, name: &str, seen: &mut BTreeMap<String, bool>) -> Option<String> {
    (name.match_indices('/')).find_map(|(end, _)| {
        let at = &name[..end];
        let away = *seen.entry(at.to_owned()).or_insert_with(|| {
            fs::symlink_metadata(root.join(at)).is_ok_and(|about| about.is_symlink())
        });
        away.then(|| at.to_owned())
    })
}

/// Whether Git can turn the work tree from one commit into another without leaving it.
pub(crate) fn may_become(root: &Path, from: &str, to: &str) -> io::Result<()> {
    let changed = ["diff", "--no-renames", "--name-only", "-z", from, to];
    no_junction(root, listed(&git(root, &[], &changed)?))
}

/// Git follows no link when it changes a work tree, except for a junction on Windows. So nothing is
/// changed there if one of `names` is behind one.
fn no_junction(root: &Path, names: impl IntoIterator<Item = String>) -> io::Result<()> {
    let mut seen = BTreeMap::new();
    let mut names = names.into_iter().filter(|_| cfg!(windows));
    match names.find_map(|name| junction_on(root, &name, &mut seen)) {
        None => Ok(()),
        Some(at) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{at} is a link to another folder, and nothing is changed there; remove it first"
            ),
        )),
    }
}

/// The tree of the work tree as it is now, built in a private index; nothing is pinned.
pub fn current_tree(repo: &Path) -> io::Result<String> {
    let root = toplevel(repo)?;
    let head = head_of(&root);
    tree_of(&root, head.as_deref())
}

/// Changed and untracked files of the work tree, as they would be in a snapshot of it.
pub fn uncommitted(repo: &Path) -> io::Result<Vec<String>> {
    let root = toplevel(repo)?;
    let head =
        head_of(&root).ok_or_else(|| io::Error::other("the repository has no commit yet"))?;
    let tree = tree_of(&root, Some(&head))?;
    let changed = changes(&root, &head, &tree)?;
    Ok(changed.into_iter().map(|change| change.path).collect())
}

/// `commit` with these paths as they are in the work tree now, as a commit kept under
/// `refs/sei/starts/<id>`. The user's own index and files stay as they are.
pub fn with_paths(repo: &Path, commit: &str, paths: &[String], id: &str) -> io::Result<String> {
    let root = toplevel(repo)?;
    let index = ScratchIndex::new(&root)?;
    git(&root, &index.env(), &["read-tree", commit])?;
    no_junction(&root, paths.iter().cloned())?;
    let mut args = vec!["--literal-pathspecs", "add", "-A", "--"];
    args.extend(paths.iter().map(String::as_str));
    git(&root, &index.env(), &args)?;
    let tree = text(git(&root, &index.env(), &["write-tree"])?);
    let message = "changes that were not committed yet";
    let made = git(
        &root,
        &[],
        &["commit-tree", &tree, "-p", commit, "-m", message],
    )?;
    let made = text(made);
    git(
        &root,
        &[],
        &["update-ref", &format!("refs/sei/starts/{id}"), &made],
    )?;
    Ok(made)
}

/// Write `paths` into the checkout `into` as they are in `commit` of `repo`, and remove those that
/// it does not have. Git follows no link on the way, so nothing outside of `into` is touched.
pub fn put_back(repo: &Path, commit: &str, paths: &[String], into: &Path) -> io::Result<()> {
    no_junction(into, paths.iter().cloned())?;
    let index = ScratchIndex::new(repo)?;
    let tree = format!("--work-tree={}", into.to_string_lossy());
    let there: Vec<&String> = (paths.iter())
        .filter(|path| git(repo, &[], &["cat-file", "-e", &format!("{commit}:{path}")]).is_ok())
        .collect();
    let gone: Vec<&String> = paths.iter().filter(|path| !there.contains(path)).collect();
    if !gone.is_empty() {
        // An index that has them, so that Git takes them away.
        git(repo, &index.env(), &["read-tree", "--empty"])?;
        let mut args = vec![&tree, "--literal-pathspecs", "add", "-f", "--"];
        args.extend(gone.iter().map(|path| path.as_str()));
        git(repo, &index.env(), &args)?;
        let mut args = vec![&tree, "--literal-pathspecs", "rm", "-q", "-f", "--"];
        args.extend(gone.iter().map(|path| path.as_str()));
        git(repo, &index.env(), &args)?;
    }
    if !there.is_empty() {
        let mut args = vec![&tree, "--literal-pathspecs", "checkout", "-q", commit, "--"];
        args.extend(there.iter().map(|path| path.as_str()));
        git(repo, &index.env(), &args)?;
    }
    Ok(())
}

/// Git's empty tree, the base of a repository with no commits.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// One path that differs between two snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Change {
    pub path: String,
    /// `added`, `deleted` or `modified`.
    pub status: &'static str,
    /// Line counts; `None` for binary files and plain-directory entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insertions: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
}

/// The paths that differ between two trees or commits, with line counts.
pub fn changes(repo: &Path, from: &str, to: &str) -> io::Result<Vec<Change>> {
    let status = text(git(
        repo,
        &[],
        &["diff", "--no-renames", "--name-status", from, to],
    )?);
    let counts = text(git(
        repo,
        &[],
        &["diff", "--no-renames", "--numstat", from, to],
    )?);
    let mut lines = std::collections::HashMap::new();
    for line in counts.lines() {
        let mut parts = line.splitn(3, '\t');
        if let (Some(i), Some(d), Some(path)) = (parts.next(), parts.next(), parts.next()) {
            lines.insert(path.to_owned(), (i.parse().ok(), d.parse().ok()));
        }
    }
    Ok(status
        .lines()
        .filter_map(|line| {
            let (code, path) = line.split_once('\t')?;
            let (insertions, deletions) = lines.get(path).copied().unwrap_or((None, None));
            Some(Change {
                path: path.to_owned(),
                status: match code {
                    "A" => "added",
                    "D" => "deleted",
                    _ => "modified",
                },
                insertions,
                deletions,
            })
        })
        .collect())
}

/// The same as text, by nothing but Git itself: the repository may name programs of its own for that.
pub fn patch(repo: &Path, from: &str, to: &str) -> io::Result<String> {
    let args = [
        "diff",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        from,
        to,
    ];
    Ok(text(git(repo, &[], &args)?))
}

/// Entries that differ between two plain-directory manifests.
pub fn manifest_changes(from: &Manifest, to: &Manifest) -> Vec<Change> {
    let mut out = Vec::new();
    for (path, entry) in to {
        match from.get(path) {
            None => out.push((path, "added")),
            Some(old) if old != entry => out.push((path, "modified")),
            _ => {}
        }
    }
    out.extend(
        from.keys()
            .filter(|p| !to.contains_key(*p))
            .map(|p| (p, "deleted")),
    );
    out.sort();
    out.into_iter()
        .map(|(path, status)| Change {
            path: path.clone(),
            status,
            insertions: None,
            deletions: None,
        })
        .collect()
}

/// True when the commit is still in the repository.
pub fn present(repo: &Path, commit: &str) -> bool {
    git(
        repo,
        &[],
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
    )
    .is_ok()
}

/// Put `target` back in place over a tree whose state is `current`. Files `target` lacks are
/// deleted, every file it holds is written back, and ignored files, the user's index and
/// `HEAD` stay as they are.
pub fn restore_in_place(target: &GitSnapshot, current: &GitSnapshot) -> io::Result<()> {
    let root = Path::new(&current.repo_path);
    if !present(root, &target.commit) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("snapshot {} is gone", target.commit),
        ));
    }
    // Git itself deletes and writes, so that it happens where the repository is, and through no
    // link that was put in the way.
    may_become(root, &current.commit, &target.commit)?;
    let index = ScratchIndex::new(root)?;
    git(root, &index.env(), &["read-tree", &current.commit])?;
    git(
        root,
        &index.env(),
        &["read-tree", "--reset", "-u", &target.commit],
    )?;
    Ok(())
}

/// Check `target` out into a new detached worktree at `dir`, leaving the original alone.
pub fn restore_isolated(target: &GitSnapshot, dir: &Path) -> io::Result<()> {
    let repo = Path::new(&target.repo_path);
    git(
        repo,
        &[],
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &dir.to_string_lossy(),
            &target.commit,
        ],
    )?;
    Ok(())
}

/// Leave what a snapshot commit holds as uncommitted work on `head`, as it was when it was
/// taken. A worktree that already moved on is left alone.
pub fn uncommit(dir: &Path, commit: &str, head: &str) -> io::Result<()> {
    if head_of(dir).as_deref() == Some(commit) {
        git(dir, &[], &["reset", "-q", "--mixed", head])?;
    }
    Ok(())
}

/// Remove a worktree `restore_isolated` made.
pub fn remove_isolated(repo: &Path, dir: &Path) {
    let _ = git(
        repo,
        &[],
        &["worktree", "remove", "--force", &dir.to_string_lossy()],
    );
}

/// One entry of a plain directory's manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Entry {
    File {
        mode: u32,
        size: u64,
        digest: String,
    },
    Link {
        target: String,
    },
}

pub type Manifest = BTreeMap<String, Entry>;

/// Limits on what a plain-directory snapshot reads.
pub const MAX_ENTRIES: usize = 100_000;
pub const MAX_BYTES: u64 = 1 << 30;

fn refuse(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// True when a link's text, read from `at` inside the root, stays inside the root.
fn stays_inside(at: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth = at.components().count() as i64 - 1;
    for c in target.components() {
        match c {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            _ => {}
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

/// Walk a plain directory. `put` stores a file's bytes and returns their digest. Links that
/// leave the directory, devices, sockets and FIFOs are refused, as are trees over the limits.
pub fn manifest(
    root: &Path,
    mut put: impl FnMut(Vec<u8>) -> io::Result<String>,
) -> io::Result<Manifest> {
    let mut out = Manifest::new();
    let mut bytes = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for entry in fs::read_dir(root.join(&rel))? {
            let entry = entry?;
            let rel = rel.join(entry.file_name());
            let name = rel
                .to_str()
                .ok_or_else(|| refuse(format!("{} is not UTF-8", rel.display())))?
                .replace(std::path::MAIN_SEPARATOR, "/");
            let kind = entry.file_type()?;
            if out.len() >= MAX_ENTRIES {
                return Err(refuse(format!("more than {MAX_ENTRIES} entries")));
            }
            if kind.is_dir() {
                stack.push(rel);
            } else if kind.is_symlink() {
                let target = fs::read_link(root.join(&rel))?;
                if !stays_inside(&rel, &target) {
                    return Err(refuse(format!("{name} links outside the directory")));
                }
                let target = target.to_string_lossy().into_owned();
                out.insert(name, Entry::Link { target });
            } else if kind.is_file() {
                let meta = entry.metadata()?;
                bytes += meta.len();
                if bytes > MAX_BYTES {
                    return Err(refuse(format!("more than {MAX_BYTES} bytes")));
                }
                let digest = put(fs::read(root.join(&rel))?)?;
                out.insert(
                    name,
                    Entry::File {
                        mode: mode(&meta),
                        size: meta.len(),
                        digest,
                    },
                );
            } else {
                return Err(refuse(format!(
                    "{name} is not a regular file, directory or link"
                )));
            }
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777
}

/// Windows has none. This is what most files elsewhere have.
#[cfg(windows)]
fn mode(_: &fs::Metadata) -> u32 {
    0o644
}

/// A digest of the manifest itself, to tell whether a directory still matches it.
pub fn manifest_digest(manifest: &Manifest) -> String {
    use sha2::Digest;
    format!(
        "{:x}",
        sha2::Sha256::digest(serde_json::to_vec(manifest).unwrap_or_default())
    )
}

/// Write `target` into `root`: entries `current` has and `target` lacks are deleted, and every
/// entry of `target` is written. `get` returns a file's bytes by digest.
pub fn write_manifest(
    root: &Path,
    target: &Manifest,
    current: &Manifest,
    mut get: impl FnMut(&str) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    for name in current.keys().filter(|n| !target.contains_key(*n)) {
        match fs::remove_file(root.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    for (name, entry) in target {
        if current.get(name) == Some(entry) {
            continue;
        }
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&path)?,
            Ok(_) => fs::remove_file(&path)?,
            Err(_) => {}
        }
        match entry {
            Entry::Link { target } => sei_os::fs::link(target.as_ref(), &path)?,
            Entry::File { mode, digest, .. } => {
                fs::write(&path, get(digest)?)?;
                #[cfg(unix)]
                fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(*mode))?;
                #[cfg(windows)]
                let _ = mode;
            }
        }
    }
    Ok(())
}
