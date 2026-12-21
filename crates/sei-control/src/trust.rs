//! Repository configuration stays disabled until the Owner approves its exact content on this
//! machine. Approvals live in `$SEI_HOME/trusted-repos.json`, never in the repository.
use sei_types::store::RegisteredProject;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs, io,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// Files a repository can use to run code or extend an agent, and what each one can do.
const SOURCES: &[(&str, &str)] = &[
    ("sei.json", "Sei hooks, services and automations"),
    (".sei", "project MCP servers and skills"),
    (".mcp.json", "MCP servers"),
    (
        ".claude/settings.json",
        "Claude Code hooks, permissions and environment",
    ),
    (".claude/skills", "Claude Code skills"),
    (".cursor/mcp.json", "Cursor MCP servers"),
];
const FILE: &str = "trusted-repos.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// Path relative to the project root.
    pub path: String,
    pub sha256: String,
    /// What this file would enable once approved.
    pub grants: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    /// Digest of every source path and content. Approval pins this value.
    pub config_sha256: String,
    pub sources: Vec<Source>,
}

#[derive(Debug)]
pub enum TrustError {
    /// The configuration changed after the Owner reviewed it.
    Changed(Review),
    /// The approval file would sit inside the repository it approves.
    SelfGranting,
    Io(io::Error),
}

impl From<io::Error> for TrustError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Approvals {
    approvals: Vec<Approval>,
}

#[derive(Serialize, Deserialize)]
struct Approval {
    project_id: String,
    canonical_key: String,
    config_sha256: String,
    sources: Vec<Source>,
}

fn named(map: Option<&Value>, label: &str, detail: &str) -> Vec<String> {
    let Some(map) = map.and_then(Value::as_object) else {
        return Vec::new();
    };
    map.iter()
        .map(|(name, v)| format!("{label} {name}: {}", v[detail].as_str().unwrap_or("?")))
        .collect()
}

/// The concrete commands and servers a file declares, so the Owner sees what would run.
fn grants(path: &str, bytes: &[u8], summary: &str) -> Vec<String> {
    let Ok(json) = serde_json::from_slice::<Value>(bytes) else {
        return vec![format!("{summary} (unparsed file)")];
    };
    let mut out = Vec::new();
    match path {
        "sei.json" => {
            for (phase, hooks) in json["hooks"].as_object().into_iter().flatten() {
                for hook in hooks.as_array().into_iter().flatten() {
                    out.push(format!(
                        "hook {phase}: {}",
                        hook["cmd"].as_str().unwrap_or("?")
                    ));
                }
            }
            for service in json["services"].as_array().into_iter().flatten() {
                out.push(format!(
                    "service {}: {}",
                    service["name"].as_str().unwrap_or("?"),
                    service["cmd"].as_str().unwrap_or("?")
                ));
            }
            for task in json["automations"].as_array().into_iter().flatten() {
                out.push(format!(
                    "automation {}",
                    task["title"].as_str().unwrap_or("?")
                ));
            }
        }
        _ => out = named(json.get("mcpServers"), "MCP server", "command"),
    }
    if out.is_empty() {
        out.push(summary.to_owned());
    }
    out
}

fn file_source(rel: &str, prefix: &[u8], bytes: &[u8], summary: &str) -> Source {
    let mut digest = Sha256::new();
    digest.update(prefix);
    digest.update(bytes);
    Source {
        path: rel.to_owned(),
        sha256: format!("{:x}", digest.finalize()),
        grants: if rel.ends_with(".json") {
            grants(rel, bytes, summary)
        } else {
            vec![summary.to_owned()]
        },
    }
}

