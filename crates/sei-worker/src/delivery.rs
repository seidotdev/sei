//! Lines: what verified work is put together on, one for each branch that work is meant for. They
//! live in a repository that only Sei writes to, outside of every checkout and sandbox. The user's
//! own branches, index and files are only ever changed by [`apply`], when the user says so.
use crate::process;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

/// In the user's repository too, so that a line can be looked at and merged by hand.
const LINES: &str = "refs/sei/integration";
/// The work of a Task as one of its runs left it. Never changed once it is there.
const WORK: &str = "refs/sei/candidates";
/// Work together with what is on a line, as long as a delivery needs it: `<delivery>/<snapshot>`.
const JOINED: &str = "refs/sei/joined";
const NONE: &str = "0000000000000000000000000000000000000000";

fn refuse(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// `git -C dir args`, with its exit code if it is one of `codes`.
fn asked(dir: &Path, args: &[&str], codes: &[i32]) -> io::Result<(i32, String)> {
    let out = process::git(dir)?
        // Nothing that the repository or the user has set up may run while Sei does this.
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .output()?;
    let code = out.status.code().unwrap_or(-1);
    if code != 0 && !codes.contains(&code) {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(io::Error::other(format!(
            "git {}: {}",
            args.first().unwrap_or(&""),
            said.trim()
        )));
    }
    Ok((code, String::from_utf8_lossy(&out.stdout).trim().to_owned()))
}

fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    asked(dir, args, &[]).map(|(_, said)| said)
}

/// The commit that `name` stands for.
pub fn commit_at(dir: &Path, name: &str) -> io::Result<Option<String>> {
    let name = format!("{name}^{{commit}}");
    let (code, at) = asked(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &name,
        ],
        &[1, 128],
    )?;
    Ok(Some(at).filter(|at| code == 0 && !at.is_empty()))
}

pub fn tree_of(dir: &Path, commit: &str) -> io::Result<String> {
    git(
        dir,
        &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
    )
}

fn holds(dir: &Path, commit: &str, earlier: &str) -> io::Result<bool> {
    asked(dir, &["merge-base", "--is-ancestor", earlier, commit], &[1]).map(|(code, _)| code == 0)
}

/// The branch that the checkout at `root` is on.
pub fn branch(root: &Path) -> io::Result<Option<String>> {
    let (code, name) = asked(root, &["symbolic-ref", "--quiet", "--short", "HEAD"], &[1])?;
    Ok((code == 0).then_some(name))
}

/// The files that clash between `branch` and `base` as they are now where `repo` was cloned from,
/// with the commits that both have there. `dir` is a repository of Sei's own for that: neither the
/// user's one nor a checkout sees anything of it.
pub fn clashes(
    dir: &Path,
    repo: &Path,
    branch: &str,
    base: &str,
) -> io::Result<(String, String, Vec<String>)> {
    if !dir.join("HEAD").exists() {
        sei_os::fs::home(dir)?;
        git(dir, &["init", "-q", "--bare", "--template="])?;
    }
    // What the user's repository has is not fetched once more.
    let objects = git(
        repo,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    fs::write(dir.join("objects/info/alternates"), format!("{objects}\n"))?;
    let from = git(repo, &["remote", "get-url", "origin"])?;
    let mut fetch = process::git(dir)?;
    // The address can hold a credential, which nobody else is to see in the list of processes.
    fetch
        .envs([
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "remote.origin.url"),
            ("GIT_CONFIG_VALUE_0", &from),
            // Nobody is there to answer.
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GCM_INTERACTIVE", "never"),
            ("SSH_ASKPASS_REQUIRE", "never"),
        ])
        .envs(std::env::var_os("SSH_AUTH_SOCK").map(|agent| ("SSH_AUTH_SOCK", agent)))
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "fetch.fsckObjects=true",
        ])
        .args(["-c", "http.lowSpeedLimit=1", "-c", "http.lowSpeedTime=30"])
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "origin",
        ])
        .arg(format!("+refs/heads/{branch}:refs/sei/head"))
        .arg(format!("+refs/heads/{base}:refs/sei/base"))
        .stdin(Stdio::null());
    let done = fetch.output()?;
    if !done.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&done.stderr).trim().to_owned(),
        ));
    }
    let gone = || io::Error::other("the branch is not there any more");
    let head = commit_at(dir, "refs/sei/head")?.ok_or_else(gone)?;
    let onto = commit_at(dir, "refs/sei/base")?.ok_or_else(gone)?;
    let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages"];
    let (code, said) = asked(dir, &[&args[..], &[&head, &onto]].concat(), &[1])?;
    let files = said.lines().skip(1).filter(|_| code == 1);
    let files = files.map(str::to_owned).collect();
    Ok((head, onto, files))
}

