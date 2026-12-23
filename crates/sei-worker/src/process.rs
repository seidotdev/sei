//! Processes the Worker starts: a clean environment, their own process group, and a staged stop.
use crate::sandbox::Sandbox;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};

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
/// `PATH` also gets the directories vendors install into, last, because a daemon started from
/// the desktop or a service manager has none of the user's shell setup.
pub fn base_env() -> Vec<(OsString, OsString)> {
    let mut env: Vec<_> = std::env::vars_os()
        .filter(|(k, _)| k != "PATH" && k.to_str().is_some_and(|k| BASE_ENV.contains(&k)))
        .collect();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<_> = std::env::split_paths(&path).collect();
    let usual = std::env::home_dir()
        .map(|home| home.join(".local/bin"))
        .into_iter()
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(Into::into));
    for dir in usual {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    // Only a directory name with a colon cannot be joined, and `PATH` cannot hold one.
    env.push(("PATH".into(), std::env::join_paths(dirs).unwrap_or(path)));
    env
}

/// What this process was given besides the base variables. For a Worker, the variables an
/// Owner approved for its project.
pub fn granted() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os().filter_map(|(k, v)| {
        let (k, v) = (k.into_string().ok()?, v.into_string().ok()?);
        (!BASE_ENV.contains(&k.as_str())).then_some((k, v))
    })
}

/// What `program` is started through, so that work running out of memory ends alone.
///
/// On Linux each command gets its own cgroup scope below the machine's memory and task limits,
/// and the kernel picks it before the daemon, the Workers and other commands when memory runs
/// out. Where there is no systemd user manager, only the second holds. macOS has neither.
/// It becomes `program` under the same process ID.
pub fn scoped(program: impl AsRef<OsStr>) -> Command {
    #[cfg(target_os = "linux")]
    {
        static SCOPE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        linux::command(SCOPE.get_or_init(linux::scope), program.as_ref())
    }
    #[cfg(not(target_os = "linux"))]
    Command::new(program)
}

/// What `program` is started through in `cwd`: as [`scoped`], and inside the sandbox when `cwd`
/// is in one. Nothing may start a program there in another way.
pub fn confined(program: impl AsRef<OsStr>, cwd: &Path) -> io::Result<Command> {
    let mut command = match Sandbox::of(cwd)? {
        None => scoped(program),
        Some(sandbox) => {
            let line = sandbox.prefix(program.as_ref(), &cwd.canonicalize()?)?;
            let mut command = scoped(&line[0]);
            command.args(&line[1..]);
            command
        }
    };
    command.current_dir(cwd);
    Ok(command)
}

