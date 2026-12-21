//! Processes the Worker starts: a clean environment, their own process group, and a staged stop.
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

/// Variables any child may see from its parent's environment. Everything else, including
/// host-agent markers such as `CLAUDE_CODE_ENTRYPOINT` and credentials, is dropped.
pub const BASE_ENV: &[&str] = &[
    "HOME", "USER", "LOGNAME", "SHELL", "PATH", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TERM",
    "TZ",
];

/// The environment a harness starts with: the allowed variables from `from`, the names in
/// `pass` (such as the credential variable its own configuration names), and the run marker.
pub fn clean_env(
    from: impl IntoIterator<Item = (OsString, OsString)>,
    pass: &[String],
    run_marker: &str,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<_> = from
        .into_iter()
        .filter(|(k, _)| {
            k.to_str()
                .is_some_and(|k| BASE_ENV.contains(&k) || pass.iter().any(|p| p == k))
        })
        .collect();
    env.push(("SEI_CLI_RUN".into(), run_marker.into()));
    env
}

/// The base variables of this process's environment, for a child that needs no credentials.
pub fn base_env() -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| k.to_str().is_some_and(|k| BASE_ENV.contains(&k)))
        .collect()
}

/// What this process was given besides the base variables. For a Worker, the variables an
/// Owner approved for its project.
pub fn granted() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().filter_map(|(k, v)| {
        let (k, v) = (k.into_string().ok()?, v.into_string().ok()?);
        (!BASE_ENV.contains(&k.as_str())).then_some((k, v))
    })
}

/// A piped command in its own process group with exactly `env`. The child dies with its handle.
pub fn command(program: &Path, args: &[&str], cwd: &Path, env: &[(OsString, OsString)]) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    command
}

/// Ask a process group to stop, then kill whatever is left after `grace`.
pub async fn stop_group(pid: u32, grace: Duration) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    let group = Pid::from_raw(raw);
    if killpg(group, Signal::SIGTERM).is_err() {
        return;
    }
    let deadline = tokio::time::Instant::now() + grace;
    while tokio::time::Instant::now() < deadline {
        // Signal 0 only checks that some member of the group still exists.
        if killpg(group, None).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = killpg(group, Signal::SIGKILL);
}

/// Whether any process of the group is still alive.
pub fn group_alive(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(|raw| killpg(Pid::from_raw(raw), None).is_ok())
}