/// What became of two pieces of work that were put together.
pub enum Together {
    Commit(String),
    /// These files changed in both.
    Clash(Vec<String>),
}

pub struct Lines {
    dir: PathBuf,
}

impl Lines {
    /// The lines of one project, kept in `dir`.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        if !dir.join("HEAD").exists() {
            sei_os::fs::home(&dir)?;
            git(&dir, &["init", "-q", "--bare", "--template="])?;
            // Nothing that only a receipt names may be cleaned up, or lost with the power.
            git(&dir, &["config", "gc.auto", "0"])?;
            git(&dir, &["config", "core.fsync", "all"])?;
        }
        Ok(Self { dir })
    }

    /// Bring in what `spec` names in the repository or bundle at `from`.
    fn fetch(&self, from: &Path, spec: &str) -> io::Result<()> {
        let from = from.to_string_lossy();
        let args = ["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"];
        let checked = ["-c", "fetch.fsckObjects=true"];
        // Of a snapshot, only the commit is known.
        let any = "--upload-pack=git -c uploadpack.allowAnySHA1InWant=true upload-pack";
        git(
            &self.dir,
            &[&checked[..], &args, &[any, &from, spec]].concat(),
        )
        .map(drop)
    }

    /// Keep the work that the snapshot `commit` of the checkout `at` holds, under `key`, as a
    /// commit of its own: the last one that was made there if nothing was left uncommitted, else
    /// one more with `title`. What is kept already stays as it is.
    pub fn keep(
        &self,
        at: &Path,
        project: &Path,
        (key, commit): (&str, &str),
        title: &str,
    ) -> io::Result<String> {
        let name = format!("{WORK}/{key}");
        if let Some(kept) = commit_at(&self.dir, &name)? {
            return Ok(kept);
        }
        // A worktree shares what it keeps with its repository, which has it even without the folder.
        self.bring(if at.exists() { at } else { project }, commit)?;
        let parents = git(&self.dir, &["log", "-1", "--format=%P", commit])?;
        let Some(head) = parents.split_whitespace().next() else {
            return Err(refuse("the repository had no commit yet to build on"));
        };
        let tree = tree_of(&self.dir, commit)?;
        let work = match tree == tree_of(&self.dir, head)? {
            true => head.to_owned(),
            false => self.commit(project, &tree, &[head], title)?,
        };
        git(&self.dir, &["update-ref", &name, &work, NONE])?;
        Ok(work)
    }

    /// The objects of `commit`. A sandbox writes them out from inside, because the settings of a
    /// repository in one are not to be trusted.
    fn bring(&self, at: &Path, commit: &str) -> io::Result<()> {
        if commit_at(&self.dir, commit)?.is_some() {
            return Ok(());
        }
        if crate::sandbox::Sandbox::of(at)?.is_none() {
            return self.fetch(at, commit);
        }
        let pack = self
            .dir
            .join(format!("incoming-{}.pack", ulid::Ulid::generate()));
        let done = (|| {
            let mut packing = process::git(at)?
                .args(["pack-objects", "--quiet", "--revs", "--stdout"])
                .stdin(Stdio::piped())
                .stdout(fs::File::create(&pack)?)
                .stderr(Stdio::null())
                .spawn()?;
            let wants = packing
                .stdin
                .take()
                .map(|mut to| to.write_all(format!("{commit}\n").as_bytes()));
            let packed = packing.wait()?;
            wants.transpose()?;
            if !packed.success() {
                return Err(io::Error::other(
                    "the work could not be read out of the sandbox",
                ));
            }
            let taken = process::git(&self.dir)?
                .args(["index-pack", "--stdin", "--strict"])
                .stdin(fs::File::open(&pack)?)
                .output()?;
            match taken.status.success() && commit_at(&self.dir, commit)?.is_some() {
                true => Ok(()),
                false => Err(io::Error::other(format!(
                    "the work from the sandbox is not whole: {}",
                    String::from_utf8_lossy(&taken.stderr).trim()
                ))),
            }
        })();
        let _ = fs::remove_file(&pack);
        done
    }

    /// In the name of whoever commits in the project.
    fn commit(
        &self,
        project: &Path,
        tree: &str,
        parents: &[&str],
        message: &str,
    ) -> io::Result<String> {
        let who = |name: &str, or: &str| {
            let is = git(project, &["config", name])
                .ok()
                .filter(|is| !is.is_empty());
            format!("{name}={}", is.unwrap_or_else(|| or.to_owned()))
        };
        let (name, email) = (
            who("user.name", "Sei"),
            who("user.email", "sei@sei.invalid"),
        );
        let mut args = vec![
            "-c",
            &name,
            "-c",
            &email,
            "commit-tree",
            tree,
            "-m",
            message,
        ];
        args.extend(parents.iter().flat_map(|parent| ["-p", parent]));
        git(&self.dir, &args)
    }

    pub fn at(&self, line: &str) -> io::Result<Option<String>> {
        commit_at(&self.dir, &format!("{LINES}/{line}"))
    }

    /// Where the next work goes on top of: the line, or the user's branch where that is further.
    pub fn base(&self, project: &Path, line: &str) -> io::Result<String> {
        git(
            project,
            &["check-ref-format", &format!("refs/heads/{line}")],
        )
        .map_err(|_| refuse(format!("{line} is no name of a branch")))?;
        let theirs = commit_at(project, &format!("refs/heads/{line}"))?;
        if let Some(theirs) = &theirs {
            self.bring(project, theirs)?;
        }
        match (self.at(line)?, theirs) {
            (None, None) => Err(refuse(format!("the project has no branch {line}"))),
            (Some(ours), None) => Ok(ours),
            (None, Some(theirs)) => Ok(theirs),
            (Some(ours), Some(theirs)) if holds(&self.dir, &ours, &theirs)? => Ok(ours),
            (Some(ours), Some(theirs)) if holds(&self.dir, &theirs, &ours)? => Ok(theirs),
            _ => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{line} and what was delivered to it went different ways; merge the one into \
                     the other in your checkout first: git merge {LINES}/{line}"
                ),
            )),
        }
    }

    /// Other Tasks whose work is in `work` and not in `base`: it would get there unasked.
    pub fn others(&self, base: &str, work: &str, task: &str) -> io::Result<Vec<String>> {
        let kept = git(
            &self.dir,
            &[
                "for-each-ref",
                "--format=%(refname:lstrip=3)",
                "--merged",
                work,
                "--no-merged",
                base,
                WORK,
            ],
        )?;
        let mut others: Vec<String> = kept
            .lines()
            .filter_map(|name| name.split_once('/'))
            .filter(|(of, _)| *of != task)
            .map(|(of, _)| of.to_owned())
            .collect();
        others.dedup();
        Ok(others)
    }

    /// `work` on top of `base`, as one commit.
    pub fn join(
        &self,
        project: &Path,
        base: &str,
        work: &str,
        title: &str,
    ) -> io::Result<Together> {
        if holds(&self.dir, work, base)? {
            return Ok(Together::Commit(work.to_owned()));
        }
        if holds(&self.dir, base, work)? {
            return Ok(Together::Commit(base.to_owned()));
        }
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            base,
            work,
        ];
        let (code, said) = asked(&self.dir, &args, &[1])?;
        let mut lines = said.lines();
        let tree = lines.next().unwrap_or_default();
        if code == 1 {
            return Ok(Together::Clash(lines.map(str::to_owned).collect()));
        }
        self.commit(project, tree, &[base, work], title)
            .map(Together::Commit)
    }

    /// Keep `commit` here until what this returns is dropped.
    pub fn hold(&self, commit: &str, key: &str) -> io::Result<Lent> {
        let name = format!("{JOINED}/{key}");
        git(&self.dir, &["update-ref", &name, commit])?;
        Ok(Lent {
            project: self.dir.clone(),
            name,
        })
    }

    pub fn tree(&self, commit: &str) -> io::Result<String> {
        tree_of(&self.dir, commit)
    }

    /// Move the line from exactly `old` to `new`, or leave it.
    pub fn advance(&self, line: &str, old: Option<&str>, new: &str) -> io::Result<()> {
        let name = format!("{LINES}/{line}");
        // Never through a link to another name.
        let args = ["update-ref", "--no-deref", &name, new, old.unwrap_or(NONE)];
        git(&self.dir, &args).map(drop)
    }

    /// Whether somebody is writing the line right now, or died while doing so.
    pub fn busy(&self, line: &str) -> bool {
        self.dir.join(format!("{LINES}/{line}.lock")).exists()
    }

    /// Nobody writes the line any more, whatever is left of that.
    pub fn unlock(&self, line: &str) -> io::Result<()> {
        match fs::remove_file(self.dir.join(format!("{LINES}/{line}.lock"))) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn files(&self, from: &str, to: &str) -> io::Result<Vec<crate::checkpoint::Change>> {
        crate::checkpoint::changes(&self.dir, from, to)
    }

    /// Have `commit` in the user's repository under a name of Sei's own, which no branch follows.
    fn show(&self, project: &Path, commit: &str, name: &str) -> io::Result<()> {
        let from = self.dir.to_string_lossy();
        let any = "--upload-pack=git -c uploadpack.allowAnySHA1InWant=true upload-pack";
        let spec = format!("+{commit}:{name}");
        let args = [
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            any,
            &from,
            &spec,
        ];
        git(project, &args).map(drop)
    }

    pub fn show_line(&self, project: &Path, line: &str) -> io::Result<()> {
        match self.at(line)? {
            Some(at) => self.show(project, &at, &format!("{LINES}/{line}")),
            None => Ok(()),
        }
    }

    /// Have the work kept under `key` where a new checkout of the project can start from it.
    pub fn show_work(&self, project: &Path, key: &str) -> io::Result<String> {
        let name = format!("{WORK}/{key}");
        let at = commit_at(&self.dir, &name)?.ok_or_else(|| refuse("that work is not kept"))?;
        self.show(project, &at, &name)?;
        Ok(at)
    }

    /// Have `commit` there until what this returns is dropped.
    pub fn lend(&self, project: &Path, commit: &str) -> io::Result<Lent> {
        let name = format!("refs/sei/checks/{}", ulid::Ulid::generate());
        self.show(project, commit, &name)?;
        Ok(Lent {
            project: project.to_owned(),
            name,
        })
    }
}

