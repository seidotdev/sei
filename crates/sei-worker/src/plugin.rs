//! One program of a plugin, alone: it sees its own files, those of the project if it may, and a
//! folder of its own that is gone afterwards. It has no network, cannot start another program
//! beside itself, and gets nothing of the user's surroundings.
use crate::{process::scoped, sandbox::Sandbox};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

pub struct Room<'a> {
    pub space: &'a Path,
    /// All files of the plugin, and which of them to start.
    pub plugin: &'a Path,
    pub program: &'a str,
    pub project: Option<&'a Path>,
    /// Empty, and only for this one.
    pub own: &'a Path,
}

/// What the program finds where.
pub struct Placed {
    pub command: Command,
    pub plugin: PathBuf,
    pub project: Option<PathBuf>,
}

/// Waits until somebody would end it if Sei died, then limits the memory that it may use in kB,
/// its processor seconds, and its open files.
const FIRST: &str = "read -r _ || exit 0; unset INVOCATION_ID; \
    ulimit -c 0; ulimit -n 256; ulimit -t 600; ulimit -d 1048576 2>/dev/null;";

/// Wait until `pid`, which started nothing else, has more memory or more in `own` than it may.
/// Linux holds it to both by itself. macOS does not, so it is looked at there.
/// shortcut: what macOS compressed is not counted, once a safe crate tells the footprint use that
pub async fn over(pid: u32, own: &Path) -> &'static str {
    if cfg!(target_os = "linux") {
        return std::future::pending().await;
    }
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let mut ps = Command::new("/bin/ps");
        ps.args(["-o", "rss=", "-p", &pid.to_string()]);
        let has = ps.kill_on_drop(true).output().await;
        let has = has.map(|out| String::from_utf8_lossy(&out.stdout).trim().parse::<u64>());
        if matches!(has, Ok(Ok(kb)) if kb > 1 << 20) {
            return "it used more than 1 GB of memory";
        }
        let own = own.to_owned();
        let has = tokio::task::spawn_blocking(move || taken(&own)).await;
        if has.is_ok_and(|bytes| bytes > 256 << 20) {
            return "it wrote more than 256 MB";
        }
    }
}

/// What the files under `dir` take on the disk.
fn taken(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let (mut dirs, mut bytes) = (vec![dir.to_owned()], 0);
    while let Some(dir) = dirs.pop() {
        for one in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            match one.metadata() {
                Ok(about) if about.is_dir() => dirs.push(one.path()),
                Ok(about) => bytes += about.blocks() * 512,
                Err(_) => {}
            }
        }
    }
    bytes
}

/// It begins with the first line that it is sent. Have a [`crate::process::Guard`] before that.
pub fn start(room: &Room<'_>) -> io::Result<Placed> {
    let real = room.plugin.join(room.program).canonicalize()?;
    let (read, mut path) = Sandbox::needed(room.space, &real)?;
    let read: Vec<_> = (read.into_iter())
        .filter(|dir| !dir.starts_with(room.plugin))
        .collect();
    path.extend(crate::sandbox::PROGRAMS.map(PathBuf::from));
    let path = std::env::join_paths(path).map_err(io::Error::other)?;
    let (line, plugin, project, own) = system::line(room, &read)?;
    let mut command = scoped(&line[0]);
    command
        .args(&line[1..])
        .env_clear()
        .envs([("PATH", path), ("LANG", "C.UTF-8".into())])
        .envs([("HOME", &own), ("TMPDIR", &own)])
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    Ok(Placed {
        command,
        plugin,
        project,
    })
}

type Line = (Vec<OsString>, PathBuf, Option<PathBuf>, PathBuf);

#[cfg(target_os = "macos")]
mod system {
    use super::*;

    pub fn line(room: &Room<'_>, read: &[PathBuf]) -> io::Result<Line> {
        let plugin = room.plugin.canonicalize()?;
        let project = room.project.map(Path::canonicalize).transpose()?;
        let own = room.own.canonicalize()?;
        let mut line: Vec<OsString> = [
            "/bin/sh",
            "-c",
            &format!("{FIRST} {} exec \"$@\"", crate::sandbox::CLOSE),
            "sh",
            "/usr/bin/sandbox-exec",
        ]
        .map(OsString::from)
        .into();
        let mut profile = crate::sandbox::PROFILE.to_owned();
        // Less than a harness gets, which runs tools that are set up there.
        profile += "(deny file-read* (subpath \"/private/etc\"))\n\
                    (allow file-read* (subpath \"/private/etc/ssl\") (literal \"/private/etc/localtime\"))\n";
        let read = read
            .iter()
            .chain([&plugin])
            .chain(&project)
            .map(|p| (p, ""));
        for (n, (path, more)) in read.chain([(&own, " file-write*")]).enumerate() {
            let mut given = OsString::from(format!("-DP{n}="));
            given.push(path);
            line.push(given);
            profile += &format!(
                "(allow file-read* file-map-executable{more} (subpath (param \"P{n}\")))\n\
                 (allow file-read-metadata (path-ancestors (param \"P{n}\")))\n"
            );
        }
        profile += "(deny process-fork signal pseudo-tty ipc-posix-sem mach-lookup)\n";
        let program = plugin.join(room.program).into();
        line.extend(["-p".into(), profile.into(), program]);
        Ok((line, plugin, project, own))
    }
}

