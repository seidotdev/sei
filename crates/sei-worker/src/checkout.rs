//! Managed checkouts. A new worktree is cloned from a per-source template with `git-cow` when
//! the volume supports copy-on-write, and made with plain `git worktree add` otherwise.
use serde::Serialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// How a worktree came to exist.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum Created {
    /// Cloned from the template, warmed with the source's ignored build directories.
    Cloned,
    /// Plain `git worktree add`; `reason` says why cloning did not run.
    Plain { reason: String },
    /// An earlier attempt with the same key had already made it.
    Adopted,
    /// In a sandbox, with a repository of its own.
    Sandbox,
}

/// `git -C dir args`, trimmed stdout.
pub fn git(dir: &Path, args: &[&str]) -> std::io::Result<String> {
    let out = crate::process::git(dir)?.args(args).output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn refuse(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

/// The `git worktree list` entry for `wt`, as `(path, branch)`.
fn listed(repo: &Path, wt: &Path) -> Option<String> {
    let wt = sei_os::fs::full(wt).ok()?;
    let list = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let mut current: Option<PathBuf> = None;
    for line in list.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = sei_os::fs::full(Path::new(path)).ok();
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/")
            && current.as_deref() == Some(wt.as_path())
        {
            return Some(branch.to_owned());
        }
    }
    None
}

/// Whether `wt` is a worktree of `repo` on `branch`, at its real path, under `managed_root`.
/// Anything Sei cannot prove it made is left on disk.
pub fn owned(repo: &Path, wt: &Path, branch: &str, managed_root: &Path) -> bool {
    let (Ok(real), Ok(root)) = (sei_os::fs::full(wt), sei_os::fs::full(managed_root)) else {
        return false;
    };
    let unlinked = fs::symlink_metadata(wt).is_ok_and(|m| !m.is_symlink());
    unlinked && real.starts_with(root) && listed(repo, wt).as_deref() == Some(branch)
}

/// Create `wt` on a new `branch` from `base`. `wt`'s parent holds nothing else, so tools that
/// look upward for instructions never find a sibling's or the source repository's.
pub fn create_worktree(
    repo: &Path,
    template: &Path,
    wt: &Path,
    branch: &str,
    base: &str,
) -> io::Result<Created> {
    let repo_root = sei_os::fs::full(repo)?;
    let parent = wt
        .parent()
        .ok_or_else(|| refuse("a worktree needs its own parent directory".into()))?;
    fs::create_dir_all(parent)?;
    if sei_os::fs::full(parent)?.starts_with(&repo_root) {
        return Err(refuse(format!(
            "{} is inside the source repository",
            wt.display()
        )));
    }
    if listed(repo, wt).as_deref() == Some(branch) {
        return Ok(Created::Adopted);
    }
    let commit = git(
        repo,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let bare = git(repo, &["rev-parse", "--is-bare-repository"])? == "true";
    let created = if bare {
        // A bare repository has no working directory to warm from.
        git(
            repo,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                &wt.to_string_lossy(),
                &commit,
            ],
        )?;
        Created::Plain {
            reason: "bare repository".into(),
        }
    } else {
        match git_cow::add_or_plain(
            repo,
            template,
            &commit,
            wt,
            Some(branch),
            Some(&commit),
            &git_cow::Options::default(),
        )? {
            git_cow::Added::Cloned => Created::Cloned,
            git_cow::Added::Plain(why) => Created::Plain {
                reason: why.to_string(),
            },
        }
    };
    if cfg!(target_os = "macos") {
        // Outside the worktree, so it never shows as an untracked file.
        fs::write(parent.join(".metadata_never_index"), b"")?;
    }
    Ok(created)
}

/// Remove a worktree this call or an earlier one created, with its branch and directory.
pub fn remove_worktree(repo: &Path, wt: &Path, branch: &str) -> io::Result<()> {
    if listed(repo, wt).is_some() {
        git(
            repo,
            &["worktree", "remove", "--force", &wt.to_string_lossy()],
        )?;
    }
    if git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
    {
        git(repo, &["branch", "-D", branch])?;
    }
    match fs::remove_dir_all(wt) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if let Some(parent) = wt.parent() {
        let _ = fs::remove_file(parent.join(".metadata_never_index"));
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    pub name: String,
    pub repo_path: String,
    pub worktree_path: String,
    pub branch: String,
}

/// One worktree per repository under `root`. If any fails, the ones made so far are removed in
/// reverse order and `root` goes too, so a failed attempt leaves nothing behind.
pub fn create_task_folder(
    root: &Path,
    repos: &[(String, PathBuf, PathBuf)],
    branch: &str,
    base: &str,
) -> io::Result<Vec<(Member, Created)>> {
    let fresh = !root.exists();
    fs::create_dir_all(root)?;
    let mut made: Vec<(Member, Created)> = Vec::new();
    let mut failure = None;
    for (name, repo, template) in repos {
        // Each member sits in its own directory, isolated like a single worktree.
        let wt = root.join(name).join(name);
        match create_worktree(repo, template, &wt, branch, base) {
            Ok(created) => made.push((
                Member {
                    name: name.clone(),
                    repo_path: repo.to_string_lossy().into_owned(),
                    worktree_path: wt.to_string_lossy().into_owned(),
                    branch: branch.to_owned(),
                },
                created,
            )),
            Err(e) => {
                failure = Some(io::Error::new(e.kind(), format!("{name}: {e}")));
                break;
            }
        }
    }
    let Some(e) = failure else {
        return Ok(made);
    };
    for (member, _) in made.iter().rev() {
        let _ = remove_worktree(
            Path::new(&member.repo_path),
            Path::new(&member.worktree_path),
            &member.branch,
        );
    }
    if fresh {
        let _ = fs::remove_dir_all(root);
    }
    Err(e)
}

/// What happened to one `sharedPaths` or `copyInclude` entry in a new worktree.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Linked {
    pub path: String,
    /// `shared` (a link to the source), `copied` (a private copy), or `skipped`.
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Limits on what one worktree copies from `copyInclude`, measured before copying.
pub const COPY_MAX_BYTES: u64 = 2 << 30;
pub const COPY_MAX_ENTRIES: u64 = 50_000;

fn skipped(path: &str, reason: impl Into<String>) -> Linked {
    Linked {
        path: path.to_owned(),
        action: "skipped",
        reason: Some(reason.into()),
    }
}

/// The entries and bytes under `path`, without following links.
fn measure(path: &Path) -> io::Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok((1, if meta.is_file() { meta.len() } else { 0 }));
    }
    let (mut entries, mut bytes) = (1, 0);
    for entry in fs::read_dir(path)? {
        let (e, b) = measure(&entry?.path())?;
        entries += e;
        bytes += b;
    }
    Ok((entries, bytes))
}

