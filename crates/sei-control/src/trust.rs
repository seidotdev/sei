//! Repository configuration stays disabled until the Owner approves its exact content on this
//! machine. Approvals live in `$SEI_HOME/trusted-repos.json`, never in the repository.
use sei_types::store::RegisteredProject;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    io::Write,
    path::{Path, PathBuf},
};

#[cfg(unix)]
mod walk;
#[cfg(unix)]
pub use walk::review;

/// There is no project on Windows itself yet.
#[cfg(windows)]
pub fn review(_: &Path) -> io::Result<Review> {
    Err(sei_worker::process::runs_here().expect_err("this is Windows"))
}

const FILE: &str = "trusted-repos.json";

/// The literal paths an include list names: one per line, `#` comments and blank lines
/// skipped, globs and negations ignored.
pub fn include_paths(bytes: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(bytes).lines() {
        let path = line
            .trim()
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_owned();
        if path.is_empty()
            || path.starts_with('#')
            || path.contains(['*', '?'])
            || path.starts_with('!')
        {
            continue;
        }
        let ok = sei_types::config::ProjectPath::try_from(path.clone()).is_ok()
            && !path.split('/').any(|p| p == ".git");
        if ok && !out.contains(&path) && out.len() < 1_000 {
            out.push(path);
        }
    }
    out
}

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
    /// The exact bytes behind `config_sha256`, by path.
    #[serde(skip)]
    snapshot: BTreeMap<String, Vec<u8>>,
}

/// Configuration the Owner approved, as read during the check. Only [`approved`] creates one,
/// and runners take nothing else, so approving and executing stay separate steps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approved(Review);

impl Approved {
    pub fn review(&self) -> &Review {
        &self.0
    }

    /// The approved bytes of one source. Never reread from disk.
    pub fn file(&self, path: &str) -> Option<&[u8]> {
        self.0.snapshot.get(path).map(Vec::as_slice)
    }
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

/// Write to a fresh private file, then rename it into place.
pub(crate) fn save(home: &Path, name: &str, what: &impl Serialize) -> io::Result<()> {
    let temp: PathBuf = home.join(format!(".{name}.{}.tmp", ulid::Ulid::generate()));
    let result = (|| {
        let mut file = sei_os::fs::create(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(what).map_err(io::Error::other)?)?;
        file.sync_all()?;
        fs::rename(&temp, home.join(name))?;
        sei_os::fs::sync_folder(home)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// The configuration that may run now, or `None` while it lacks an approval for this exact
/// project identity and content. Hooks, services, automations, MCP servers and skills from the
/// repository load only through this check.
pub fn approved(home: &Path, project: &RegisteredProject) -> io::Result<Option<Approved>> {
    if self_granting(home, project)? {
        return Ok(None);
    }
    let current = review(Path::new(&project.root_path))?;
    let ok = load(home)?.approvals.iter().any(|a| {
        a.project_id == project.project_id.to_string()
            && a.canonical_key == project.canonical_key
            && a.config_sha256 == current.config_sha256
    });
    Ok(ok.then_some(Approved(current)))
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
    save(home, FILE, &approvals)?;
    Ok(current)
}