/// A commit that is only there for a while.
pub struct Lent {
    project: PathBuf,
    name: String,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let _ = git(&self.project, &["update-ref", "-d", &self.name]);
    }
}

/// Let go of the work of a snapshot that was erased, in the repository at `dir`. What was
/// delivered of it is a part of the line by now and stays.
pub fn forget(dir: &Path, snapshot: &str) -> io::Result<()> {
    if !dir.exists() || git(dir, &["rev-parse", "--git-dir"]).is_err() {
        return Ok(());
    }
    let all = git(dir, &["for-each-ref", "--format=%(refname)", WORK, JOINED])?;
    for name in all
        .lines()
        .filter(|name| name.ends_with(&format!("/{snapshot}")))
    {
        git(dir, &["update-ref", "-d", name])?;
    }
    Ok(())
}

/// Remove from the repository at `dir` what no line and no kept work needs any more. Nobody may
/// use it meanwhile: what a delivery just made has no name yet.
pub fn prune(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    git(dir, &["repack", "-a", "-d", "-q"])?;
    git(dir, &["prune", "--expire=now"]).map(drop)
}

/// What `apply` would change in the branch `line` of the user's repository.
#[derive(Debug, serde::Serialize)]
pub struct Waiting {
    /// `None` if nothing was delivered yet.
    pub commit: Option<String>,
    pub applied: bool,
    pub commits: Vec<String>,
    pub files: Vec<crate::checkpoint::Change>,
}

