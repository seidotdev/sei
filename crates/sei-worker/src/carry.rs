//! Take what a checkout holds to a copy of it on another machine, or back: its commits, its
//! branches, and files that are not committed. Ignored files stay where they are.
//!
//! Git does all of it, and says and takes everything on its own input and output. In a sandbox it
//! runs inside, so what an agent left there is never read or written from outside.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::File,
    io::{self, Write},
    path::Path,
    process::Stdio,
};

/// Keeps what was carried last, so that only what is new has to be sent.
const KEPT: &str = "refs/sei/carried";
/// More are not offered to the other side; it then sends more than it had to.
const MOST: usize = 2000;

/// Two checkouts with the same state hold the same.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// All files as they are, on top of `head`.
    pub commit: String,
    pub head: Option<String>,
    /// Without one, `head` is checked out by itself.
    pub branch: Option<String>,
    pub branches: BTreeMap<String, String>,
}

impl State {
    /// Whether it says only what a state can. Another machine made it.
    pub fn check(&self) -> io::Result<()> {
        let name = |name: &String| {
            !name.is_empty() && !name.starts_with('-') && !name.contains(char::is_control)
        };
        let good = self.commits().iter().all(|id| is_id(id))
            && self.branches.keys().chain(&self.branch).all(name);
        good.then_some(())
            .ok_or_else(|| io::Error::other("that is not the state of a checkout"))
    }

    fn commits(&self) -> Vec<&str> {
        let mut all: Vec<&str> = vec![&self.commit];
        all.extend(self.head.as_deref());
        all.extend(self.branches.values().map(String::as_str));
        all
    }
}

