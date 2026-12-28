//! What a terminal is on Windows: a pseudo console, and a job for what runs in it.
//!
//! The first process in the console is `sei` itself. The host puts it in the job and only then lets it
//! start the shell, so nothing can run outside of that job, and the host can always end all of it.
use super::{CommandBuilder, Exit, Host, Spec, failed};
use crate::{
    harness::installer,
    process::{self, Guard},
};
use sei_link::frame;
use sei_os::net::UnixStream;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::signal::windows::{ctrl_break, ctrl_c};

/// How long programs may take to end by themselves once their console closes.
const LEAVE: Duration = Duration::from_secs(1);
/// PowerShell, the newer one where there is one.
fn shell() -> io::Result<PathBuf> {
    installer::found("pwsh").map_or_else(process::powershell, Ok)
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
        return Err(process::unheld("an agent's own screen"));
    }
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command.creation_flags(process::CREATE_NO_WINDOW);
    Ok(command)
}

/// The job with all that runs in the terminal, which has only [`keep`] in it so far.
pub fn first(child: &dyn portable_pty::Child) -> Option<Guard> {
    struct Raw(std::os::windows::io::RawHandle);
    impl std::os::windows::io::AsRawHandle for Raw {
        fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
            self.0
        }
    }
    let own = filedescriptor::FileDescriptor::dup(&Raw(child.as_raw_handle()?)).ok()?;
    process::hold(child.process_id()?, own.as_file().ok()?).ok()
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

/// Whether nothing is left to end once the first process is gone: only when the shell came to its
/// end before, and nobody wants the terminal closed. What has a window of its own then goes on.
pub fn is_over(host: &Host) -> bool {
    host.done.load(Ordering::Acquire) && !*host.stop.borrow()
}

/// End what runs in the terminal. Once the job is empty, the first process is gone as well.
pub async fn end(host: &Arc<Host>, job: Guard, _: &mut Exit) {
    over(host);
    job.stop(LEAVE, Duration::ZERO).await;
}

/// Run `program` in the console of this process, once the host at `socket` has this process in its
/// job, and give the exit code. What is left then goes on, such as an editor in a window of its own.
pub async fn keep(socket: &Path, program: &[String]) -> io::Result<u32> {
    let (program, args) = (program.split_first())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no program"))?;
    // They are for the program. Listened to, they do not end this process.
    let _keys = (ctrl_c()?, ctrl_break()?);
    let mut host = UnixStream::connect(socket).await?;
    frame::write_body(&mut host, br#"{"keep":true}"#).await?;
    if frame::read_body(&mut host).await?.is_none() {
        return Err(failed("the terminal's host is gone"));
    }
    let status = (tokio::process::Command::new(program).args(args))
        .status()
        .await?;
    // Without a word of it, the host ends all that is left.
    frame::write_body(&mut host, br#"{"done":true}"#).await?;
    frame::read_body(&mut host).await?;
    Ok(status.code().map_or(1, i32::cast_unsigned))
}
