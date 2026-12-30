//! The acceptance check a turn is verified against, frozen before the turn starts.
use crate::{process::command, stream::Redactor};
use sei_types::store::Environment;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Raw output kept from each stream before redaction; only the redacted tail is reported.
const KEEP_RAW: usize = 64 * 1024;
const REPORT: usize = 8 * 1024;
/// The frozen check travels to the Worker in one frame.
const MAX_FROZEN: usize = 3 * 1024 * 1024;

/// A file that defines the check, pinned by content when the check was frozen.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Pinned {
    pub path: String,
    pub sha256: Option<String>,
}

/// The frozen check: its command, its time limit and the files that define it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Check {
    pub command: String,
    pub timeout_secs: u64,
    pub pinned: Vec<Pinned>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    TimedOut,
    Cancelled,
    /// The check could not be run, or the files it names were changed since it was frozen.
    Unverified,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Verification {
    pub status: Status,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The redacted end of the check's output.
    #[serde(default)]
    pub output: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_pins: Vec<String>,
    pub duration_ms: u64,
    /// Where it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<Environment>,
}

/// What a check runs in on this computer. `None` if a part of it cannot be told.
pub fn here() -> Option<Environment> {
    let kind = sei_os::kind().ok()?;
    Some(Environment {
        system: kind.system,
        release: kind.release?,
        machine: kind.machine,
        name: sei_os::name()?,
        host: None,
    })
}

impl Verification {
    pub fn not_run(status: Status, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.into(),
            exit_code: None,
            output: String::new(),
            changed_pins: Vec::new(),
            duration_ms: 0,
            environment: None,
        }
    }
}

