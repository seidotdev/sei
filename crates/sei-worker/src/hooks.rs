//! Repository hooks and services from `sei.json`. The caller parses the bytes the Owner
//! approved; nothing here reads the repository's configuration from disk.
use crate::process::{base_env, stop_group};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io, path::Path, process::Stdio, time::Duration};
use tokio::{
    process::{Child, Command},
    sync::Mutex,
};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoConfig {
    #[serde(default)]
    pub worktree: WorktreeConfig,
    /// Paths read from the approved `copyInclude` lists; filled by the caller, never parsed.
    #[serde(skip)]
    pub include: Vec<String>,
    #[serde(default)]
    pub hooks: Hooks,
    #[serde(default)]
    pub services: Vec<Service>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeConfig {
    #[serde(default)]
    pub shared_paths: Vec<String>,
    #[serde(default)]
    pub copy_include: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hooks {
    #[serde(default)]
    pub setup: Vec<Hook>,
    #[serde(default)]
    pub on_settle: Vec<Hook>,
    #[serde(default)]
    pub teardown: Vec<Hook>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Hook {
    pub cmd: String,
    /// Run in the background, tracked like a service until the workspace is archived.
    #[serde(default, rename = "async")]
    pub background: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Service {
    pub name: String,
    pub cmd: String,
    #[serde(default)]
    pub preview_url: Option<String>,
    #[serde(default)]
    pub auto_open_preview: bool,
    #[serde(default)]
    pub stop_on_settle: bool,
}

impl Service {
    /// The preview address, only when it is plain HTTP(S) on this machine's loopback: a
    /// repository cannot point the Deck's browser at another host.
    pub fn preview(&self) -> Option<&str> {
        let url = self.preview_url.as_deref()?;
        let rest = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))?;
        let authority = rest.split(['/', '?', '#']).next()?;
        let (host, port) = match authority.rfind(':') {
            Some(i) if !authority[i..].contains(']') => {
                (&authority[..i], Some(&authority[i + 1..]))
            }
            _ => (authority, None),
        };
        if let Some(port) = port {
            port.parse::<u16>().ok()?;
        }
        matches!(host, "localhost" | "127.0.0.1" | "[::1]").then_some(url)
    }
}

impl RepoConfig {
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct HookRun {
    pub cmd: String,
    /// Exit code; `None` when it timed out, was killed or runs in the background.
    pub code: Option<i32>,
    pub timed_out: bool,
}

fn command(cmd: &str, cwd: &Path) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", cmd])
        .current_dir(cwd)
        // Repository commands get no credentials from the daemon's environment.
        .env_clear()
        .envs(base_env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own group, so stopping it also stops everything it started.
        .process_group(0);
    command
}

struct Tracked {
    name: String,
    /// Never reaped before it is stopped: an unreaped leader keeps its process group ID from
    /// being reused, so stopping can never signal an unrelated group.
    leader: Child,
    stop_on_settle: bool,
    /// The leader's start time, which tells it apart from a later process given its PID.
    started: Option<String>,
}

/// A process's start time as `ps` reports it, `None` when it is gone.
fn start_time(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

#[derive(Serialize, Deserialize)]
struct Orphan {
    pid: u32,
    started: String,
}

/// Stop the process groups a daemon that died left in `ledger`: services and background
/// hooks it could not stop. A group is signalled only while its leader still has the
/// recorded start time, so a reused PID is never touched. Returns the PIDs stopped.
pub async fn reap_orphans(ledger: &Path) -> Vec<u32> {
    let orphans: Vec<Orphan> = std::fs::read(ledger)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut stopped = Vec::new();
    for orphan in orphans {
        if start_time(orphan.pid).as_deref() == Some(orphan.started.as_str()) {
            stop_group(orphan.pid, Duration::from_secs(2)).await;
            stopped.push(orphan.pid);
        }
    }
    let _ = std::fs::remove_file(ledger);
    stopped
}

/// Long-running processes by workspace: services and background hooks.
#[derive(Default)]
pub struct Running {
    groups: Mutex<HashMap<String, Vec<Tracked>>>,
    /// Where the running groups are listed for the next daemon, if this one dies.
    ledger: Option<std::path::PathBuf>,
}

impl Running {
    pub fn with_ledger(ledger: std::path::PathBuf) -> Self {
        Self {
            groups: Mutex::default(),
            ledger: Some(ledger),
        }
    }

    /// Rewrite the ledger from the tracked groups: a fresh private file renamed into place.
    fn save(&self, groups: &HashMap<String, Vec<Tracked>>) {
        let Some(ledger) = &self.ledger else { return };
        let list: Vec<Orphan> = groups
            .values()
            .flatten()
            .filter_map(|t| {
                Some(Orphan {
                    pid: t.leader.id()?,
                    started: t.started.clone()?,
                })
            })
            .collect();
        let write = || -> io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(dir) = ledger.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let temp = ledger.with_extension("tmp");
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)?;
            f.write_all(&serde_json::to_vec(&list).map_err(io::Error::other)?)?;
            f.sync_all()?;
            std::fs::rename(&temp, ledger)
        };
        // shortcut: a failed write only loses orphan cleanup after a crash; log once a
        // diagnostic log exists.
        let _ = write();
    }

    async fn track(&self, workspace: &str, name: String, leader: Child, stop_on_settle: bool) {
        let started = leader.id().and_then(start_time);
        let mut groups = self.groups.lock().await;
        groups
            .entry(workspace.to_owned())
            .or_default()
            .push(Tracked {
                name,
                leader,
                stop_on_settle,
                started,
            });
        self.save(&groups);
    }

    /// Run hooks in order. A foreground hook that fails or times out stops the rest.
    pub async fn run_hooks(
        &self,
        workspace: &str,
        hooks: &[Hook],
        cwd: &Path,
        timeout: Duration,
    ) -> io::Result<Vec<HookRun>> {
        let mut runs = Vec::new();
        for hook in hooks {
            let mut child = command(&hook.cmd, cwd).spawn()?;
            let pid = child.id().unwrap_or_default();
            if hook.background {
                self.track(workspace, format!("hook: {}", hook.cmd), child, false)
                    .await;
                runs.push(HookRun {
                    cmd: hook.cmd.clone(),
                    code: None,
                    timed_out: false,
                });
                continue;
            }
            let run = match tokio::time::timeout(timeout, child.wait()).await {
                Ok(status) => HookRun {
                    cmd: hook.cmd.clone(),
                    code: status?.code(),
                    timed_out: false,
                },
                Err(_) => {
                    stop_group(pid, Duration::from_secs(2)).await;
                    let _ = child.wait().await;
                    HookRun {
                        cmd: hook.cmd.clone(),
                        code: None,
                        timed_out: true,
                    }
                }
            };
            let failed = run.code != Some(0);
            runs.push(run);
            if failed {
                break;
            }
        }
        Ok(runs)
    }

    pub async fn start_services(
        &self,
        workspace: &str,
        services: &[Service],
        cwd: &Path,
    ) -> io::Result<()> {
        for service in services {
            let child = command(&service.cmd, cwd).spawn()?;
            self.track(
                workspace,
                service.name.clone(),
                child,
                service.stop_on_settle,
            )
            .await;
        }
        Ok(())
    }

    /// Stop a workspace's processes: only those marked stop-on-settle, or all of them.
    pub async fn stop(&self, workspace: &str, settle_only: bool) -> Vec<String> {
        let stopping: Vec<Tracked> = {
            let mut groups = self.groups.lock().await;
            let Some(list) = groups.get_mut(workspace) else {
                return Vec::new();
            };
            let (stop, keep): (Vec<_>, Vec<_>) = list
                .drain(..)
                .partition(|t| !settle_only || t.stop_on_settle);
            *list = keep;
            self.save(&groups);
            stop
        };
        let mut names = Vec::new();
        for mut tracked in stopping {
            if let Some(pid) = tracked.leader.id() {
                stop_group(pid, Duration::from_secs(2)).await;
            }
            let _ = tracked.leader.wait().await;
            names.push(tracked.name);
        }
        names
    }

    /// Stop every workspace's processes, for daemon shutdown.
    pub async fn stop_all(&self) {
        let workspaces: Vec<String> = self.groups.lock().await.keys().cloned().collect();
        for workspace in workspaces {
            self.stop(&workspace, false).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repository_hooks_get_no_credentials_from_the_daemon() {
        // Cargo sets this for the test process; it stands in for a credential in the daemon's
        // environment.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let dir = tempfile::tempdir().unwrap();
        let hook = Hook {
            cmd: "env > env.txt".into(),
            background: false,
        };
        let runs = Running::default()
            .run_hooks("w", &[hook], dir.path(), Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(runs[0].code, Some(0));
        let env = std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
        assert!(
            env.contains("PATH=") && !env.contains("CARGO_MANIFEST_DIR"),
            "{env}"
        );
    }
}

#[cfg(test)]
mod preview_tests {
    use super::Service;

    #[test]
    fn previews_open_only_on_loopback() {
        let at = |url: &str| {
            Service {
                name: "web".into(),
                cmd: "x".into(),
                preview_url: Some(url.into()),
                auto_open_preview: false,
                stop_on_settle: false,
            }
            .preview()
            .is_some()
        };
        for ok in [
            "http://localhost:3000",
            "https://127.0.0.1/app",
            "http://[::1]",
            "http://[::1]:8080/x",
        ] {
            assert!(at(ok), "{ok}");
        }
        for bad in [
            "http://example.com",
            "http://localhost.evil.test:3000",
            "http://evil.test@localhost:3000",
            "http://localhost:99999",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://169.254.169.254/",
        ] {
            assert!(!at(bad), "{bad}");
        }
    }
}
