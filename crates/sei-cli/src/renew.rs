//! Change to a version that was downloaded, and see it through. This is a process of its own, and of the
//! version before: it works also when the new one does not even start.
use crate::{Ambient, fail, launch_as, launch_env};
use sei_control::{daemon, handover, programs};
use sei_link::local::{self, Connection, Launcher, LinkError};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::AsyncWriteExt;

/// How long what runs may take to end by itself.
const WAIT: u64 = 10;

/// Starts whatever the Space uses, with `args`.
pub fn starts(ambient: &'static Ambient, args: &'static [&'static str]) -> &'static Launcher {
    Box::leak(Box::new(move |home: &Path| {
        let other = programs::start(home).map_err(LinkError::Refused)?;
        launch_as(other, home, args, ambient)
    }))
}

/// For a daemon that changes to `program` by itself, and ends meanwhile.
pub async fn by_itself(home: &Path, program: &Path) -> Result<(), (u8, String)> {
    #[cfg(unix)]
    let _ = nix::unistd::setsid();
    let ambient = launch_env(true).map_err(|e| (1, e.to_string()))?;
    change(home, program, WAIT, true, ambient).await
}

/// Have `program` take the Space over. If it does not come to serve it, whatever may does.
pub async fn change(
    home: &Path,
    program: &Path,
    wait: u64,
    by_itself: bool,
    ambient: Ambient,
) -> Result<(), (u8, String)> {
    let before = status(home).await.map_err(fail)?;
    programs::sound(program).map_err(|e| (e.code.exit_code(), e.message))?;
    let wrong = |e: std::io::Error| (1, format!("{} was not started: {e}", program.display()));
    let mut command = tokio::process::Command::new(program);
    command
        .arg("--home")
        .arg(home)
        .args(["daemon", "upgrade", "--env-stdin", "--wait"])
        .arg(wait.to_string())
        .args(by_itself.then_some("--by-itself"))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped());
    // Its daemon stays, and would keep whoever reads what this command says.
    #[cfg(windows)]
    crate::keep_streams_from_children();
    let mut child = command.spawn().map_err(wrong)?;
    let mut stdin = child.stdin.take().expect("piped");
    let sent = serde_json::to_vec(&ambient).expect("text");
    // One that ends at once says why itself.
    let _ = stdin.write_all(&sent).await;
    drop(stdin);
    let ended = child.wait_with_output().await.map_err(wrong)?;
    if ended.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&ended.stderr);
    let said = said.trim().trim_start_matches("error: ");
    let why = match said {
        "" => format!("the new version ended with {}", ended.status),
        said => said.to_owned(),
    };
    let code = ended.status.code().and_then(|code| u8::try_from(code).ok());
    let failed = |then: &str| (code.unwrap_or(1), format!("{why}{then}"));
    let ambient: &'static Ambient = Box::leak(Box::new(ambient));
    let offline = before
        .as_ref()
        .is_some_and(|status| status["offline"] == true);
    let start = starts(ambient, if offline { &["--offline"] } else { &[] });
    let mut now = serve(home, start).await;
    if by_itself && now.is_err() && handover::restricted(home) {
        mend(home, ambient).await.map_err(fail)?;
        now = serve(home, start).await;
    }
    let mut now = now.map_err(|e| failed(&format!(". {e}")))?;
    if before.is_some_and(|status| status["resident"] == true) {
        let same = json!({ "generation": now.generation() });
        now.call("daemon.start", same).await.map_err(fail)?;
    }
    match programs::uses(home, program) {
        // It took more than one start.
        true => Ok(()),
        false => Err(failed("")),
    }
}

async fn status(home: &Path) -> Result<Option<Value>, LinkError> {
    match local::connect_to_end(home, false).await? {
        Some(mut link) => link.call("daemon.status", json!({})).await.map(Some),
        None => Ok(None),
    }
}

/// The daemon that serves the Space now, started if there is none. Each start of one that does not come
/// up counts, until another version is chosen or none may.
async fn serve(home: &Path, start: &'static Launcher) -> Result<Connection, LinkError> {
    loop {
        match local::connect(home, false, Some(start)).await {
            // shortcut: one that hangs with the Space open is waited for without end, since it could be
            // changing the database; end it by hand.
            Err(LinkError::Unreachable(_)) if handover::pending(home) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            now => return now.map(|now| now.expect("started")),
        }
    }
}

/// Return once a version is there that may open the Space, brought by this or by a person.
pub async fn mended(home: &Path) -> Result<(), LinkError> {
    mend(home, &launch_env(false)?).await
}

async fn mend(home: &Path, ambient: &Ambient) -> Result<(), LinkError> {
    let every = daemon::mend_every(ambient);
    let mut told = String::new();
    while handover::restricted(home) {
        let lock = local::hold_start(home).await?;
        if handover::restricted(home)
            && let Err(e) = daemon::mend(home, ambient, None).await
            && e.message != told
        {
            eprintln!("{}", e.message);
            told = e.message;
        }
        drop(lock);
        let mut waited = Duration::ZERO;
        while handover::restricted(home) && waited < every {
            let part = every.min(Duration::from_secs(5));
            tokio::time::sleep(part).await;
            waited += part;
        }
    }
    Ok(())
}

/// Bring the signed version that a person wants for a Space that nothing may open, and start it.
pub async fn repair(home: &Path, wanted: &Value) -> Result<(), (u8, String)> {
    let ambient: &'static Ambient =
        Box::leak(Box::new(launch_env(false).map_err(|e| (1, e.to_string()))?));
    let lock = local::hold_start(home).await.map_err(fail)?;
    let version = daemon::mend(home, ambient, Some(wanted)).await;
    let version = version.map_err(|e| fail(LinkError::Refused(e)))?;
    drop(lock);
    let link = serve(home, starts(ambient, &[])).await.map_err(fail)?;
    println!(
        "Sei daemon now runs version {} (launch {}).",
        crate::line(&version),
        link.generation()
    );
    Ok(())
}
