//! Project identity from a local path.
use sei_types::{id::HostId, schema::ProjectKind};
use sha2::{Digest, Sha256};
use std::{io, path::Path, process::Command};

pub struct Identity {
    pub canonical_key: String,
    pub kind: ProjectKind,
    pub title: String,
    pub root_path: String,
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .env_clear()
        .envs(sei_worker::process::base_env())
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
}

/// `git:<host/path>[#subdir:<rel>]` for a repository with a remote, else `dir:<host>:<hash>`.
pub fn identify(path: &Path, host: HostId) -> io::Result<Identity> {
    let root = path.canonicalize()?;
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
        .and_then(|top| Path::new(&top).canonicalize().ok());
    let local = || format!("dir:{host}:{:x}", Sha256::digest(root_path.as_bytes()));
    let Some(top) = top else {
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

/// `host/path` in lower case, without credentials, port or `.git`. Ported from t3code's
/// `normalizeGitRemoteUrl`.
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

#[cfg(test)]
mod tests {
    use super::normalize_remote;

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
