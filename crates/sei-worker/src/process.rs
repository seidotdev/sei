//! Processes the Worker starts: a clean environment, their own process group, and a staged stop.
use crate::sandbox::Sandbox;
#[cfg(unix)]
pub use groups::*;
use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;
#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
mod groups;
#[cfg(windows)]
mod windows;

/// Variables any child may see from its parent's environment. Everything else, including
/// host-agent markers such as `CLAUDE_CODE_ENTRYPOINT` and credentials, is dropped.
pub const BASE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PATH",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    // What Windows itself and programs there need to find their way.
    #[cfg(windows)]
    "SYSTEMROOT",
    #[cfg(windows)]
    "SYSTEMDRIVE",
    #[cfg(windows)]
    "WINDIR",
    #[cfg(windows)]
    "COMSPEC",
    #[cfg(windows)]
    "PATHEXT",
    #[cfg(windows)]
    "PROGRAMDATA",
    #[cfg(windows)]
    "PROGRAMFILES",
    #[cfg(windows)]
    "PROCESSOR_ARCHITECTURE",
    #[cfg(windows)]
    "USERPROFILE",
    #[cfg(windows)]
    "USERNAME",
    #[cfg(windows)]
    "COMPUTERNAME",
    #[cfg(windows)]
    "APPDATA",
    #[cfg(windows)]
    "LOCALAPPDATA",
    #[cfg(windows)]
    "TEMP",
    #[cfg(windows)]
    "TMP",
];

fn named(name: &str, choices: &[&str]) -> bool {
    choices.iter().any(|&key| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(name)
        } else {
            key == name
        }
    })
}

/// Whether `name` is a base variable.
pub fn is_base(name: &str) -> bool {
    named(name, BASE_ENV)
}

/// Only explicit opt-outs can cross the environment boundary without a project grant.
pub(crate) fn opt_out(name: &str, value: &OsStr) -> bool {
    if named(
        name,
        &["GEMINI_TELEMETRY_ENABLED", "CLAUDE_CODE_ENABLE_TELEMETRY"],
    ) {
        return value == "0" || value.eq_ignore_ascii_case("false");
    }
    named(
        name,
        &[
            "DO_NOT_TRACK",
            "DISABLE_TELEMETRY",
            "DISABLE_ERROR_REPORTING",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY",
            "OTEL_SDK_DISABLED",
        ],
    ) && (value == "1" || value.eq_ignore_ascii_case("true"))
}

/// For a vendor CLI and the processes that launch it.
pub fn harness_env() -> Vec<(OsString, OsString)> {
    let mut env = base_env();
    env.extend(std::env::vars_os().filter(|(k, v)| k.to_str().is_some_and(|k| opt_out(k, v))));
    env
}

/// The environment a harness starts with: the allowed variables from `from`, the names in
/// `pass` (such as the credential variable its own configuration names), and the run marker.
pub fn clean_env(
    from: impl IntoIterator<Item = (OsString, OsString)>,
    pass: &[String],
    run_marker: &str,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<_> = from
        .into_iter()
        .filter(|(k, v)| {
            k.to_str()
                .is_some_and(|k| is_base(k) || opt_out(k, v) || pass.iter().any(|p| p == k))
        })
        .collect();
    env.push(("SEI_CLI_RUN".into(), run_marker.into()));
    env
}

#[cfg(unix)]
fn more_usual() -> impl Iterator<Item = PathBuf> {
    ["/opt/homebrew/bin", "/usr/local/bin"]
        .map(Into::into)
        .into_iter()
}

/// Where Codex goes.
#[cfg(windows)]
fn more_usual() -> impl Iterator<Item = PathBuf> {
    let own = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .into_iter();
    own.map(|own| own.join(r"Programs\OpenAI\Codex\bin"))
}

/// The base variables of this process's environment, for a child that needs no credentials.
/// `PATH` also gets the directories vendors install into, last, because a daemon started from
/// the desktop or a service manager has none of the user's shell setup.
pub fn base_env() -> Vec<(OsString, OsString)> {
    let mut env: Vec<_> = std::env::vars_os()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("PATH") && k.to_str().is_some_and(is_base))
        .collect();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<_> = std::env::split_paths(&path).collect();
    let usual = std::env::home_dir()
        .map(|home| home.join(".local/bin"))
        .into_iter()
        .chain(more_usual());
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
        (!is_base(&k)).then_some((k, v))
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

/// Why `what` is refused by a Space on Windows itself, which has nothing yet to hold it with.
#[cfg(windows)]
pub fn unheld(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "{what} cannot run in a Space on Windows itself yet; use one in WSL or on another machine"
        ),
    )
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

/// The shell that runs what a repository names. On Windows it is the one that comes with Git: what
/// is called `bash` there is usually the way into WSL, and would start it.
pub fn shell() -> io::Result<PathBuf> {
    if cfg!(unix) {
        return Ok("/bin/sh".into());
    }
    let missing = |why: String| {
        let message =
            format!("commands need the shell of Git for Windows, which was not found{why}");
        io::Error::new(io::ErrorKind::NotFound, message)
    };
    let mut git = std::process::Command::new("git");
    git.arg("--exec-path").env_clear().envs(base_env());
    let out = git.output().map_err(|e| missing(format!(": {e}")))?;
    let at = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    // `<Git>/mingw64/libexec/git-core`
    (Path::new(&at).ancestors().nth(3))
        .map(|git| git.join("bin").join("sh.exe"))
        .filter(|shell| shell.is_absolute() && shell.is_file())
        .ok_or_else(|| missing(String::new()))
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
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}