/// Git in `dir` with only the base environment: no credentials, and no `GIT_DIR`-style variables
/// to redirect it. In a sandbox it runs inside, because the repository's own settings name
/// programs that Git starts.
pub fn git(dir: &Path) -> io::Result<std::process::Command> {
    let mut git = match Sandbox::of(dir)? {
        None => std::process::Command::new("git"),
        Some(sandbox) => {
            let line = sandbox.prefix("git".as_ref(), &dir.canonicalize()?)?;
            let mut git = std::process::Command::new(&line[0]);
            git.args(&line[1..]).current_dir(dir);
            git
        }
    };
    git.env_clear().envs(base_env()).arg("-C").arg(dir);
    Ok(git)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Command, OsStr, Stdio};
    use std::os::unix::fs::MetadataExt;

    /// Left for everything else on the machine; half of a small one.
    const RESERVED: u64 = 4 << 30;
    /// Raising one's own score needs no privilege. The user manager's address was only for
    /// `systemd-run`.
    const BECOME: &str = "unset XDG_RUNTIME_DIR; echo 300 >/proc/self/oom_score_adj; exec \"$@\"";

    pub fn command(scope: &[String], program: &OsStr) -> Command {
        let mut command = Command::new("/usr/bin/env");
        command
            .args(scope)
            .args(["/bin/sh", "-c", BECOME, "sh"])
            .arg(program);
        command
    }

    /// The arguments that open a scope, or none when that does not work here.
    pub fn scope() -> Vec<String> {
        let total = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| text.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map(|kib| kib * 1024);
        let opened = total.and_then(|total| {
            open(total.saturating_sub(RESERVED).max(total / 2), &[]).filter(|scope| works(scope))
        });
        if opened.is_none() {
            eprintln!("sei: no systemd user manager, so commands run without a memory limit");
        }
        opened.unwrap_or_default()
    }

    pub fn open(max: u64, more: &[&str]) -> Option<Vec<String>> {
        let user = std::fs::metadata("/proc/self").ok()?.uid();
        let mut scope = vec![format!("XDG_RUNTIME_DIR=/run/user/{user}")];
        scope.extend(
            [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                // Without these it rewrites `$` in the command and logs the command itself.
                "--expand-environment=no",
                "--description=Sei command",
            ]
            .map(String::from),
        );
        let high = format!("MemoryHigh={}", max / 10 * 9);
        let max = format!("MemoryMax={max}");
        for property in [&*high, &max, "TasksMax=25%", "OOMPolicy=stop"]
            .iter()
            .chain(more)
        {
            scope.push(format!("--property={property}"));
        }
        scope.push("--".into());
        Some(scope)
    }

    pub fn works(scope: &[String]) -> bool {
        std::process::Command::new("/usr/bin/env")
            .args(scope)
            .arg("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// A piped command in its own process group with exactly `env`. The child dies with its handle.
pub fn command(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    env: &[(OsString, OsString)],
) -> io::Result<Command> {
    let mut command = confined(program, cwd)?;
    command
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    Ok(command)
}

/// Waits for its stdin to close, then stops the process group it is in, itself last. It signals
/// "my own group", never a number, so it can only reach the group it was put in.
const GUARD: &str = "trap '' TERM HUP INT; read -r _; kill -TERM 0; /bin/sleep 2; kill -KILL 0";

/// A process group this process owns, with a guard process as one of its members.
///
/// The guard stays until the end, so the group's ID cannot be given to another group, even
/// after the process that led it is gone: signalling the ID always reaches this group. If the
/// owner dies or drops this, the guard's stdin closes and it stops the group from within.
///
/// A member that moves to its own session or group leaves the guard's reach.
#[derive(Debug)]
pub struct Guard {
    group: Pid,
    guard: Child,
}

impl Guard {
    /// Guard the group `leader` was started to lead. `leader` must not have been waited on.
    pub fn new(leader: &Child) -> io::Result<Self> {
        let group = leader
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or_else(|| io::Error::other("the process is already gone"))?;
        let guard = Command::new("/bin/sh")
            .args(["-c", GUARD])
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(group)
            .spawn();
        let group = Pid::from_raw(group);
        match guard {
            Ok(guard) => Ok(Self { group, guard }),
            Err(e) => {
                // The leader was not waited on, so the ID is still its group's.
                let _ = killpg(group, Signal::SIGKILL);
                Err(e)
            }
        }
    }

    pub fn id(&self) -> u32 {
        self.group.as_raw() as u32
    }

    /// Wait up to `leave` for the members to go by themselves, ask those left to stop, and
    /// kill whatever remains after `grace`.
    pub async fn stop(mut self, leave: Duration, grace: Duration) {
        if !self.empty_within(leave).await {
            let _ = killpg(self.group, Signal::SIGTERM);
            self.empty_within(grace).await;
        }
        let _ = killpg(self.group, Signal::SIGKILL);
        // Only now may the ID be used again.
        let _ = self.guard.wait().await;
    }

    async fn empty_within(&self, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if self.others().await.is_ok_and(|n| n == 0) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Running members besides the guard.
    async fn others(&self) -> io::Result<usize> {
        let out = Command::new("ps")
            .args(["-A", "-o", "pid=,pgid=,stat="])
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Err(io::Error::other("ps failed"));
        }
        let guard = self.guard.id().map(|id| id.to_string());
        let group = self.group.to_string();
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| {
                let mut fields = line.split_whitespace();
                let (pid, pgid, stat) = (fields.next(), fields.next(), fields.next());
                pgid == Some(&group)
                    && pid != guard.as_deref()
                    && !stat.is_some_and(|s| s.starts_with('Z'))
            })
            .count())
    }
}

