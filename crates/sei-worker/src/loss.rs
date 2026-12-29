//! What deleting a checkout would lose. Ported from git-cow's cleanup checks, and a
//! `--not --remotes` test for commits nobody else holds.
use crate::checkout::git;
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Loss {
    pub path: String,
    /// Changed, staged, untracked, assume-unchanged and skip-worktree files, and what Git is in
    /// the middle of.
    pub uncommitted: Vec<String>,
    /// Commits only this checkout's branch holds: on no remote, tag or other branch.
    pub unpushed: Vec<String>,
    /// Git could not answer, so nothing here is known to be safe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<String>,
}

impl Loss {
    pub fn is_empty(&self) -> bool {
        self.uncommitted.is_empty() && self.unpushed.is_empty() && self.unreadable.is_none()
    }
}

impl std::fmt::Display for Loss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:", self.path)?;
        for file in &self.uncommitted {
            write!(f, "\n  not committed: {file}")?;
        }
        for commit in &self.unpushed {
            write!(f, "\n  only here: {commit}")?;
        }
        match &self.unreadable {
            Some(why) => write!(f, "\n  Git could not tell what is in it: {why}"),
            None => Ok(()),
        }
    }
}

const LIMIT: usize = 50;

/// Inspect `wt`, whose own branch is `branch` and which is deleted with everything in `root`.
pub fn inspect(root: &Path, wt: &Path, branch: &str) -> Loss {
    let mut loss = Loss {
        path: wt.to_string_lossy().into_owned(),
        ..Loss::default()
    };
    if let Err(e) =
        fill(&mut loss, wt, Some(branch)).and_then(|()| inner(&mut loss, root, wt, branch))
    {
        loss.unreadable = Some(e.to_string());
    }
    loss
}

/// Add what the other worktrees of its repository in `root` hold. `git status` says nothing of one
/// in an ignored directory.
// shortcut: a separate clone in an ignored directory is not seen, like any other ignored file.
fn inner(loss: &mut Loss, root: &Path, wt: &Path, branch: &str) -> std::io::Result<()> {
    let (root, wt) = (sei_os::fs::full(root)?, sei_os::fs::full(wt)?);
    let list = git(&wt, &["worktree", "list", "--porcelain"])?;
    let paths = list.lines().filter_map(|l| l.strip_prefix("worktree "));
    // One that is listed and gone has nothing left to lose.
    let found: Vec<PathBuf> = paths
        .filter_map(|path| sei_os::fs::full(Path::new(path)).ok())
        .filter(|at| *at != wt && at.starts_with(&root))
        .collect();
    for at in found {
        add(loss, &at, Some(branch), at.strip_prefix(&wt).unwrap_or(&at))?;
    }
    loss.uncommitted.truncate(LIMIT);
    loss.unpushed.truncate(LIMIT);
    Ok(())
}

/// Add what the checkout `at` holds, its files under `name`.
fn add(loss: &mut Loss, at: &Path, branch: Option<&str>, name: &Path) -> std::io::Result<()> {
    let mut held = Loss::default();
    fill(&mut held, at, branch)?;
    let files = held.uncommitted.iter();
    let files = files.map(|file| {
        let file = name.join(file).to_string_lossy().into_owned();
        match name.is_relative() {
            true => file.replace(std::path::MAIN_SEPARATOR, "/"),
            false => file,
        }
    });
    loss.uncommitted.extend(files);
    for commit in held.unpushed {
        if !loss.unpushed.contains(&commit) {
            loss.unpushed.push(commit);
        }
    }
    Ok(())
}

