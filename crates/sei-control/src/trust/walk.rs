//! Reading a repository's configuration without ever leaving the repository.
use super::{Review, Source, include_paths};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::{OsStr, OsString},
    io,
    path::Path,
};
use system::Root;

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
/// The summary of a `worktree.copyInclude` list, which names ignored files to copy.
const INCLUDE: &str = "ignored files copied into new worktrees";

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
    if summary == INCLUDE {
        let paths = include_paths(bytes);
        return if paths.is_empty() {
            vec![summary.to_owned()]
        } else {
            paths
                .iter()
                .map(|p| format!("copy into new worktrees: {p}"))
                .collect()
        };
    }
    let Ok(json) = serde_json::from_slice::<Value>(bytes) else {
        return vec![format!("{summary} (unparsed file)")];
    };
    let mut out = Vec::new();
    match path {
        "sei.json" => {
            for shared in json["worktree"]["sharedPaths"]
                .as_array()
                .into_iter()
                .flatten()
            {
                out.push(format!(
                    "share with new worktrees: {}",
                    shared.as_str().unwrap_or("?")
                ));
            }
            for service in json["services"].as_array().into_iter().flatten() {
                if let Some(url) = service["previewUrl"].as_str() {
                    out.push(format!(
                        "preview {}: {url}",
                        service["name"].as_str().unwrap_or("?")
                    ));
                }
            }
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
const MAX_FILE: u64 = 1 << 20;
const MAX_TOTAL: u64 = 8 << 20;

fn refuse(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

/// What is at a path of the repository.
enum Found {
    /// Its names, and which folder it is where a link may lead to one twice.
    Folder(Vec<OsString>, Option<(u64, u64)>),
    /// At most one byte more than is allowed.
    File(Vec<u8>),
    Other,
}

/// One read of the repository's configuration, from a handle on the project root.
struct Walk {
    root: Root,
    entries: usize,
    bytes: u64,
    seen: HashSet<(u64, u64)>,
    sources: Vec<Source>,
    snapshot: BTreeMap<String, Vec<u8>>,
}

impl Walk {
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
        let Some(found) = self.root.look(shown, &mut parts, &mut links)? else {
            return Ok(());
        };
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err(refuse(
                "the repository configuration has too many files".into(),
            ));
        }
        match found {
            Found::Folder(mut names, id) => {
                // A link cycle reaches a directory twice; list it once.
                if id.is_some_and(|id| !self.seen.insert(id)) {
                    return Ok(());
                }
                names.sort();
                for name in names {
                    let child = format!("{shown}/{}", name.to_string_lossy());
                    let mut next = parts.clone();
                    next.push(name);
                    self.collect(&child, next, &links, summary, depth + 1)?;
                }
            }
            Found::File(bytes) => {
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
                    grants: if shown.ends_with(".json") || summary == INCLUDE {
                        grants(shown, &bytes, summary)
                    } else {
                        vec![summary.to_owned()]
                    },
                });
                self.snapshot.insert(shown.to_owned(), bytes);
            }
            Found::Other => {
                return Err(refuse(format!(
                    "{shown} is not a regular file or directory"
                )));
            }
        }
        Ok(())
    }
}