/// Wait until no process is in the group, and say whether that was seen. It only looks: the ID
/// may no longer be the caller's, which can make the answer `false`, never `true`, wrongly.
pub async fn gone_within(group: u32, limit: Duration) -> bool {
    let Ok(group) = i32::try_from(group).map(Pid::from_raw) else {
        return false;
    };
    let deadline = tokio::time::Instant::now() + limit;
    while killpg(group, None) != Err(nix::errno::Errno::ESRCH) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A group whose leader has exited and been reaped, leaving a `sleep` that ignores nothing.
    async fn leaderless(dir: &Path) -> (Guard, u32) {
        let env = base_env();
        let script = "sleep 60 >/dev/null 2>&1 & echo $! > pid";
        let mut leader = command(Path::new("/bin/sh"), &["-c", script], dir, &env)
            .unwrap()
            .spawn()
            .unwrap();
        let guard = Guard::new(&leader).unwrap();
        leader.wait().await.unwrap();
        let left = std::fs::read_to_string(dir.join("pid")).unwrap();
        let left = left.trim().parse().unwrap();
        assert!(alive(left));
        (guard, left)
    }

    fn alive(pid: u32) -> bool {
        nix::sys::signal::kill(Pid::from_raw(pid as i32), None).is_ok()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_command_out_of_memory_ends_alone_in_its_own_scope() {
        let dir = tempfile::tempdir().unwrap();
        let run = |mut command: Command, script: &'static str| {
            let work = dir.path().to_owned();
            async move {
                command
                    .args(["-c", script])
                    .current_dir(work)
                    .env_clear()
                    .envs(base_env())
                    .output()
                    .await
                    .unwrap()
            }
        };
        let text = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).into_owned();
        // With or without systemd, it is picked before this process. A score only ever goes up.
        let own = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        let score = own.trim().parse::<i32>().unwrap().max(300);
        let script = "cat /proc/self/oom_score_adj; echo \"[$XDG_RUNTIME_DIR]\"; test $$ -gt 0";
        let out = run(scoped("sh"), script).await;
        assert_eq!(text(&out), format!("{score}\n[]\n"));
        // `$$` reached the shell as written.
        assert!(out.status.success());
        let small = linux::open(64 << 20, &["MemorySwapMax=0"]).unwrap();
        if !linux::works(&small) {
            eprintln!("no systemd user manager here: the memory limit was not tested");
            return;
        }
        let beside = tokio::spawn(run(scoped("sh"), "sleep 3; cat /proc/self/cgroup"));
        let hog = linux::command(&small, OsStr::new("sh"));
        // A fixed amount, and none of it is captured: this process has no limit of its own.
        let script = "python3 -c 'x = bytearray(256 << 20)' && echo survived";
        let hog = run(hog, script).await;
        assert!(!text(&hog).contains("survived"));
        let beside = beside.await.unwrap();
        assert!(beside.status.success());
        let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        assert!(text(&beside).contains(".scope") && text(&beside) != mine);
    }

    #[tokio::test]
    async fn a_group_whose_leader_is_gone_is_stopped_by_its_owner_or_when_the_owner_dies() {
        let dir = tempfile::tempdir().unwrap();
        let (guard, left) = leaderless(dir.path()).await;
        let id = guard.id();
        guard.stop(Duration::ZERO, Duration::from_secs(5)).await;
        assert!(gone_within(id, Duration::from_secs(2)).await);
        assert!(!alive(left));

        // The owner's death closes the guard's stdin, as dropping it does.
        let (guard, left) = leaderless(dir.path()).await;
        let id = guard.id();
        assert!(!gone_within(id, Duration::from_millis(100)).await);
        drop(guard);
        assert!(gone_within(id, Duration::from_secs(5)).await);
        assert!(!alive(left));
    }
}