/// Freeze `command` as run in `root`, before the agent changes anything. Pinned are the
/// scripts it executes, the task definitions of `make`, `just` and Node package managers, and
/// every test file already in the project. A script that does not exist yet is pinned as
/// absent, so the agent cannot write its own check. New test files are free to appear.
///
/// shortcut: tests inside source files and runner configuration are not pinned; pin declared
/// paths when a project can name its protected set.
pub fn freeze(command: &str, timeout: Duration, root: &Path) -> io::Result<Check> {
    let mut paths: BTreeSet<String> = scripts(command)
        .iter()
        .filter_map(|word| lexical(root, word))
        .collect();
    paths.extend(test_files(root)?);
    let pinned = paths
        .into_iter()
        .map(|path| {
            let sha256 = hash(&root.join(&path))?;
            Ok(Pinned { path, sha256 })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let check = Check {
        command: command.to_owned(),
        timeout_secs: timeout.as_secs().max(1),
        pinned,
    };
    if serde_json::to_vec(&check)?.len() > MAX_FROZEN {
        return Err(io::Error::other("too many test files to freeze the check"));
    }
    Ok(check)
}

/// The files `command` executes or takes its tasks from, as written.
fn scripts(command: &str) -> Vec<String> {
    let mut found = Vec::new();
    for segment in command.split(|c: char| ";&|()`\n".contains(c)) {
        let mut words = segment
            .split_whitespace()
            .map(|w| w.trim_matches(|c| c == '\'' || c == '"'))
            .filter(|w| !w.is_empty())
            .peekable();
        while let Some(word) = words.next() {
            // Prefixes that leave the command position where it was.
            if word.contains('=')
                || word.starts_with('-')
                || [
                    "env", "time", "exec", "nice", "!", "{", "if", "then", "else", "do", "while",
                ]
                .contains(&word)
            {
                continue;
            }
            match word.rsplit('/').next().unwrap_or(word) {
                "sh" | "bash" | "zsh" | "dash" | "source" | "." => {
                    let mut inline = false;
                    while let Some(flag) = words.next_if(|w| w.starts_with('-')) {
                        inline |= flag.ends_with('c');
                    }
                    if inline {
                        continue;
                    }
                    found.extend(words.next().map(str::to_owned));
                }
                "make" | "gmake" => {
                    found.extend(["GNUmakefile", "makefile", "Makefile"].map(str::to_owned))
                }
                "just" => found.extend(["justfile", ".justfile", "Justfile"].map(str::to_owned)),
                "npm" | "pnpm" | "yarn" | "bun" => found.push("package.json".to_owned()),
                _ if word.contains('/') => found.push(word.to_owned()),
                _ => {}
            }
            break;
        }
    }
    found
}

/// `word` relative to `root` without resolving links, so re-pointing a link counts as a
/// change. `None` when it leaves `root`: the agent's workspace does not hold that file.
fn lexical(root: &Path, word: &str) -> Option<String> {
    let mut path = PathBuf::new();
    for part in root.join(word).components() {
        match part {
            Component::ParentDir => {
                path.pop();
            }
            Component::CurDir => {}
            part => path.push(part),
        }
    }
    let relative = path.strip_prefix(root).ok()?;
    let relative = relative.to_string_lossy();
    // As Git writes it.
    (!relative.is_empty()).then(|| relative.replace(std::path::MAIN_SEPARATOR, "/"))
}

/// Test files in `root` that were not there when the check was frozen.
pub fn added_tests(check: &Check, root: &Path) -> io::Result<Vec<String>> {
    let known: BTreeSet<&str> = check.pinned.iter().map(|pin| pin.path.as_str()).collect();
    let mut all = test_files(root)?;
    all.retain(|path| !known.contains(path.as_str()));
    Ok(all)
}

fn test_files(root: &Path) -> io::Result<Vec<String>> {
    let listed = crate::checkout::git(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    );
    let listed = match listed {
        Ok(listed) => listed,
        // A plain directory has no file list to classify.
        Err(_) if !root.ancestors().any(|dir| dir.join(".git").exists()) => return Ok(Vec::new()),
        Err(e) => return Err(io::Error::other(e.to_string())),
    };
    Ok(listed
        .split('\0')
        .filter(|path| is_test(path))
        .map(str::to_owned)
        .collect())
}

fn is_test(path: &str) -> bool {
    let (dirs, file) = path.rsplit_once('/').unwrap_or(("", path));
    dirs.split('/').any(|dir| {
        [
            "test",
            "tests",
            "__tests__",
            "spec",
            "specs",
            "e2e",
            "testdata",
        ]
        .contains(&dir)
            || dir.ends_with("Tests")
    }) || file == "conftest.py"
        || file.starts_with("test_")
        || ["_test.", ".test.", "_spec.", ".spec."]
            .iter()
            .any(|mark| file.contains(mark))
}

/// The content hash at `path`, following links; `None` when there is nothing to read there.
fn hash(path: &Path) -> io::Result<Option<String>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    // A pipe or device is never opened: reading one could block for ever.
    if !meta.is_file() {
        return Ok(Some("not a file".to_owned()));
    }
    let mut digest = Sha256::new();
    if path.file_name().is_some_and(|name| name == "package.json") {
        // Dependencies may change with the work; what the package's tasks run may not.
        let bytes = std::fs::read(path)?;
        match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(package) => digest.update(package["scripts"].to_string()),
            Err(_) => digest.update(&bytes),
        }
    } else {
        let mut file = std::fs::File::open(path)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            match file.read(&mut buf)? {
                0 => break,
                n => digest.update(&buf[..n]),
            }
        }
    }
    Ok(Some(
        digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    ))
}

/// The pinned files whose content differs from when the check was frozen.
pub fn changed_pins(check: &Check, root: &Path) -> Vec<String> {
    check
        .pinned
        .iter()
        .filter(|pin| hash(&root.join(&pin.path)).ok().as_ref() != Some(&pin.sha256))
        .map(|pin| pin.path.clone())
        .collect()
}

