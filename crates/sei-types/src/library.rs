//! Files that a user keeps with a project, each version of them as it was when it was added.
use crate::id::WorkItemId;
use serde::Serialize;

/// Most bytes of one file.
pub const WHOLE: usize = 20 << 20;
/// Most bytes and files of one project.
pub const TOGETHER: i64 = 1 << 30;
pub const FILES: i64 = 10_000;
/// How much of a file is read at once.
pub const PIECE: usize = 1 << 20;

/// One version of a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LibraryFile {
    /// What names exactly this version, such as `fil_…@2`.
    pub file: String,
    pub path: String,
    pub version: i64,
    pub sha256: String,
    pub bytes: i64,
    /// `kept`, `removed` or `erased`.
    pub state: String,
    /// Where it came from.
    pub from: Option<String>,
    pub made_at: String,
    /// The Tasks that work from exactly this version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<WorkItemId>,
}

/// Why nothing with this path is kept, if so. It is about names alone: what a file has in it is
/// looked at apart.
pub fn kept_out(path: &str) -> Option<&'static str> {
    for part in path.split('/') {
        let part = part.to_lowercase();
        match part.as_str() {
            "" | "." | ".." => return Some("it is not a plain path"),
            ".git" | ".hg" | ".svn" | ".jj" => return Some("that is what a version control keeps"),
            "node_modules" => return Some("that is installed, not written"),
            ".ssh" | ".aws" | ".gnupg" | ".netrc" | ".npmrc" | ".pypirc" | ".pgpass"
            | ".git-credentials" | "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519" => {
                return Some("that is where people keep keys");
            }
            _ => {}
        }
        let example = [".example", ".sample", ".template"];
        let env = part == ".env" || part.starts_with(".env.");
        let key = [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx"];
        if env && !example.iter().any(|end| part.ends_with(end))
            || key.iter().any(|end| part.ends_with(end))
        {
            return Some("that is where people keep keys");
        }
    }
    let odd = path.len() > 500 || path.contains(['\\', '@']) || path.chars().any(char::is_control);
    odd.then_some("its path is too long, or has a `\\`, an `@` or a control character in it")
}

#[cfg(test)]
mod tests {
    use super::kept_out;

    #[test]
    fn places_for_keys_and_paths_that_lead_elsewhere_are_kept_out() {
        for path in [
            "../a",
            "/etc/passwd",
            "a//b",
            "a/./b",
            "",
            "x/.git/config",
            "web/node_modules/a.js",
            ".env",
            "api/.ENV.local",
            "deploy.PEM",
            ".ssh/config",
            "id_ed25519",
            "a\\b",
            "a\nb",
            "a@2",
        ] {
            assert!(kept_out(path).is_some(), "{path:?}");
        }
        for path in [
            "docs/spec.md",
            ".env.example",
            "图/接口 v2.pdf",
            "keys.md",
            "git/notes.txt",
        ] {
            assert_eq!(kept_out(path), None, "{path:?}");
        }
    }
}