/// Changed, staged and untracked paths in `wt`, as `git status` reports them.
pub fn uncommitted(wt: &Path) -> std::io::Result<Vec<String>> {
    // Version 2 starts every line with its kind, so trimmed output keeps each path intact.
    let mut paths = Vec::new();
    let status = git(
        wt,
        &[
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    for line in status.lines() {
        let fields = match line.as_bytes().first() {
            Some(b'1') => 9,
            Some(b'2') => 10,
            Some(b'u') => 11,
            _ => 2,
        };
        paths.push(line.splitn(fields, ' ').last().unwrap_or(line).to_owned());
    }
    Ok(paths)
}

/// What Git keeps of a command it is in the middle of. A rebase also holds the changes it put aside.
const UNFINISHED: [&str; 6] = [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];

const LOG: [&str; 4] = ["log", "--max-count=50", "--format=%h %s", "HEAD"];
/// After `LOG`: what a repository holds that no server has.
const WHOLE: [&str; 4] = ["--exclude=refs/sei/*", "--all", "--not", "--remotes"];

/// The repositories of submodules under `at`, a `modules` directory of Git. They stay there when
/// the submodule is not checked out any more, and go with the checkout.
fn modules(at: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(at) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        // A name can have slashes in it, so a directory need not be a repository.
        if path.join("HEAD").try_exists()? || path.join("objects").try_exists()? {
            modules(&path.join("modules"), found)?;
            found.push(path);
        } else {
            modules(&path, found)?;
        }
    }
    Ok(())
}

/// Without a `branch`, the whole repository of `wt` goes with it.
fn fill(loss: &mut Loss, wt: &Path, branch: Option<&str>) -> std::io::Result<()> {
    loss.uncommitted = uncommitted(wt)?;
    // `ls-files -v` marks assume-unchanged with a lower-case tag and skip-worktree with `S`.
    for line in git(wt, &["ls-files", "-v"])?.lines() {
        if let Some((tag, file)) = line.split_once(' ')
            && (tag == "S" || tag.chars().all(|c| c.is_ascii_lowercase()))
        {
            loss.uncommitted.push(file.to_owned());
        }
    }
    for name in UNFINISHED {
        if wt
            .join(git(wt, &["rev-parse", "--git-path", name])?)
            .exists()
        {
            loss.uncommitted.push(format!("{name} (not finished)"));
        }
    }
    let mut args = LOG.map(str::to_owned).to_vec();
    match branch {
        Some(branch) if crate::sandbox::Sandbox::of(wt)?.is_none() => {
            // The branch goes too, and `HEAD` need not be on it.
            let own = format!("refs/heads/{branch}");
            let heads = git(wt, &["for-each-ref", "--format=%(refname)", "refs/heads"])?;
            let (own, others): (Vec<&str>, Vec<&str>) = heads.lines().partition(|r| *r == own);
            args.extend(own.into_iter().map(str::to_owned));
            args.extend(["--not", "--remotes", "--tags"].map(str::to_owned));
            // Every name after `--not` is excluded: commits that no other ref holds.
            args.extend(others.into_iter().map(str::to_owned));
        }
        _ => args.extend(WHOLE.map(str::to_owned)),
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut commits = git(wt, &args)?;
    let mut kept = Vec::new();
    let own = git(wt, &["rev-parse", "--absolute-git-dir"])?;
    modules(&Path::new(&own).join("modules"), &mut kept)?;
    for repo in &kept {
        // Its settings name a directory for its files that can be gone.
        let repo = repo.to_str().ok_or_else(|| {
            std::io::Error::other("cannot inspect a submodule with a non-UTF-8 Git directory")
        })?;
        let mut args = vec!["--git-dir", repo, "--work-tree", repo];
        args.extend(LOG.iter().chain(&WHOLE));
        commits.push('\n');
        commits.push_str(&git(wt, &args)?);
    }
    for commit in commits.lines().filter(|c| !c.is_empty()) {
        if !loss.unpushed.iter().any(|known| known == commit) {
            loss.unpushed.push(commit.to_owned());
        }
    }
    // `git status` calls a submodule clean whatever it is in the middle of.
    for entry in git(wt, &["ls-files", "--stage", "-z"])?.split('\0') {
        if let Some((mode, name)) = entry.split_once('\t')
            && mode.starts_with("160000 ")
            && wt.join(name).join(".git").exists()
        {
            add(loss, &wt.join(name), None, Path::new(name))?;
        }
    }
    loss.uncommitted.truncate(LIMIT);
    loss.unpushed.truncate(LIMIT);
    Ok(())
}
