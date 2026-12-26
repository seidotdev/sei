//! Processes the Worker starts: a clean environment, their own process group, and a staged stop.
use crate::sandbox::Sandbox;
use nix::{
    sys::signal::{Signal, kill, killpg},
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
    scoped_in(None, program)
}

fn scoped_in(slice: Option<String>, program: impl AsRef<OsStr>) -> Command {
    #[cfg(target_os = "linux")]
    {
        static SCOPE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        let scope = SCOPE.get_or_init(linux::scope);
        match (slice, scope.split_last()) {
            (Some(slice), Some((end, scope))) => {
                let slice = [format!("--slice={slice}"), end.clone()];
                linux::command(&[scope, &slice].concat(), program.as_ref())
            }
            _ => linux::command(scope, program.as_ref()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = slice;
        Command::new(program)
    }
}

/// Keep all that runs in `slice` together below these limits. It is an error when that does not
/// hold here.
pub fn limit(slice: &str, cpus: Option<u32>, memory: Option<u64>) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return linux::limit(slice, cpus, memory);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (slice, cpus, memory);
        Err(io::Error::other("only Linux can limit what a Worker uses"))
    }
}

/// What `program` is started through in `cwd`: as [`scoped`], and inside the sandbox when `cwd`
/// is in one. Nothing may start a program there in another way.
pub fn confined(program: impl AsRef<OsStr>, cwd: &Path) -> io::Result<Command> {
    let mut command = match Sandbox::of(cwd)? {
        None => scoped(program),
        Some(sandbox) => {
            let line = sandbox.prefix(program.as_ref(), &cwd.canonicalize()?)?;
            let mut command = scoped_in(sandbox.limits()?.slice, &line[0]);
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
    /// Raising one's own score needs no privilege, and some machines start Sei with a higher one,
    /// which must stay. The user manager's address was only for `systemd-run`.
    const BECOME: &str = "unset XDG_RUNTIME_DIR; { (read s </proc/self/oom_score_adj; \
        test \"$s\" -ge 300) || echo 300 >/proc/self/oom_score_adj; } 2>/dev/null; exec \"$@\"";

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

    pub fn limit(slice: &str, cpus: Option<u32>, memory: Option<u64>) -> std::io::Result<()> {
        let no = |why: String| std::io::Error::other(format!("cannot limit this Worker: {why}"));
        let user = std::fs::metadata("/proc/self")?.uid();
        let run = |line: &[&str]| {
            let out = std::process::Command::new(line[0])
                .args(&line[1..])
                .env("XDG_RUNTIME_DIR", format!("/run/user/{user}"))
                .stdin(Stdio::null())
                .output()?;
            match out.status.success() {
                true => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
                false => Err(no(String::from_utf8_lossy(&out.stderr).trim().into())),
            }
        };
        let share = cpus.map_or("CPUQuota=".into(), |n| {
            format!("CPUQuota={}%", u64::from(n) * 100)
        });
        let most = memory.map_or("infinity".into(), |bytes| bytes.to_string());
        let most = format!("MemoryMax={most}");
        let swap = memory.map_or("MemorySwapMax=infinity", |_| "MemorySwapMax=0");
        let set = ["systemctl", "--user", "--runtime", "set-property", slice];
        run(&[&set[..], &[&share, &most, swap]].concat())?;
        // A user manager may take a limit that it has no say in.
        let of = "d=/sys/fs/cgroup$(dirname \"$(sed -n 's/^0:://p' /proc/self/cgroup)\"); \
                  for f in cpu memory; do cat \"$d/$f.max\" 2>/dev/null || echo max; done";
        let slice = format!("--slice={slice}");
        let look = ["systemd-run", "--user", "--scope", "--quiet", "--collect"];
        let shell = ["--expand-environment=no", &slice, "--", "sh", "-c", of];
        let held = run(&[&look[..], &shell].concat())?;
        let held: Vec<bool> = held.lines().map(|line| !line.starts_with("max")).collect();
        let asked = [("processors", cpus.is_some()), ("memory", memory.is_some())];
        for (at, (what, asked)) in asked.into_iter().enumerate() {
            if asked && held.get(at) != Some(&true) {
                return Err(no(format!("systemd has no say over {what} here")));
            }
        }
        Ok(())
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

    /// Whether the group still has a member that runs.
    pub async fn is_needed(&self) -> bool {
        self.others().await.is_ok_and(|n| n > 0)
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

/// Whether a process has this ID, whoever's it is.
pub fn is_there(pid: u32) -> bool {
    i32::try_from(pid)
        .is_ok_and(|pid| pid > 0 && kill(Pid::from_raw(pid), None) != Err(nix::errno::Errno::ESRCH))
}

/// Remove a temporary directory that this one command, Worker or check had to itself, and end
/// what still uses it: a helper that moved to a session of its own is in no group that Sei knows.
pub async fn clear(dir: &Path) -> io::Result<()> {
    for look in 0..30 {
        let found = using(dir).await?;
        if found.is_empty() {
            break;
        }
        let signal = match look {
            0 => Some(Signal::SIGTERM),
            20.. => Some(Signal::SIGKILL),
            _ => None,
        };
        for pid in found {
            let _ = kill(Pid::from_raw(pid), signal);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::fs::remove_dir_all(dir).await
}

/// The processes that were given `dir`, or a directory in it, as their temporary directory. Never
/// this one.
/// shortcut: macOS hides the environment of its own programs, so a detached `sleep` is not found.
async fn using(dir: &Path) -> io::Result<Vec<i32>> {
    // Every path is in "/" and in "".
    if !dir.is_absolute() || dir.file_name().is_none() {
        return Ok(Vec::new());
    }
    let own = std::process::id().cast_signed();
    let mut found = given(dir).await?;
    found.retain(|pid| *pid > 1 && *pid != own);
    Ok(found)
}

#[cfg(target_os = "linux")]
async fn given(dir: &Path) -> io::Result<Vec<i32>> {
    use std::os::unix::ffi::OsStrExt;
    let its = |pid: &i32| {
        // It may be gone by now, or another user's.
        let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        (env.split(|b| *b == 0))
            .filter_map(|pair| pair.strip_prefix(b"TMPDIR="))
            .any(|tmp| Path::new(OsStr::from_bytes(tmp)).starts_with(dir))
    };
    Ok(std::fs::read_dir("/proc")?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(its)
        .collect())
}

#[cfg(not(target_os = "linux"))]
async fn given(dir: &Path) -> io::Result<Vec<i32>> {
    async fn ps(more: &[&str]) -> io::Result<Vec<(i32, String)>> {
        let out = Command::new("ps")
            .args(["-A", "-ww", "-o", "pid=,command="])
            .args(more)
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Err(io::Error::other("ps failed"));
        }
        let line = |line: &str| {
            let (pid, command) = line.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, command.to_owned()))
        };
        Ok((String::from_utf8_lossy(&out.stdout).lines())
            .filter_map(line)
            .collect())
    }
    // The environment follows the arguments, which may speak of the directory too.
    let plain: std::collections::HashMap<_, _> = ps(&[]).await?.into_iter().collect();
    let wanted = format!(" TMPDIR={}", dir.display());
    let its = |(pid, all): (i32, String)| {
        let env = all.strip_prefix(plain.get(&pid)?.as_str())?;
        let after = env.split_once(&wanted)?.1;
        (after.is_empty() || after.starts_with([' ', '/'])).then_some(pid)
    };
    Ok(ps(&["-E"]).await?.into_iter().filter_map(its).collect())
}

/// One line of the process table.
#[derive(Clone, Copy)]
struct Entry {
    pid: i32,
    parent: i32,
    group: i32,
    /// Suspended, or over and only not waited for.
    still: bool,
}

/// What a Worker started: the members of each group that has a guard of its own, and all that
/// descends from them or from it. Never the Worker, its own group's leader, or a guard, which
/// must be able to end its group if the Worker dies.
fn started_by(table: &[Entry], worker: i32) -> Vec<Entry> {
    let Some(own) = table.iter().find(|e| e.pid == worker).map(|e| e.group) else {
        return Vec::new();
    };
    let guard = |e: &Entry| e.parent == worker && e.group != e.pid && e.group != own;
    let guarded: Vec<i32> = (table.iter().filter(|e| guard(e)))
        .map(|e| e.group)
        .collect();
    let mut found: Vec<Entry> = Vec::new();
    loop {
        let before = found.len();
        for e in table {
            let known = |pid: i32| found.iter().any(|f| f.pid == pid);
            if e.pid > 1
                && e.pid != worker
                && e.pid != own
                && !guard(e)
                && !known(e.pid)
                && (e.parent == worker || guarded.contains(&e.group) || known(e.parent))
            {
                found.push(*e);
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

/// Suspend everything that the Worker `pid` started, or let it go on. Says whether all of it was
/// seen to stand still. The caller proves that the PID is that Worker's.
///
/// It names each process, because a sandbox's processes are in groups of their own.
/// shortcut: a PID that is given away between the look and the signal would reach another
/// process of this user; use pidfd on Linux if that is ever seen.
pub async fn suspend(pid: u32, on: bool) -> io::Result<bool> {
    let worker = i32::try_from(pid).map_err(io::Error::other)?;
    if worker <= 1 {
        return Err(io::Error::other("not a Worker"));
    }
    // What runs may start more until it stands still.
    for _ in 0..40 {
        let found = started_by(&table().await?, worker);
        if on && found.iter().all(|e| e.still) {
            return Ok(true);
        }
        let signal = if on { Signal::SIGSTOP } else { Signal::SIGCONT };
        for e in found.iter().filter(|e| !on || !e.still) {
            let _ = kill(Pid::from_raw(e.pid), signal);
        }
        if !on {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(false)
}

async fn table() -> io::Result<Vec<Entry>> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,stat="])
        .stdin(Stdio::null())
        .output()
        .await?;
    if !out.status.success() {
        return Err(io::Error::other("ps failed"));
    }
    let entry = |line: &str| {
        let mut fields = line.split_whitespace();
        let mut number = || fields.next()?.parse().ok();
        Some(Entry {
            pid: number()?,
            parent: number()?,
            group: number()?,
            still: fields.next()?.starts_with(['T', 't', 'Z']),
        })
    };
    Ok((String::from_utf8_lossy(&out.stdout).lines())
        .filter_map(entry)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_a_worker_started_is_suspended() {
        let entry = |(pid, parent, group)| Entry {
            pid,
            parent,
            group,
            still: false,
        };
        let table = [
            (1, 0, 1),
            (50, 1, 50),  // the daemon
            (60, 50, 50), // the Worker, in the daemon's group
            (61, 60, 50), // git, which the Worker runs in its own group
            (70, 60, 70), // the harness
            (71, 60, 70), // its guard
            (72, 71, 70), // the guard's own sleep
            (73, 1, 70),  // a member whose parent is gone
            (74, 70, 74), // a session of its own, as in a sandbox
            (75, 74, 74),
            (81, 60, 80), // the guard of a group whose leader is gone
            (82, 1, 80),
            (90, 50, 90), // another Worker
            (91, 90, 91),
            (99, 1, 99),
        ]
        .map(entry);
        let mut found: Vec<i32> = started_by(&table, 60).iter().map(|e| e.pid).collect();
        found.sort();
        assert_eq!(found, [61, 70, 72, 73, 74, 75, 82]);
        // Nothing is known of a Worker that is not there.
        assert!(started_by(&table, 65).is_empty());
    }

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

        // Together they may use no more than their slice, however much each one may.
        let slice = format!("seitest{}.slice", std::process::id());
        super::limit(&slice, Some(1), Some(128 << 20)).unwrap();
        let swap = std::process::Command::new("systemctl")
            .args(["--user", "show", "--property=MemorySwapMax", &slice])
            .output()
            .unwrap();
        assert_eq!(text(&swap), "MemorySwapMax=0\n", "nor does it swap");
        let of = |slice: &str| scoped_in(Some(slice.to_owned()), "sh");
        let hog = "python3 -c 'x = bytearray(256 << 20)' && echo survived";
        assert!(!text(&run(of(&slice), hog).await).contains("survived"));
        assert!(text(&run(scoped("sh"), hog).await).contains("survived"));
        assert!(text(&run(of(&slice), "cat /proc/self/cgroup").await).contains(&slice));
        // What it was given before does not stay.
        super::limit(&slice, None, None).unwrap();
        assert!(text(&run(of(&slice), hog).await).contains("survived"));
    }

    /// A helper that left its command for a session of its own, with `tmp` as its temporary
    /// directory, and asks for no polite end. Not `sleep`: macOS shows nobody the environment of its own programs.
    fn apart(tmp: &Path, mention: &Path) -> i32 {
        let script = "import os, signal, time\n\
            signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
            if os.fork(): os._exit(0)\n\
            os.setsid()\n\
            print(os.getpid(), flush=True)\n\
            os.close(1)\n\
            time.sleep(60)";
        let out = std::process::Command::new("python3")
            .args(["-c", script])
            .arg(format!("TMPDIR={}", mention.display()))
            .env("TMPDIR", tmp)
            .stderr(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    #[tokio::test]
    async fn what_moved_to_a_session_of_its_own_ends_with_its_temporary_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let (own, other) = (path("a b"), path("a b2"));
        std::fs::create_dir_all(own.join("in")).unwrap();
        std::fs::create_dir(&other).unwrap();
        let mut its = [apart(&own, &other), apart(&own.join("in"), &other)];
        // One with a longer name, that only speaks of the directory.
        let stays = apart(&other, &own);
        let mut found = using(&own).await.unwrap();
        its.sort();
        found.sort();
        assert_eq!(found, its);
        // What names no directory of its own matches nothing, instead of everything.
        for none in ["", "/", "a b", ".."] {
            assert!(using(Path::new(none)).await.unwrap().is_empty(), "{none:?}");
        }
        clear(&own).await.unwrap();
        assert!(!own.exists());
        assert!(its.iter().all(|pid| !alive(*pid as u32)));
        assert!(alive(stays as u32));
        clear(&other).await.unwrap();
        assert!(!alive(stays as u32));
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
