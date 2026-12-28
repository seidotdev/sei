//! What a terminal is on Windows: a pseudo console, and a job for what runs in it.
//!
//! The first process in the console is `sei` itself, which keeps that job. It starts the shell in
//! there, so nothing can leave before it is in.
use super::{CommandBuilder, Exit, Host, Spec};
use crate::{harness::installer, process};
use portable_pty::ChildKiller;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

/// How long programs may take to end by themselves once their console closes.
const LEAVE: Duration = Duration::from_secs(1);
/// How long the one that keeps the job may take. After five seconds Windows ends it.
const KEPT: Duration = Duration::from_secs(5);

/// PowerShell, the newer one where there is one.
fn shell() -> io::Result<PathBuf> {
    let with_windows = || {
        let windows = PathBuf::from(std::env::var_os("SYSTEMROOT")?);
        Some(windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
    };
    (installer::found("pwsh").or_else(with_windows))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "PowerShell was not found"))
}

/// `program`, or else the user's shell, for [`keep`] to start.
pub fn command(socket: &Path, program: Option<(&String, &[String])>) -> io::Result<CommandBuilder> {
    let mut command = CommandBuilder::new(std::env::current_exe()?);
    command.arg("pty-keep");
    command.arg("--socket");
    command.arg(socket);
    command.arg("--");
    match program {
        Some((program, args)) => {
            command.arg(program);
            command.args(args);
        }
        None => command.arg(shell()?),
    }
    Ok(command)
}

/// What a host is started through. A given program is a harness's own screen, and none runs here.
pub fn starts(spec: &Spec) -> io::Result<tokio::process::Command> {
    if !spec.program.is_empty() {
        process::runs_here()?;
    }
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command.creation_flags(process::CREATE_NO_WINDOW);
    Ok(command)
}

pub fn first(child: &dyn portable_pty::Child) -> Option<Box<dyn ChildKiller + Send + Sync>> {
    Some(child.clone_killer())
}

/// A console first asks where the cursor is, and shows nothing until it knows.
pub fn begin(input: &mut impl Write) -> io::Result<()> {
    input.write_all(b"\x1b[1;1R")
}

/// Close the console, which says so to all in it. That also ends what it says, and may wait for
/// them, so it has a thread to itself.
pub fn over(host: &Host) {
    let pty = host.pty.lock().unwrap().take();
    std::thread::spawn(move || drop(pty));
}

/// End what runs in the terminal.
pub async fn end(host: &Arc<Host>, mut first: Box<dyn ChildKiller + Send + Sync>, exit: &mut Exit) {
    // `keep` may see the shell end before it hears that the console closes. This tells it why.
    let _ = std::fs::remove_file(&host.socket);
    over(host);
    if tokio::time::timeout(KEPT, &mut *exit).await.is_err() {
        let _ = first.kill();
        let _ = exit.await;
    }
}

/// Run `program` in the console of this process and give its exit code. If the console closes, or
/// `socket` is gone when it ends, all that it started ends too. Else what is left goes on, such as an
/// editor in a window of its own.
pub async fn keep(socket: &Path, program: &[String]) -> io::Result<u32> {
    let (program, args) = (program.split_first())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no program"))?;
    // They are for the program. Listened to, they do not end this process.
    let _keys = (ctrl_c()?, ctrl_break()?);
    let mut closes = ctrl_close()?;
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    let (mut child, job) = process::start_here(command)?;
    let code = tokio::select! {
        biased;
        _ = closes.recv() => None,
        status = child.wait() => Some(status?),
    };
    if code.is_none() || std::fs::symlink_metadata(socket).is_err() {
        job.stop(LEAVE, Duration::ZERO).await;
    }
    Ok(code
        .and_then(|status| status.code())
        .map_or(1, i32::cast_unsigned))
}
