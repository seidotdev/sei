//! What a terminal is on Unix: a session with its process groups.
use super::{CommandBuilder, Exit, Host, Spec};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};

/// How long what runs may take to end when it is asked to.
const GRACE: Duration = Duration::from_secs(2);

/// `program`, or else the user's login shell.
pub fn command(_: &Path, program: Option<(&String, &[String])>) -> io::Result<CommandBuilder> {
    Ok(match program {
        Some((program, args)) => {
            let mut command = CommandBuilder::new(program);
            command.args(args);
            command
        }
        None => CommandBuilder::new_default_prog(),
    })
}

/// What a host is started through.
pub fn starts(_: &Spec) -> io::Result<tokio::process::Command> {
    let mut command = crate::process::scoped(std::env::current_exe()?);
    command.process_group(0);
    Ok(command)
}

pub fn first(child: &dyn portable_pty::Child) -> Option<Pid> {
    let id = i32::try_from(child.process_id()?).ok()?;
    Some(Pid::from_raw(id))
}

pub fn begin(_: &mut impl Write) -> io::Result<()> {
    Ok(())
}

pub fn over(_: &Host) {}

/// Whether nothing is left to end once the first process is gone, which is the shell itself.
pub fn is_over(_: &Host) -> bool {
    true
}

/// Send `signal` to everything in this terminal but its first process and what that leads.
/// The first process still runs, so whatever has this terminal is ours.
fn signal_others(host: &Host, first: Pid, signal: Signal) -> bool {
    let Some(tty) = host
        .pty
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|pty| pty.tty_name())
    else {
        return false;
    };
    let tty = tty.strip_prefix("/dev").unwrap_or(&tty).to_owned();
    let listed = std::process::Command::new("ps")
        .arg("-t")
        .arg(tty)
        .args(["-o", "pgid=,stat="])
        .stdin(std::process::Stdio::null())
        .output();
    let Ok(listed) = listed else { return false };
    let groups: BTreeSet<i32> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let group = fields.next()?.parse().ok()?;
            (!fields.next()?.starts_with('Z')).then_some(group)
        })
        .filter(|group| *group > 1 && *group != first.as_raw())
        .collect();
    for group in &groups {
        let _ = killpg(Pid::from_raw(*group), signal);
    }
    !groups.is_empty()
}

/// End what runs in the terminal.
pub async fn end(host: &Arc<Host>, first: Pid, exit: &mut Exit) {
    // The first process stays until the others are gone: it is what makes sure that they are
    // still the ones in this terminal.
    let h = host.clone();
    let others = move |signal| signal_others(&h, first, signal);
    let _ = tokio::task::spawn_blocking(move || {
        others(Signal::SIGHUP);
        let until = std::time::Instant::now() + GRACE;
        while others(Signal::SIGTERM) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        others(Signal::SIGKILL);
    })
    .await;
    // Nobody else waits for it, so the ID is still its own.
    let _ = killpg(first, Signal::SIGHUP);
    if tokio::time::timeout(GRACE, &mut *exit).await.is_err() {
        let _ = killpg(first, Signal::SIGKILL);
        let _ = exit.await;
    }
}
