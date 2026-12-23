//! What deleting a checkout would lose. Ported from git-cow's cleanup checks, and a
//! `--not --remotes` test for commits nobody else holds.
use crate::checkout::git;
use serde::Serialize;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Loss {
    pub path: String,
    /// Changed, staged, untracked, assume-unchanged and skip-worktree files.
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

/// Inspect `wt`, whose own branch is `branch`.
pub fn inspect(wt: &Path, branch: &str) -> Loss {
    let mut loss = Loss {
        path: wt.to_string_lossy().into_owned(),
        ..Loss::default()
    };
    if let Err(e) = fill(&mut loss, wt, branch) {
        loss.unreadable = Some(e.to_string());
    }
    loss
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

fn fill(loss: &mut Loss, wt: &Path, branch: &str) -> std::io::Result<()> {
    loss.uncommitted = uncommitted(wt)?;
    // `ls-files -v` marks assume-unchanged with a lower-case tag and skip-worktree with `S`.
    for line in git(wt, &["ls-files", "-v"])?.lines() {
        if let Some((tag, file)) = line.split_once(' ')
            && (tag == "S" || tag.chars().all(|c| c.is_ascii_lowercase()))
        {
            loss.uncommitted.push(file.to_owned());
        }
    }
    if crate::sandbox::Sandbox::of(wt)?.is_some() {
        // Its whole repository goes with it, not only this branch.
        let args = [
            "log",
            "--max-count=50",
            "--format=%h %s",
            "--exclude=refs/sei/*",
            "--all",
            "HEAD",
            "--not",
            "--remotes",
        ];
        let unpushed = git(wt, &args)?;
        loss.unpushed.extend(unpushed.lines().map(str::to_owned));
        loss.uncommitted.truncate(LIMIT);
        return Ok(());
    }
    let others: Vec<String> = git(wt, &["for-each-ref", "--format=%(refname)", "refs/heads"])?
        .lines()
        .filter(|r| *r != format!("refs/heads/{branch}"))
        .map(str::to_owned)
        .collect();
    let mut args = vec![
        "log".to_owned(),
        format!("--max-count={LIMIT}"),
        "--format=%h %s".to_owned(),
        "HEAD".to_owned(),
        "--not".to_owned(),
        "--remotes".to_owned(),
        "--tags".to_owned(),
    ];
    // Every name after `--not` is excluded: this branch's commits that no other ref holds.
    args.extend(others);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    loss.unpushed
        .extend(git(wt, &args)?.lines().map(str::to_owned));
    loss.uncommitted.truncate(LIMIT);
    Ok(())
}
