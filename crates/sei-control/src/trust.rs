//! Repository configuration stays disabled until the Owner approves its exact content on this
//! machine. Approvals live in `$SEI_HOME/trusted-repos.json`, never in the repository.
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AT_FDCWD, OFlag, openat, readlinkat},
    sys::stat::{FileStat, Mode, SFlag, fstat},
};
use sei_types::store::RegisteredProject;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::{OsStr, OsString},
    fs, io,
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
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

// Limits on what a repository can make the review read. Exceeding one fails closed.
const MAX_DEPTH: usize = 16;
const MAX_ENTRIES: usize = 2_000;
const MAX_LINKS: usize = 8;
const MAX_FILE: u64 = 1 << 20;
const MAX_TOTAL: u64 = 8 << 20;

fn refuse(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

/// Resolve `.` and `..` without leaving the project root.
fn normalize(parts: impl IntoIterator<Item = OsString>, shown: &str) -> io::Result<Vec<OsString>> {
    let mut out: Vec<OsString> = Vec::new();
    for part in parts {
        match Path::new(&part).components().next() {
            Some(Component::Normal(_)) => out.push(part),
            Some(Component::ParentDir) => {
                out.pop()
                    .ok_or_else(|| refuse(format!("{shown} points outside the project")))?;
            }
            _ => {}
        }
    }
    Ok(out)
}

/// One read of the repository's configuration, from a handle on the project root.
struct Walk {
    root: OwnedFd,
    root_path: PathBuf,
    entries: usize,
    bytes: u64,
    seen: HashSet<(u64, u64)>,
    sources: Vec<Source>,
    snapshot: BTreeMap<String, Vec<u8>>,
}

impl Walk {
    /// Open `parts` one component at a time and never follow a link in the kernel. A link is
    /// resolved by text inside the project, pinned in `links`, and the walk restarts from the
    /// root, so a path swapped between check and read cannot lead outside the project.
    fn open(
        &self,
        shown: &str,
        parts: &mut Vec<OsString>,
        links: &mut Vec<u8>,
    ) -> io::Result<Option<(OwnedFd, FileStat)>> {
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let mut hops = 0;
        'walk: loop {
            let mut fd = self.root.try_clone()?;
            for i in 0..parts.len() {
                match openat(&fd, parts[i].as_os_str(), flags, Mode::empty()) {
                    Ok(next) => fd = next,
                    Err(Errno::ENOENT | Errno::ENOTDIR) => return Ok(None),
                    Err(Errno::ELOOP) => {
                        hops += 1;
                        if hops > MAX_LINKS {
                            return Err(refuse(format!("{shown} has too many links")));
                        }
                        let target = PathBuf::from(readlinkat(&fd, parts[i].as_os_str())?);
                        links.extend_from_slice(b"link\0");
                        links.extend_from_slice(
                            Path::new(&parts[..=i].join(OsStr::new("/")))
                                .as_os_str()
                                .as_bytes(),
                        );
                        links.push(0);
                        links.extend_from_slice(target.as_os_str().as_bytes());
                        links.push(0);
                        let base: Vec<OsString> = if target.is_absolute() {
                            let inside = target.strip_prefix(&self.root_path).map_err(|_| {
                                refuse(format!("{shown} links outside the project"))
                            })?;
                            inside.iter().map(OsStr::to_owned).collect()
                        } else {
                            parts[..i]
                                .iter()
                                .cloned()
                                .chain(target.iter().map(OsStr::to_owned))
                                .collect()
                        };
                        *parts = normalize(
                            base.into_iter().chain(parts[i + 1..].iter().cloned()),
                            shown,
                        )?;
                        continue 'walk;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let stat = fstat(&fd)?;
            return Ok(Some((fd, stat)));
        }
    }

    fn collect(
        &mut self,
        shown: &str,
        mut parts: Vec<OsString>,
        prefix: &[u8],
        summary: &str,
        depth: usize,
    ) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(refuse(format!("{shown} is nested too deeply")));
        }
        let mut links = prefix.to_vec();
        let Some((fd, stat)) = self.open(shown, &mut parts, &mut links)? else {
            return Ok(());
        };
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err(refuse(
                "the repository configuration has too many files".into(),
            ));
        }
        let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
        if kind == SFlag::S_IFDIR {
            // A link cycle reaches a directory twice; list it once.
            #[allow(
                clippy::unnecessary_cast,
                reason = "the field types differ by platform"
            )]
            if !self.seen.insert((stat.st_dev as u64, stat.st_ino as u64)) {
                return Ok(());
            }
            let mut names = Vec::new();
            for entry in Dir::from_fd(fd)? {
                let name = OsStr::from_bytes(entry?.file_name().to_bytes()).to_owned();
                if name != "." && name != ".." {
                    names.push(name);
                }
            }
            names.sort();
            for name in names {
                let child = format!("{shown}/{}", name.to_string_lossy());
                let mut next = parts.clone();
                next.push(name);
                self.collect(&child, next, &links, summary, depth + 1)?;
            }
        } else if kind == SFlag::S_IFREG {
            let mut bytes = Vec::new();
            fs::File::from(fd)
                .take(MAX_FILE + 1)
                .read_to_end(&mut bytes)?;
            self.bytes += bytes.len() as u64;
            if bytes.len() as u64 > MAX_FILE || self.bytes > MAX_TOTAL {
                return Err(refuse(format!("{shown} is too large to review")));
            }
            let mut digest = Sha256::new();
            digest.update(&links);
            digest.update(&bytes);
            self.sources.push(Source {
                path: shown.to_owned(),
                sha256: format!("{:x}", digest.finalize()),
                grants: if shown.ends_with(".json") {
                    grants(shown, &bytes, summary)
                } else {
                    vec![summary.to_owned()]
                },
            });
            self.snapshot.insert(shown.to_owned(), bytes);
        } else {
            return Err(refuse(format!(
                "{shown} is not a regular file or directory"
            )));
        }
        Ok(())
    }
}

/// Read the repository's configuration once, without changing it. The review keeps the bytes it
/// hashed, so whatever runs later uses exactly what was approved.
pub fn review(root: &Path) -> io::Result<Review> {
    let root_path = root.canonicalize()?;
    let root = openat(
        AT_FDCWD,
        &root_path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let mut walk = Walk {
        root,
        root_path,
        entries: 0,
        bytes: 0,
        seen: HashSet::new(),
        sources: Vec::new(),
        snapshot: BTreeMap::new(),
    };
    for (rel, summary) in SOURCES {
        let parts = Path::new(rel).iter().map(OsStr::to_owned).collect();
        walk.collect(rel, parts, &[], summary, 0)?;
    }
    let mut sources = walk.sources;
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    let mut digest = Sha256::new();
    for source in &sources {
        digest.update(format!("{}\0{}\n", source.path, source.sha256));
    }
    Ok(Review {
        config_sha256: format!("{:x}", digest.finalize()),
        sources,
        snapshot: walk.snapshot,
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
    save(home, &approvals)?;
    Ok(current)
}
