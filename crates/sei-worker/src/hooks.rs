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
    pub hooks: Hooks,
    #[serde(default)]
    pub services: Vec<Service>,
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
    pub stop_on_settle: bool,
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
}

/// Long-running processes by workspace: services and background hooks.
#[derive(Default)]
pub struct Running {
    groups: Mutex<HashMap<String, Vec<Tracked>>>,
}

impl Running {
    async fn track(&self, workspace: &str, name: String, leader: Child, stop_on_settle: bool) {
        self.groups
            .lock()
            .await
            .entry(workspace.to_owned())
            .or_default()
            .push(Tracked {
                name,
                leader,
                stop_on_settle,
            });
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