/// Copy without following links below the top: nested links stay links.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_dir() {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        fs::set_permissions(to, meta.permissions())
    } else if meta.file_type().is_symlink() {
        sei_os::fs::link(&fs::read_link(from)?, to)
    } else if meta.is_file() {
        // On APFS this is a clone and takes no extra space.
        fs::copy(from, to).map(|_| ())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a file, directory or link",
        ))
    }
}

/// Link `shared` and copy `include` from the source checkout into a new worktree:
/// only existing, gitignored entries that stay inside the source, never over an
/// existing destination, sharing first. Paths come from the approved configuration.
pub fn link_paths(
    source: &Path,
    wt: &Path,
    shared: &[String],
    include: &[String],
) -> io::Result<Vec<Linked>> {
    if crate::sandbox::Sandbox::of(wt)?.is_some() {
        // These are often the files with keys in them.
        let all = shared.iter().chain(include);
        return Ok(all
            .map(|path| skipped(path, "a sandbox gets no files that Git ignores"))
            .collect());
    }
    let root = sei_os::fs::full(source)?;
    let mut out = Vec::new();
    let (mut entries, mut bytes) = (0u64, 0u64);
    let jobs = shared
        .iter()
        .map(|p| (p, true))
        .chain(include.iter().map(|p| (p, false)));
    for (path, share) in jobs {
        if path
            .split('/')
            .any(|p| matches!(p, "" | "." | ".." | ".git"))
            || Path::new(path).is_absolute()
        {
            out.push(skipped(path, "not a plain relative path"));
            continue;
        }
        let from = root.join(path);
        let to = wt.join(path);
        if fs::symlink_metadata(&to).is_ok() {
            out.push(skipped(path, "already in the worktree"));
            continue;
        }
        let Ok(real) = sei_os::fs::full(&from) else {
            out.push(skipped(path, "missing in the source checkout"));
            continue;
        };
        if !real.starts_with(&root) {
            out.push(skipped(path, "resolves outside the source checkout"));
            continue;
        }
        let ignored = crate::process::git(&root)?
            .args(["check-ignore", "-q", "--", path])
            .status()?
            .success();
        if !ignored {
            out.push(skipped(
                path,
                "not ignored by Git, so the checkout already has it",
            ));
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        if share {
            match sei_os::fs::link(&real, &to) {
                Ok(()) => out.push(Linked {
                    path: path.clone(),
                    action: "shared",
                    reason: None,
                }),
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                    out.push(skipped(
                        path,
                        "Windows has no links that every user may make",
                    ));
                }
                Err(e) => return Err(e),
            }
            continue;
        }
        let (e, b) = measure(&real)?;
        if entries + e > COPY_MAX_ENTRIES || bytes + b > COPY_MAX_BYTES {
            out.push(skipped(
                path,
                "over the copy budget of 50,000 entries and 2 GiB",
            ));
            continue;
        }
        entries += e;
        bytes += b;
        if let Err(e) = copy_tree(&real, &to) {
            let _ = fs::remove_dir_all(&to).or_else(|_| fs::remove_file(&to));
            // And the folders that were made for it, as long as they are empty.
            let made = to.ancestors().skip(1).take_while(|dir| *dir != wt);
            let _ = made.map(fs::remove_dir).find(Result::is_err);
            out.push(skipped(path, e.to_string()));
            continue;
        }
        out.push(Linked {
            path: path.clone(),
            action: "copied",
            reason: None,
        });
    }
    Ok(out)
}