/// Read the repository's configuration once, without changing it. The review keeps the bytes it
/// hashed, so whatever runs later uses exactly what was approved.
pub fn review(root: &Path) -> io::Result<Review> {
    let mut walk = Walk {
        root: Root::open(root)?,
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
    // The include lists `sei.json` names decide which ignored files reach a worktree, so
    // their content is pinned by the same approval.
    let lists: Vec<String> = walk
        .snapshot
        .get("sei.json")
        .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        .map(|j| {
            j["worktree"]["copyInclude"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p.as_str().map(str::to_owned))
                .filter(|p| sei_types::config::ProjectPath::try_from(p.clone()).is_ok())
                .collect()
        })
        .unwrap_or_default();
    for rel in lists {
        if walk.snapshot.contains_key(&rel) {
            continue;
        }
        let parts = Path::new(&rel).iter().map(OsStr::to_owned).collect();
        walk.collect(&rel, parts, &[], INCLUDE, 0)?;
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

#[cfg(unix)]
mod system {
    use super::*;
    use nix::{
        dir::Dir,
        errno::Errno,
        fcntl::{AT_FDCWD, OFlag, openat, readlinkat},
        sys::stat::{FileStat, Mode, SFlag, fstat},
    };
    use std::{
        fs,
        io::Read,
        os::{fd::OwnedFd, unix::ffi::OsStrExt},
        path::{Component, PathBuf},
    };

    const MAX_LINKS: usize = 8;

    pub struct Root {
        root: OwnedFd,
        root_path: PathBuf,
    }

    /// Resolve `.` and `..` without leaving the project root.
    fn normalize(
        parts: impl IntoIterator<Item = OsString>,
        shown: &str,
    ) -> io::Result<Vec<OsString>> {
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

    impl Root {
        pub fn open(root: &Path) -> io::Result<Self> {
            let root_path = root.canonicalize()?;
            let root = openat(
                AT_FDCWD,
                &root_path,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )?;
            Ok(Self { root, root_path })
        }

        pub fn look(
            &self,
            shown: &str,
            parts: &mut Vec<OsString>,
            links: &mut Vec<u8>,
        ) -> io::Result<Option<Found>> {
            let Some((fd, stat)) = self.open_in(shown, parts, links)? else {
                return Ok(None);
            };
            let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            Ok(Some(if kind == SFlag::S_IFDIR {
                let mut names = Vec::new();
                for entry in Dir::from_fd(fd)? {
                    let name = OsStr::from_bytes(entry?.file_name().to_bytes()).to_owned();
                    if name != "." && name != ".." {
                        names.push(name);
                    }
                }
                #[allow(
                    clippy::unnecessary_cast,
                    reason = "the field types differ by platform"
                )]
                Found::Folder(names, Some((stat.st_dev as u64, stat.st_ino as u64)))
            } else if kind == SFlag::S_IFREG {
                let mut bytes = Vec::new();
                fs::File::from(fd)
                    .take(MAX_FILE + 1)
                    .read_to_end(&mut bytes)?;
                Found::File(bytes)
            } else {
                Found::Other
            }))
        }

        /// Open `parts` one component at a time and never follow a link in the kernel. A link is
        /// resolved by text inside the project, pinned in `links`, and the walk restarts from the
        /// root, so a path swapped between check and read cannot lead outside the project.
        fn open_in(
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
                                let inside =
                                    target.strip_prefix(&self.root_path).map_err(|_| {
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
    }
}

/// Links are not followed on Windows, not even inside of the repository.
#[cfg(windows)]
mod system {
    use super::*;
    use sei_worker::files::{Folder, Kind, Refused};

    pub struct Root(Folder);

    fn why(shown: &str, e: Refused) -> io::Error {
        match e {
            Refused::Outside => refuse(format!("{shown} points outside the project")),
            Refused::Denied(why) => refuse(format!("{shown} cannot be reviewed: {why}")),
        }
    }

    impl Root {
        pub fn open(root: &Path) -> io::Result<Self> {
            Ok(Self(Folder::open(root)?))
        }

        #[expect(clippy::ptr_arg, reason = "a link changes it where one is followed")]
        pub fn look(
            &self,
            shown: &str,
            parts: &mut Vec<OsString>,
            _: &mut Vec<u8>,
        ) -> io::Result<Option<Found>> {
            let mut folder = self.0.again()?;
            let Some((last, above)) = parts.split_last() else {
                return Ok(None);
            };
            for part in above {
                match folder.what(part).map_err(|e| why(shown, e))? {
                    None | Some(Kind::File) => return Ok(None),
                    Some(_) => folder = folder.enter(part, false).map_err(|e| why(shown, e))?,
                }
            }
            Ok(match folder.what(last).map_err(|e| why(shown, e))? {
                None => None,
                Some(Kind::Folder) => {
                    let folder = folder.enter(last, false).map_err(|e| why(shown, e))?;
                    let names = folder.entries().map_err(|e| why(shown, e))?;
                    // Such a name was changed on the way here, so nothing would be found under it.
                    if names.iter().any(|e| e.name.contains('\u{fffd}')) {
                        let odd = "a name in it is not valid text";
                        return Err(refuse(format!("{shown} cannot be reviewed: {odd}")));
                    }
                    let names = names.into_iter().map(|e| e.name.into()).collect();
                    Some(Found::Folder(names, None))
                }
                Some(Kind::File) => {
                    let loaded = folder.load(last, MAX_FILE);
                    Some(Found::File(loaded.map_err(|e| why(shown, e))?.1))
                }
                Some(Kind::Link) => {
                    let links = "links are not followed on Windows";
                    return Err(refuse(format!("{shown} cannot be reviewed: {links}")));
                }
                Some(Kind::Other) => Some(Found::Other),
            })
        }
    }
}
