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
}

/// `git -C dir args`, trimmed stdout. Ported from `git_cow::git`, but with only the base
/// environment: no credentials, and no `GIT_DIR`-style variables to redirect it.
pub fn git(dir: &Path, args: &[&str]) -> std::io::Result<String> {
    let out = std::process::Command::new("git")
        .env_clear()
        .envs(crate::process::base_env())
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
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
    let wt = wt.canonicalize().ok()?;
    let list = git(repo, &["worktree", "list", "--porcelain"]).ok()?;
    let mut current: Option<PathBuf> = None;
    for line in list.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Path::new(path).canonicalize().ok();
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
    let (Ok(real), Ok(root)) = (wt.canonicalize(), managed_root.canonicalize()) else {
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
    let repo_root = repo.canonicalize()?;
    let parent = wt
        .parent()
        .ok_or_else(|| refuse("a worktree needs its own parent directory".into()))?;
    fs::create_dir_all(parent)?;
    if parent.canonicalize()?.starts_with(&repo_root) {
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
/// reverse order and `root` goes too, so a failed attempt leaves nothing behind. Ported from
/// Orca's task-folder materializer.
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
