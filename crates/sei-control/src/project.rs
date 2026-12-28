//! Project identity from a local path.
use sei_types::{id::HostId, schema::ProjectKind};
use sha2::{Digest, Sha256};
use std::{io, path::Path};

pub struct Identity {
    pub canonical_key: String,
    pub kind: ProjectKind,
    pub title: String,
    pub root_path: String,
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let git = sei_worker::process::git(dir);
    let out = git.ok()?.args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
}

/// `git:<host/path>[#subdir:<rel>]` for a repository with a remote, else `dir:<host>:<hash>`.
pub fn identify(path: &Path, host: HostId) -> io::Result<Identity> {
    let root = sei_os::fs::full(path)?;
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a directory",
        ));
    }
    let root_path = root.to_str().ok_or(io::ErrorKind::InvalidData)?.to_owned();
    let title = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_owned();
    let top = git(&root, &["rev-parse", "--show-toplevel"])
        .and_then(|top| sei_os::fs::full(Path::new(&top)).ok());
    let local = || format!("dir:{host}:{:x}", Sha256::digest(root_path.as_bytes()));
    let Some(top) = top else {
        // A broken or unavailable Git must not put repository metadata in folder snapshots.
        for dir in root.ancestors() {
            match dir.join(".git").symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "Git could not identify the checkout at {}. Check that Git is installed and can read this repository.",
                        dir.display()
                    )));
                }
            }
        }
        return Ok(Identity {
            canonical_key: local(),
            kind: ProjectKind::Folder,
            title,
            root_path,
        });
    };
    let rel = root
        .strip_prefix(&top)
        .unwrap_or(Path::new(""))
        .to_string_lossy()
        .into_owned();
    let kind = if rel.is_empty() {
        ProjectKind::Git
    } else {
        ProjectKind::Subdir
    };
    // `origin`, else the first remote in name order.
    let remote = git(&top, &["remote", "get-url", "origin"]).or_else(|| {
        let first = git(&top, &["remote"])?.lines().next()?.to_owned();
        git(&top, &["remote", "get-url", &first])
    });
    let canonical_key = match remote {
        Some(url) if rel.is_empty() => format!("git:{}", normalize_remote(&url)),
        Some(url) => format!("git:{}#subdir:{rel}", normalize_remote(&url)),
        None => local(),
    };
    Ok(Identity {
        canonical_key,
        kind,
        title,
        root_path,
    })
}

fn strip_git(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/')
}

/// `host/path` in lower case, without credentials, port or `.git`.
// shortcut: no punycode or percent-decoding of hosts and paths; add both if two spellings of
// one repository register as two projects.
pub fn normalize_remote(url: &str) -> String {
    let value = url.trim().to_lowercase();
    if let Some((helper, address)) = value.split_once("::")
        && helper
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
        && !helper.is_empty()
    {
        return format!("{helper}::{}", normalize_remote(address));
    }
    if let Some((scheme, rest)) = value.split_once("://") {
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit('@').next().unwrap_or_default();
        let host = match host.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => host.split(':').next().unwrap_or_default(),
        };
        let path = strip_git(path.trim_start_matches('/'));
        if matches!(scheme, "ssh" | "http" | "https" | "git")
            && !host.is_empty()
            && path.contains('/')
        {
            return format!("{host}/{path}");
        }
        return format!("{scheme}://{host}/{path}");
    }
    // SCP form: `[user@]host:path`. A one-letter prefix is a Windows drive.
    if let Some((authority, path)) = value.split_once(':')
        && authority.len() > 1
        && !authority.contains('/')
    {
        let host = authority.rsplit('@').next().unwrap_or_default();
        return format!("{host}/{}", strip_git(path.trim_start_matches('/')));
    }
    strip_git(&value).to_owned()
}

/// Longer than this and a harness would spend its context on it.
const LOCAL_INSTRUCTIONS: u64 = 64 * 1024;

/// The user's own instructions for this project, from `AGENTS.local.md` in its root. A managed
/// worktree lacks the file, because git ignores it; nothing is copied there.
pub fn local_instructions(root: &Path) -> io::Result<Option<String>> {
    use std::io::Read;
    let root = sei_os::fs::full(root)?;
    let path = match sei_os::fs::full(&root.join("AGENTS.local.md")) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // What it says goes to a model, so a link must not reach the user's other files.
    if !path.starts_with(&root) {
        return Err(io::Error::other("it links to a file outside the project"));
    }
    let file = sei_os::fs::private(std::fs::OpenOptions::new().read(true)).open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("it is not a regular file"));
    }
    let mut text = String::new();
    file.take(LOCAL_INSTRUCTIONS + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > LOCAL_INSTRUCTIONS {
        return Err(io::Error::other("it is larger than 64 KiB"));
    }
    Ok(Some(text).filter(|text| !text.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::normalize_remote;

    #[test]
    fn an_unreadable_repository_is_not_registered_as_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let host = "hst_01J00000000000000000000000".parse().unwrap();
        let sub = dir.path().join("src");
        std::fs::create_dir(&sub).unwrap();
        assert!(matches!(
            super::identify(&sub, host).unwrap().kind,
            super::ProjectKind::Folder
        ));
        std::fs::write(dir.path().join(".git"), "gitdir: missing").unwrap();
        assert!(super::identify(dir.path(), host).is_err());
        assert!(super::identify(&sub, host).is_err());
    }

    #[test]
    fn remote_spellings_of_one_repository_share_a_key() {
        for url in [
            "git@github.com:Acme/Repo.git",
            "ssh://git@github.com:22/acme/repo",
            "https://user:token@GitHub.com/acme/repo.git/",
            "git://github.com/acme/repo",
        ] {
            assert_eq!(normalize_remote(url), "github.com/acme/repo", "{url}");
        }
        assert_eq!(normalize_remote("ssh://[::1]:2222/a/b.git"), "::1/a/b");
        assert_eq!(
            normalize_remote("persistent-https::https://h.example/a/b"),
            "persistent-https::h.example/a/b"
        );
    }
}