/// Collect `path`, shown as `rel`. Links are followed, so content behind a link is pinned too;
/// `seen` stops a link cycle.
fn collect(
    path: &Path,
    rel: &str,
    summary: &str,
    out: &mut Vec<Source>,
    seen: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut prefix = Vec::new();
    let (path, meta) = if meta.is_symlink() {
        // Retargeting a link changes the digest even when both targets hold the same bytes.
        let target = fs::read_link(path)?;
        prefix.extend_from_slice(b"link\0");
        prefix.extend_from_slice(target.as_os_str().as_encoded_bytes());
        prefix.push(0);
        match path.canonicalize() {
            Ok(resolved) => {
                let meta = fs::metadata(&resolved)?;
                (resolved, meta)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                out.push(file_source(rel, &prefix, b"", summary));
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    } else {
        (path.to_owned(), meta)
    };
    if meta.is_dir() {
        if !prefix.is_empty() {
            out.push(file_source(rel, &prefix, b"", summary));
        }
        if !seen.insert(path.canonicalize()?) {
            return Ok(());
        }
        let mut names: Vec<_> = fs::read_dir(&path)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        for name in names {
            let child = format!("{rel}/{}", name.to_string_lossy());
            collect(&path.join(&name), &child, summary, out, seen)?;
        }
    } else {
        out.push(file_source(rel, &prefix, &fs::read(&path)?, summary));
    }
    Ok(())
}

/// Read the repository's configuration without changing it.
pub fn review(root: &Path) -> io::Result<Review> {
    let mut sources = Vec::new();
    let mut seen = HashSet::new();
    for (rel, summary) in SOURCES {
        collect(&root.join(rel), rel, summary, &mut sources, &mut seen)?;
    }
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    let mut digest = Sha256::new();
    for source in &sources {
        digest.update(format!("{}\0{}\n", source.path, source.sha256));
    }
    Ok(Review {
        config_sha256: format!("{:x}", digest.finalize()),
        sources,
    })
}

fn self_granting(home: &Path, project: &RegisteredProject) -> io::Result<bool> {
    Ok(home
        .canonicalize()?
        .starts_with(Path::new(&project.root_path).canonicalize()?))
}

fn load(home: &Path) -> io::Result<Approvals> {
    match fs::read(home.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Approvals::default()),
        Err(e) => Err(e),
    }
}

/// Write to a fresh private file, then rename it into place (Orca's trust-file pattern).
fn save(home: &Path, approvals: &Approvals) -> io::Result<()> {
    let temp: PathBuf = home.join(format!(".{FILE}.{}.tmp", ulid::Ulid::generate()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(approvals).map_err(io::Error::other)?)?;
        file.sync_all()?;
        fs::rename(&temp, home.join(FILE))?;
        fs::File::open(home)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// The configuration that may run now, or `None` while it lacks an approval for this exact
/// project identity and content. Hooks, services, automations, MCP servers and skills from the
/// repository load only through this check.
pub fn approved(home: &Path, project: &RegisteredProject) -> io::Result<Option<Review>> {
    if self_granting(home, project)? {
        return Ok(None);
    }
    let current = review(Path::new(&project.root_path))?;
    let ok = load(home)?.approvals.iter().any(|a| {
        a.project_id == project.project_id.to_string()
            && a.canonical_key == project.canonical_key
            && a.config_sha256 == current.config_sha256
    });
    Ok(ok.then_some(current))
}

/// Approve the configuration the Owner reviewed. Fails if it changed since that review.
pub fn approve(
    home: &Path,
    project: &RegisteredProject,
    reviewed_sha256: &str,
) -> Result<Review, TrustError> {
    if self_granting(home, project)? {
        return Err(TrustError::SelfGranting);
    }
    let current = review(Path::new(&project.root_path))?;
    if current.config_sha256 != reviewed_sha256 {
        return Err(TrustError::Changed(current));
    }
    let mut approvals = load(home)?;
    let id = project.project_id.to_string();
    approvals.approvals.retain(|a| a.project_id != id);
    approvals.approvals.push(Approval {
        project_id: id,
        canonical_key: project.canonical_key.clone(),
        config_sha256: current.config_sha256.clone(),
        sources: current.sources.clone(),
    });
    save(home, &approvals)?;
    Ok(current)
}