/// Run the frozen check in `root` with exactly `env`. When a pinned file changed, nothing is
/// run. `started` is told the check's process group before the check is waited on.
pub async fn run(
    check: &Check,
    root: &Path,
    env: &[(OsString, OsString)],
    redactor: &Arc<Redactor>,
    started: impl AsyncFnOnce(u32),
    cancel: impl Future<Output = ()>,
) -> Verification {
    let changed = changed_pins(check, root);
    if !changed.is_empty() {
        let mut v = Verification::not_run(
            Status::Unverified,
            "files that define the check changed since it was frozen, so it was not run",
        );
        v.changed_pins = changed;
        return v;
    }
    let start = Instant::now();
    let spawned = crate::process::shell()
        .and_then(|shell| command(&shell, &["-c", &check.command], root, env))
        .and_then(|mut command| {
            command.stdin(std::process::Stdio::null());
            crate::process::start(command)
        });
    let (mut child, guard) = match spawned {
        Ok(started) => started,
        Err(e) => {
            return Verification::not_run(
                Status::Unverified,
                format!("the check could not start: {e}"),
            );
        }
    };
    // Both streams drain while the check runs, so a chatty check never blocks on a full pipe.
    let streams = [
        ("stdout", tokio::spawn(tail(child.stdout.take()))),
        ("stderr", tokio::spawn(tail(child.stderr.take()))),
    ];
    started(guard.id()).await;
    let (status, reason, exit_code) = tokio::select! {
        ended = child.wait() => match ended {
            Ok(s) if s.success() => (Status::Passed, "the check exited 0".to_owned(), s.code()),
            // The shell reports a command it could not find or execute this way.
            Ok(s) if matches!(s.code(), Some(126 | 127)) => (
                Status::Unverified,
                "the check's command could not be run".to_owned(),
                s.code(),
            ),
            Ok(s) => (
                Status::Failed,
                s.code().map_or("the check was killed by a signal".to_owned(), |c| {
                    format!("the check exited {c}")
                }),
                s.code(),
            ),
            Err(e) => (Status::Unverified, format!("the check was lost: {e}"), None),
        },
        () = tokio::time::sleep(Duration::from_secs(check.timeout_secs)) => (
            Status::TimedOut,
            format!("the check ran past its {} s limit", check.timeout_secs),
            None,
        ),
        () = cancel => (Status::Cancelled, "the check was cancelled".to_owned(), None),
    };
    let duration_ms = start.elapsed().as_millis() as u64;
    // Whatever the check left running goes with it; it would also hold the pipes open.
    guard.stop(Duration::ZERO, Duration::from_secs(1)).await;
    let mut output = String::new();
    for (name, mut stream) in streams {
        match tokio::time::timeout(Duration::from_secs(1), &mut stream).await {
            Ok(Ok(bytes)) if !bytes.is_empty() => {
                output.push_str(&format!(
                    "--- {name}\n{}\n",
                    String::from_utf8_lossy(&bytes)
                ));
            }
            Ok(_) => {}
            // A process that left the group still holds the pipe; its output is not waited for.
            Err(_) => stream.abort(),
        }
    }
    let clean = redactor.all(&output).text;
    let mut cut = clean.len().saturating_sub(REPORT);
    while !clean.is_char_boundary(cut) {
        cut += 1;
    }
    Verification {
        status,
        reason,
        exit_code,
        output: clean[cut..].to_owned(),
        changed_pins: Vec::new(),
        duration_ms,
        environment: tokio::task::spawn_blocking(here).await.ok().flatten(),
    }
}