#[cfg(target_os = "linux")]
mod system {
    use super::*;

    /// Opens the filter for the one that needs it, so nothing else that is started gets it too.
    const OPEN: &str = "exec 3<\"$1\"; shift; exec \"$@\"";
    /// Threads, counted for this one alone. The shells have different names for it.
    const THREADS: &str = "{ ulimit -u 64 || ulimit -p 64; } 2>/dev/null; exec \"$@\"";

    pub fn line(room: &Room<'_>, read: &[PathBuf]) -> io::Result<Line> {
        let filter = room.own.join("filter");
        std::fs::write(&filter, filter_of(std::env::consts::ARCH)?)?;
        let mut line: Vec<OsString> = ["/bin/sh", "-c", &format!("{FIRST} {OPEN}"), "sh"]
            .map(OsString::from)
            .into();
        line.push(filter.into());
        line.extend(
            [
                "/usr/bin/bwrap",
                "--seccomp",
                "3",
                "--unshare-user",
                "--unshare-pid",
                "--unshare-ipc",
                "--unshare-uts",
                "--unshare-net",
                "--unshare-cgroup-try",
                "--hostname",
                "plugin",
                "--die-with-parent",
                "--cap-drop",
                "ALL",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--size",
                "268435456",
                "--tmpfs",
                "/tmp",
            ]
            .map(OsString::from),
        );
        for dir in [
            "/usr",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/etc/alternatives",
            "/etc/ld.so.cache",
            "/etc/localtime",
            "/etc/ssl/certs",
        ] {
            line.extend(["--ro-bind-try", dir, dir].map(OsString::from));
        }
        let mut bind = |from: &Path, to: &Path| {
            line.extend([OsString::from("--ro-bind"), from.into(), to.into()]);
        };
        for dir in read {
            bind(dir, dir);
        }
        let plugin = PathBuf::from("/plugin");
        bind(room.plugin, &plugin);
        let project = room.project.map(|_| PathBuf::from("/project"));
        if let (Some(from), Some(to)) = (room.project, &project) {
            bind(from, to);
        }
        line.extend(["--remount-ro", "/", "--chdir", "/tmp", "--"].map(OsString::from));
        line.extend(["/bin/sh", "-c", THREADS, "sh"].map(OsString::from));
        line.push(plugin.join(room.program).into());
        Ok((line, plugin, project, "/tmp".into()))
    }

    /// What the kernel refuses to it: another process, a socket of any kind, and the ways around
    /// either. A thread is still a call to `clone`, with a flag that says so.
    fn filter_of(system: &str) -> io::Result<Vec<u8>> {
        const REFUSE: u32 = 0x0005_0000 | 1;
        const UNKNOWN: u32 = 0x0005_0000 | 38;
        const ALLOW: u32 = 0x7fff_0000;
        const KILL: u32 = 0x8000_0000;
        const THREAD: u32 = 0x0001_0000;
        // fork, vfork, socket, ptrace, unshare, setns, mount, keyctl, add_key, request_key, bpf,
        // io_uring_setup, userfaultfd, perf_event_open, process_vm_readv, process_vm_writev.
        let (kind, clone, refused): (u32, u32, &[u32]) = match system {
            "x86_64" => (
                0xc000_003e,
                56,
                &[
                    57, 58, 41, 101, 272, 308, 165, 250, 248, 249, 321, 425, 323, 298, 310, 311,
                ],
            ),
            "aarch64" => (
                0xc000_00b7,
                220,
                &[
                    198, 117, 97, 268, 40, 219, 217, 218, 280, 425, 282, 241, 270, 271,
                ],
            ),
            other => {
                let why = format!("Sei cannot keep a plugin apart on {other}, so none runs");
                return Err(io::Error::new(io::ErrorKind::Unsupported, why));
            }
        };
        let (load, equal, least, any, end) = (0x20_u16, 0x15, 0x35, 0x45, 0x06);
        let mut code = vec![(load, 0, 0, 4), (equal, 1, 0, kind), (end, 0, 0, KILL)];
        // The other numbers of a 64-bit Intel system would lead around these.
        code.extend([
            (load, 0, 0, 0),
            (least, 0, 1, 0x4000_0000),
            (end, 0, 0, REFUSE),
        ]);
        for number in refused {
            code.extend([(equal, 0, 1, *number), (end, 0, 0, REFUSE)]);
        }
        // Its flags are out of reach here, so a program is told to use the older one.
        code.extend([(equal, 0, 1, 435), (end, 0, 0, UNKNOWN)]);
        code.extend([(equal, 0, 3, clone), (load, 0, 0, 16), (any, 1, 0, THREAD)]);
        code.extend([(end, 0, 0, REFUSE), (end, 0, 0, ALLOW)]);
        Ok(code
            .into_iter()
            .flat_map(|(code, yes, no, value): (u16, u8, u8, u32)| {
                let [a, b] = code.to_ne_bytes();
                let [c, d, e, f] = value.to_ne_bytes();
                [a, b, yes, no, c, d, e, f]
            })
            .collect())
    }
}