pub fn waiting(project: &Path, line: &str) -> io::Result<Waiting> {
    let commit = commit_at(project, &format!("{LINES}/{line}"))?;
    let theirs = commit_at(project, &format!("refs/heads/{line}"))?;
    let (applied, commits, files) = match (&commit, &theirs) {
        (Some(ours), Some(theirs)) if !holds(project, theirs, ours)? => {
            let range = format!("{theirs}..{ours}");
            let log = git(
                project,
                &["log", "--first-parent", "--format=%h %s", &range],
            )?;
            let since = git(project, &["merge-base", theirs, ours])?;
            let files = crate::checkpoint::changes(project, &since, ours)?;
            (false, log.lines().map(str::to_owned).collect(), files)
        }
        (None, _) => (false, Vec::new(), Vec::new()),
        _ => (true, Vec::new(), Vec::new()),
    };
    Ok(Waiting {
        commit,
        applied,
        commits,
        files,
    })
}

/// Bring the user's branch `line`, which the checkout is on, to exactly `commit`. Git itself
/// refuses if that is no plain step forward, or if it would change a file with changes in it.
pub fn apply(project: &Path, line: &str, commit: &str) -> io::Result<()> {
    if branch(project)?.as_deref() != Some(line) {
        return Err(refuse(format!("the project's folder is not on {line}")));
    }
    if commit_at(project, &format!("{LINES}/{line}"))?.as_deref() != Some(commit) {
        return Err(refuse(
            "something else was delivered since; look at it again",
        ));
    }
    #[cfg(windows)]
    let root = crate::checkpoint::toplevel(project)?;
    #[cfg(windows)]
    let _folders = crate::checkpoint::merging(&root, commit)?;
    git(project, &["merge", "--ff-only", "--quiet", commit]).map(drop)
}