/// Read a stream to its end, keeping about its last `KEEP_RAW` bytes.
async fn tail(stream: Option<impl AsyncRead + Unpin>) -> Vec<u8> {
    let Some(mut stream) = stream else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let mut truncated = false;
    while let Ok(n) = stream.read(&mut buf).await {
        if n == 0 {
            break;
        }
        kept.extend_from_slice(&buf[..n]);
        if kept.len() > KEEP_RAW * 2 {
            kept.drain(..kept.len() - KEEP_RAW);
            truncated = true;
        }
    }
    if truncated {
        // The cut may have split a secret; its remainder would no longer be recognized.
        let cut = kept.iter().position(u8::is_ascii_whitespace);
        kept.drain(..cut.unwrap_or(kept.len()));
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "sk-synthetic-marker-1234567890";

    async fn go(root: &Path, command: &str, secs: u64) -> Verification {
        let check = freeze(command, Duration::from_secs(secs), root).unwrap();
        rerun(&check, root).await
    }

    async fn rerun(check: &Check, root: &Path) -> Verification {
        let redactor = Redactor::new([SECRET.to_owned()]);
        let env = crate::process::base_env();
        let never = std::future::pending();
        run(check, root, &env, &redactor, async |_| {}, never).await
    }

    #[tokio::test]
    async fn check_outcomes_are_told_apart_and_output_is_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(go(root, "true", 5).await.status, Status::Passed);
        let failed = go(root, &format!("echo leaked {SECRET} >&2; exit 4"), 5).await;
        assert_eq!((failed.status, failed.exit_code), (Status::Failed, Some(4)));
        assert!(failed.output.contains("leaked") && !failed.output.contains(SECRET));
        assert_eq!(go(root, "sleep 30", 1).await.status, Status::TimedOut);
        let missing = go(root, "no-such-program-here", 5).await;
        assert_eq!(missing.status, Status::Unverified);

        let check = freeze("sleep 30", Duration::from_secs(30), root).unwrap();
        let (env, redactor) = (crate::process::base_env(), Redactor::new([]));
        let soon = tokio::time::sleep(Duration::from_millis(200));
        let cancelled = run(&check, root, &env, &redactor, async |_| {}, soon).await;
        assert_eq!(cancelled.status, Status::Cancelled);

        // A large output neither blocks the check nor is reported whole.
        let big = go(root, "head -c 2000000 /dev/zero | tr '\\0' x; exit 1", 10).await;
        assert_eq!(big.status, Status::Failed);
        assert!(big.output.len() <= REPORT);
        // A process the check leaves behind neither delays the result nor outlives it.
        let stays = "(while :; do echo x >>beat; sleep 0.1; done) & exit 0";
        let left = go(root, stays, 20).await;
        assert_eq!(left.status, Status::Passed);
        assert!(left.duration_ms < 10_000);
        let beats = || std::fs::metadata(root.join("beat")).map_or(0, |beat| beat.len());
        let then = beats();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(beats(), then, "the check's child is still alive");
    }

    #[tokio::test]
    async fn a_check_the_agent_changed_is_not_run_but_its_product_may_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
        git_cow::git(root, &["init", "-q"]).unwrap();
        for d in ["ci", "tests"] {
            std::fs::create_dir(root.join(d)).unwrap();
        }
        write("ci/check.sh", "touch ran; grep -q ok out.txt\n");
        write("ci/other.sh", "exit 0\n");
        write("tests/a.txt", "strict");
        write(
            "package.json",
            r#"{"scripts":{"test":"false"},"dependencies":{}}"#,
        );
        let link = |to: &str| {
            #[cfg(unix)]
            std::os::unix::fs::symlink(to, root.join("ci/link.sh")).unwrap();
            // Not every user of Windows may make one.
            #[cfg(windows)]
            write("ci/link.sh", &format!("exec sh ci/{to}\n"));
        };
        link("check.sh");
        let command = "CI=1 bash -e ci/check.sh && sh ./ci/link.sh && cat out.txt || ./new.sh; npm test; sh /etc/x.sh";
        let check = freeze(command, Duration::from_secs(5), root).unwrap();
        let pinned: Vec<_> = check.pinned.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            pinned,
            [
                "ci/check.sh",
                "ci/link.sh",
                "new.sh",
                "package.json",
                "tests/a.txt"
            ]
        );

        // The work itself, a dependency and a new test do not touch the check.
        write("out.txt", "ok");
        write("tests/b.txt", "new");
        write(
            "package.json",
            r#"{"scripts":{"test":"false"},"dependencies":{"x":"1"}}"#,
        );
        assert!(changed_pins(&check, root).is_empty());

        write("package.json", r#"{"scripts":{"test":"true"}}"#);
        write("new.sh", "exit 0\n");
        std::fs::remove_file(root.join("tests/a.txt")).unwrap();
        std::fs::remove_file(root.join("ci/link.sh")).unwrap();
        link("other.sh");
        let v = rerun(&check, root).await;
        assert_eq!(v.status, Status::Unverified);
        assert_eq!(
            v.changed_pins,
            ["ci/link.sh", "new.sh", "package.json", "tests/a.txt"]
        );
        assert!(!root.join("ran").exists());
    }
}