/// The full ID of an object.
pub fn is_id(id: &str) -> bool {
    [40, 64].contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn run(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    input: Stdio,
    output: Stdio,
) -> io::Result<std::process::Child> {
    let mut git = crate::process::git(dir)?;
    git.envs(env.iter().copied()).args(args);
    git.stdin(input)
        .stdout(output)
        .stderr(Stdio::piped())
        .spawn()
}

fn done(child: std::process::Child, what: &str) -> io::Result<Vec<u8>> {
    let out = child.wait_with_output()?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(io::Error::other(format!(
            "git {what}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

fn git(dir: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> io::Result<String> {
    let child = run(dir, args, env, Stdio::null(), Stdio::piped())?;
    let out = done(child, args[0])?;
    Ok(String::from_utf8_lossy(&out).trim_end().to_owned())
}

/// The same with `input`, whose size does not matter.
fn told(dir: &Path, args: &[&str], input: Vec<u8>, output: Stdio) -> io::Result<Vec<u8>> {
    let mut child = run(dir, args, &[], Stdio::piped(), output)?;
    let mut stdin = child.stdin.take().expect("piped");
    // If it ends early, it says itself why.
    let telling = std::thread::spawn(move || drop(stdin.write_all(&input)));
    let out = done(child, args[0]);
    let _ = telling.join();
    out
}

/// What this repository has a name for.
pub fn tips(repo: &Path) -> io::Result<Vec<String>> {
    let all = git(repo, &["for-each-ref", "--format=%(objectname)"], &[])?;
    let mut all: Vec<_> = all.lines().map(str::to_owned).collect();
    all.sort();
    all.dedup();
    all.truncate(MOST);
    Ok(all)
}

/// What the checkout holds now.
pub fn state(repo: &Path) -> io::Result<State> {
    let tree = crate::checkpoint::current_tree(repo)?;
    let head = git(repo, &["rev-parse", "-q", "--verify", "HEAD^{commit}"], &[]).ok();
    let branch = git(repo, &["symbolic-ref", "-q", "HEAD"], &[]).ok();
    let branches = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads",
        ],
        &[],
    )?;
    let mut args = vec!["commit-tree", &tree, "-m", "carried by Sei"];
    args.extend(head.iter().flat_map(|head| ["-p", head]));
    // The same files give the same commit wherever and whenever this is asked.
    let same = [
        ("GIT_AUTHOR_NAME", "Sei"),
        ("GIT_AUTHOR_EMAIL", "carry@sei.invalid"),
        ("GIT_AUTHOR_DATE", "1000000000 +0000"),
        ("GIT_COMMITTER_NAME", "Sei"),
        ("GIT_COMMITTER_EMAIL", "carry@sei.invalid"),
        ("GIT_COMMITTER_DATE", "1000000000 +0000"),
    ]
    .map(|(name, value)| (name, OsStr::new(value)));
    let commit = git(repo, &args, &same)?;
    git(repo, &["update-ref", KEPT, &commit], &[])?;
    let short = |name: &str| name.strip_prefix("refs/heads/").map(str::to_owned);
    Ok(State {
        commit,
        head,
        branch: branch.as_deref().and_then(short),
        branches: (branches.lines())
            .filter_map(|line| line.split_once(' '))
            .filter_map(|(commit, name)| Some((short(name)?, commit.to_owned())))
            .collect(),
    })
}

/// Write everything that `want` needs into `to`, but for what the other side already `has`.
pub fn pack(repo: &Path, want: &[&str], has: &[String], to: File) -> io::Result<()> {
    if !want.iter().all(|id| is_id(id)) {
        return Err(io::Error::other("that is no object"));
    }
    // It may name what was never here.
    let ask = has
        .iter()
        .filter(|id| is_id(id))
        .fold(String::new(), |all, id| all + id + "\n");
    let known = told(
        repo,
        &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
        ask.into_bytes(),
        Stdio::piped(),
    )?;
    let known = String::from_utf8_lossy(&known).into_owned();
    let mut list = want.join("\n") + "\n";
    for id in known
        .lines()
        .filter_map(|line| line.strip_suffix(" commit"))
    {
        list += &format!("^{id}\n");
    }
    let args = [
        "pack-objects",
        "--stdout",
        "--revs",
        "--thin",
        "--delta-base-offset",
        "-q",
    ];
    told(repo, &args, list.into_bytes(), to.into()).map(drop)
}

/// [`pack`] for the whole state.
pub fn pack_state(repo: &Path, state: &State, has: &[String], to: File) -> io::Result<()> {
    pack(repo, &state.commits(), has, to)
}

/// Take in what [`pack`] wrote on the other side.
pub fn unpack(repo: &Path, from: File) -> io::Result<()> {
    let args = ["index-pack", "--stdin", "--fix-thin"];
    done(run(repo, &args, &[], from.into(), Stdio::piped())?, args[0]).map(drop)
}

/// Change refs, all of them or none. An ID of `None` removes one.
pub fn name(repo: &Path, refs: &[(String, Option<&str>)]) -> io::Result<()> {
    let mut list = Vec::new();
    for (name, id) in refs {
        match id {
            Some(id) => write!(list, "update {name}\0{id}\0\0")?,
            None => write!(list, "delete {name}\0\0")?,
        }
    }
    let args = ["update-ref", "--stdin", "-z"];
    told(repo, &args, list, Stdio::piped()).map(drop)
}

/// Make the checkout hold exactly `new`, whose objects are here. Files that Git ignores stay.
pub fn adopt(repo: &Path, new: &State) -> io::Result<()> {
    new.check()?;
    let now = state(repo)?;
    if now == *new {
        return Ok(());
    }
    if new.head.is_none() && new.branch.is_none() {
        return Err(io::Error::other("the state names no commit"));
    }
    // Whatever a pack was said to hold.
    for id in new.commits() {
        git(repo, &["cat-file", "-e", &format!("{id}^{{commit}}")], &[])?;
    }
    let index = git(
        repo,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "sei-carry.index",
        ],
        &[],
    )?;
    let own = [("GIT_INDEX_FILE", OsStr::new(&index))];
    #[cfg(windows)]
    let _folders = crate::checkpoint::may_become(repo, &now.commit, &new.commit)?;
    git(repo, &["read-tree", "--reset", &now.commit], &own)?;
    // So that it knows which files are as they should be already.
    let _ = git(repo, &["update-index", "-q", "--refresh"], &own);
    git(repo, &["read-tree", "--reset", "-u", &new.commit], &own)?;
    let full = |name: &String| format!("refs/heads/{name}");
    let mut refs: Vec<(String, Option<&str>)> = (new.branches.iter())
        .map(|(name, id)| (full(name), Some(id.as_str())))
        .collect();
    let gone = |name: &&String| !new.branches.contains_key(*name);
    refs.extend(now.branches.keys().filter(gone).map(|n| (full(n), None)));
    refs.push((KEPT.into(), Some(&new.commit)));
    if let Some(head) = &new.head {
        // Off every branch, because one of them may go.
        git(repo, &["update-ref", "--no-deref", "HEAD", head], &[])?;
    }
    name(repo, &refs)?;
    if let Some(branch) = &new.branch {
        git(repo, &["symbolic-ref", "HEAD", &full(branch)], &[])?;
    }
    // The user's own index: nothing is staged.
    match &new.head {
        Some(_) => git(repo, &["reset", "-q", "--mixed"], &[])?,
        None => git(repo, &["read-tree", "--empty"], &[])?,
    };
    match state(repo)? == *new {
        true => Ok(()),
        false => Err(io::Error::other(
            "the checkout does not hold what was sent; something in it changes files on its own",
        )),
    }
}

// No checkout is worked in on Windows itself yet.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) {
        let ran = std::process::Command::new("sh")
            .args(["-euc", script])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "user.name")
            .env("GIT_CONFIG_VALUE_0", "t")
            .env("GIT_CONFIG_KEY_1", "user.email")
            .env("GIT_CONFIG_VALUE_1", "t@example.invalid")
            .status();
        assert!(ran.unwrap().success(), "{script}");
    }

    /// Take `from`'s state to `to`, and say how large that was.
    fn carry(from: &Path, to: &Path) -> u64 {
        let new = state(from).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        pack_state(from, &new, &tips(to).unwrap(), file.reopen().unwrap()).unwrap();
        unpack(to, file.reopen().unwrap()).unwrap();
        adopt(to, &new).unwrap();
        assert_eq!(state(to).unwrap(), new);
        file.as_file().metadata().unwrap().len()
    }

    #[test]
    fn a_checkout_goes_to_another_place_and_back_with_all_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (here, there) = (dir.path().join("here"), dir.path().join("there"));
        std::fs::create_dir(&here).unwrap();
        sh(
            &here,
            "git init -q -b main; echo out >.gitignore; echo 1 >a; echo 2 >b; \
             head -c 3000000 /dev/urandom >big; git add .; git commit -qm one",
        );
        sh(dir.path(), "git clone -q here there; echo mine >there/out");
        // Committed on a branch of its own, changed, new, gone, a program, a link, staged only.
        sh(
            &here,
            "git switch -qc feat/x; echo 3 >c; git add c; git commit -qm two; echo 4 >>a; \
             mkdir d; printf 'x\\n' >'d/ü \"q\"'; rm b; echo '#!/bin/sh' >run; chmod +x run; \
             ln -s a link; echo s >s; git add s; echo theirs >out",
        );
        let size = carry(&here, &there);
        assert!(size < 10_000, "only what is new: {size}");
        sh(
            &there,
            "test \"$(git branch --show-current)\" = feat/x; test ! -e b; test -x run; test -L link; \
             test \"$(cat 'd/ü \"q\"')\" = x; test \"$(cat a c)\" = \"$(printf '1\\n4\\n3')\"; \
             test \"$(cat out)\" = mine; test \"$(git log -1 --format=%s)\" = two; \
             git diff --cached --quiet",
        );
        // Work goes on there: a rebuilt history, a branch less, and nothing checked out.
        sh(
            &there,
            "git add -A; git commit -q --amend -m better; git checkout -q --detach; \
             git branch -qD main; rm run",
        );
        carry(&there, &here);
        sh(
            &here,
            "test -z \"$(git branch --show-current)\"; test ! -e run; \
             test \"$(git log -1 --format=%s)\" = better; test \"$(git branch --format='%(refname)' \
             | grep -v HEAD)\" = refs/heads/feat/x; test \"$(cat out)\" = theirs",
        );
        // Nothing new is hardly anything to send.
        assert!(carry(&here, &there) < 100);
        // What a state only claims to hold is refused, and nothing changes.
        let before = state(&there).unwrap();
        let mut claimed = before.clone();
        claimed.branches.insert("x".into(), "1".repeat(40));
        adopt(&there, &claimed).unwrap_err();
        assert_eq!(state(&there).unwrap(), before);
    }
}