// No checkout is worked in on Windows itself yet.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) -> String {
        let out = std::process::Command::new("sh")
            .args(["-ec", script])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{script}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn a_line_moves_only_from_what_it_was_and_no_branch_of_the_user_moves_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
        fs::create_dir(&project).unwrap();
        sh(
            &project,
            "git init -q -b main; git config user.name N; git config user.email n@e
            echo one >a; echo one >b; git add .; git commit -qm first; git worktree add -q ../w -b w
            cd ../w; echo two >a; git commit -qam 'mine'; echo two >b",
        );
        let work = dir.path().join("w");
        let snap = |id: &str| crate::checkpoint::capture(&work, id, None).unwrap().commit;
        let lines = Lines::open(dir.path().join("lines.git")).unwrap();
        let base = lines.base(&project, "main").unwrap();
        assert!(lines.base(&project, "nope").is_err() && lines.base(&project, "a..b").is_err());

        // What was not committed is one more commit; what was, stays as it is.
        let (first, state) = (snap("c1"), || {
            sh(
                &project,
                "git status --porcelain; git show-ref --heads; git diff HEAD",
            )
        });
        let kept = lines
            .keep(&work, &project, ("t1/c1", &first), "Two")
            .unwrap();
        assert_eq!(
            git(&lines.dir, &["log", "--format=%s %an", &kept]).unwrap(),
            "Two N\nmine N\nfirst N"
        );
        sh(&work, "git commit -qam rest");
        let head = sh(&work, "git rev-parse HEAD");
        let second = snap("c2");
        assert_eq!(
            lines
                .keep(&work, &project, ("t1/c2", &second), "Two")
                .unwrap(),
            head
        );
        // Kept once, it is never another one.
        assert_eq!(
            lines
                .keep(&work, &project, ("t1/c1", &second), "Other")
                .unwrap(),
            kept
        );

        let before = state();

        // On top of what it was built on, nothing is put together.
        let Together::Commit(new) = lines.join(&project, &base, &kept, "Two").unwrap() else {
            panic!()
        };
        assert_eq!(new, kept);
        assert!(
            lines.advance("main", Some(&base), &new).is_err(),
            "it was not there"
        );
        lines.advance("main", None, &new).unwrap();
        assert!(lines.advance("main", None, &head).is_err(), "it is there");
        assert!(
            lines.advance("main", Some(&base), &head).is_err(),
            "it is elsewhere"
        );
        assert_eq!(lines.at("main").unwrap(), Some(new.clone()));
        lines.show_line(&project, "main").unwrap();
        assert_eq!(state(), before);

        // What a delivery put together stays for as long as it needs it, whatever is cleaned up.
        let args = [
            "commit-tree",
            "-p",
            &new,
            "-m",
            "both",
            &format!("{new}^{{tree}}"),
        ];
        let both = git(
            &lines.dir,
            &["-c", "user.name=N", "-c", "user.email=n@e"]
                .iter()
                .chain(&args)
                .copied()
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let held = lines.hold(&both, "dlv_1/c1").unwrap();
        prune(&lines.dir).unwrap();
        assert!(commit_at(&lines.dir, &both).unwrap().is_some());
        drop(held);
        prune(&lines.dir).unwrap();
        assert!(commit_at(&lines.dir, &both).unwrap().is_none());

        // Another Task went on from there, and a third one clashes with it.
        sh(
            &project,
            &format!(
                "git worktree add -q ../x -b x {}; git worktree add -q ../y -b y main
            cd ../x; echo three >c; git add .; git commit -qm x
            cd ../y; echo three >a; git commit -qam y",
                sh(&work, "git rev-parse HEAD")
            ),
        );
        let (x, y) = (dir.path().join("x"), dir.path().join("y"));
        let of = |at: &Path, id| crate::checkpoint::capture(at, id, None).unwrap().commit;
        let x = lines
            .keep(&x, &project, ("t2/c3", &of(&x, "c3")), "X")
            .unwrap();
        assert_eq!(lines.others(&base, &x, "t2").unwrap(), ["t1"]);
        assert!(
            lines.others(&base, &x, "t1").unwrap() == ["t2"],
            "its own do not count"
        );
        let y = lines
            .keep(&y, &project, ("t3/c4", &of(&y, "c4")), "Y")
            .unwrap();
        assert!(lines.others(&new, &y, "t3").unwrap().is_empty());
        let Together::Clash(files) = lines.join(&project, &new, &y, "Y").unwrap() else {
            panic!()
        };
        assert_eq!(files, ["a"]);

        // Only the user moves the branch, and only a plain step forward.
        let there = waiting(&project, "main").unwrap();
        assert!(!there.applied && there.files.len() == 2 && there.commits.len() == 2);
        assert!(apply(&project, "main", &base).is_err() && apply(&project, "other", &new).is_err());
        sh(&project, "echo mine >a");
        assert!(apply(&project, "main", &new).is_err());
        assert_eq!(
            sh(&project, "cat a; git rev-parse HEAD"),
            format!("mine\n{base}")
        );
        sh(&project, "git checkout -q a");
        apply(&project, "main", &new).unwrap();
        assert!(waiting(&project, "main").unwrap().applied);
        assert_eq!(
            sh(
                &project,
                "cat a b; git rev-parse HEAD; git status --porcelain"
            ),
            format!("two\ntwo\n{new}")
        );

        // The user went on: so does the line. They went elsewhere: somebody has to say what is meant.
        sh(&project, "echo four >d; git add .; git commit -qm d");
        assert_eq!(
            lines.base(&project, "main").unwrap(),
            sh(&project, "git rev-parse HEAD")
        );
        sh(
            &project,
            &format!("git reset -q --hard {base}; echo five >e; git add .; git commit -qm e"),
        );
        let apart = lines.base(&project, "main").unwrap_err().to_string();
        assert!(apart.contains("went different ways"), "{apart}");

        forget(&lines.dir, "c1").unwrap();
        assert!(
            commit_at(&lines.dir, &format!("{WORK}/t1/c1"))
                .unwrap()
                .is_none()
        );
        assert_eq!(lines.at("main").unwrap(), Some(new));
    }
}
