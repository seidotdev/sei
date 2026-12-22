//! Terminals in a workspace, here or in a paired Space.
use crate::{call, fail, open, send};
use clap::Subcommand;
use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use sei_link::terminal::Said;
use sei_types::id::WorkspaceSurfaceId;
use serde_json::json;
use std::{
    io::{self, IsTerminal, Read, Write},
    path::Path,
    time::Duration,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};

/// Ctrl-], as in telnet.
const LEAVE: u8 = 0x1d;
/// How long the last keys may take to arrive.
const LAST: Duration = Duration::from_secs(5);
/// Whatever the other terminal had switched on is off again in this one.
const RESTORE: &[u8] =
    b"\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1l\
    \x1b>\x1b[?25h\x1b[m\r\n";

#[derive(Subcommand)]
pub enum Terminal {
    /// Open your login shell in a workspace and use it here. Ctrl-] leaves it running.
    Open {
        workspace_id: String,
        /// What to call it.
        #[arg(long)]
        name: Option<String>,
        /// Do not end it when the workspace is settled. Archiving always ends it.
        #[arg(long)]
        keep: bool,
        /// Only open it, and print its ID.
        #[arg(long)]
        detach: bool,
    },
    /// List open terminals.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Use an open terminal here. Ctrl-] leaves it running.
    Attach { terminal_id: WorkspaceSurfaceId },
    /// End a terminal and what runs in it.
    Close { terminal_id: WorkspaceSurfaceId },
}

pub async fn run(home: &Path, action: Terminal) -> Result<(), (u8, String)> {
    match action {
        Terminal::Open {
            workspace_id,
            name,
            keep,
            detach,
        } => {
            let params = json!({ "workspace_id": workspace_id, "name": name, "keep": keep });
            let id = opened(home, params).await?;
            if detach {
                println!("{id}");
                return Ok(());
            }
            attach(home, id).await
        }
        Terminal::List { json: true } => {
            (send(home, "surface.list", json!({}), None).await).map_err(fail)
        }
        Terminal::List { json: false } => {
            let found = call(home, "surface.list", json!({}), None)
                .await
                .map_err(fail)?;
            for s in found["surfaces"].as_array().into_iter().flatten() {
                let text = |name: &str| s[name].as_str().unwrap_or_default();
                println!("{}  {}  {}", text("id"), text("workspace_id"), text("name"));
            }
            Ok(())
        }
        Terminal::Attach { terminal_id } => attach(home, terminal_id).await,
        Terminal::Close { terminal_id } => {
            let params = json!({ "surface_id": terminal_id });
            (call(home, "surface.close", params, None).await.map(drop)).map_err(fail)
        }
    }
}

async fn opened(
    home: &Path,
    mut params: serde_json::Value,
) -> Result<WorkspaceSurfaceId, (u8, String)> {
    if let Some((cols, rows)) = size() {
        (params["cols"], params["rows"]) = (json!(cols), json!(rows));
    }
    let opened = call(home, "surface.open", params, None)
        .await
        .map_err(fail)?;
    serde_json::from_value(opened["surface"]["id"].clone()).map_err(|e| (1, e.to_string()))
}

/// The harness's own screen for a Session.
pub async fn screen(home: &Path, target: &str, pass: &[String]) -> Result<(), (u8, String)> {
    let id = opened(home, json!({ "session": target, "pass_env": pass })).await?;
    eprintln!("this is a copy of the conversation; Sei records nothing of what is said here");
    attach(home, id).await
}

fn size() -> Option<(u16, u16)> {
    let size = rustix::termios::tcgetwinsize(io::stdout()).ok()?;
    (size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col, size.ws_row))
}

/// Passes every key on until dropped, also those that would stop this command.
struct Raw(Option<Termios>);

impl Raw {
    fn enter() -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(Self(None));
        }
        let before = tcgetattr(io::stdin())?;
        let mut raw = before.clone();
        cfmakeraw(&mut raw);
        tcsetattr(io::stdin(), SetArg::TCSANOW, &raw)?;
        Ok(Self(Some(before)))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(before) = &self.0 {
            let _ = io::stdout().write_all(RESTORE);
            let _ = io::stdout().flush();
            let _ = tcsetattr(io::stdin(), SetArg::TCSANOW, before);
        }
    }
}

async fn attach(home: &Path, id: WorkspaceSurfaceId) -> Result<(), (u8, String)> {
    let mut connection = open(home).await.map_err(fail)?;
    let raw = Raw::enter().map_err(|e| (1, e.to_string()))?;
    let interactive = raw.0.is_some();
    let (say, said) = mpsc::channel(16);
    let (leave, mut left) = mpsc::channel::<()>(1);
    let typed = say.clone();
    // It blocks in its read, so it ends with this process.
    std::thread::spawn(move || {
        let mut keys = [0; 4096];
        while let Ok(n @ 1..) = io::stdin().read(&mut keys) {
            let keys = &keys[..n];
            let end = keys.iter().position(|k| interactive && *k == LEAVE);
            let frame = Said::Data(&keys[..end.unwrap_or(n)]).frame(id);
            if typed.blocking_send(frame).is_err() {
                return;
            }
            if end.is_some() {
                let _ = leave.blocking_send(());
                let _ = typed.blocking_send(Said::Leave.frame(id));
                return;
            }
        }
        // The end of a pipe is not the end of the terminal, which may still have much to say.
        std::mem::forget(leave);
    });
    if interactive {
        let mut changed = signal(SignalKind::window_change()).map_err(|e| (1, e.to_string()))?;
        tokio::spawn(async move {
            while changed.recv().await.is_some() {
                if let Some((cols, rows)) = size()
                    && say.send(Said::Resize(cols, rows).frame(id)).await.is_err()
                {
                    break;
                }
            }
        });
    }
    let using = connection.terminal(id, size().filter(|_| interactive), said, |said| {
        let (Said::Data(bytes) | Said::Redraw(bytes)) = said else {
            return Ok(());
        };
        let mut out = io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    });
    tokio::pin!(using);
    let (leaving, over) = tokio::select! {
        biased;
        _ = left.recv() => {
            let over = tokio::time::timeout(LAST, &mut using).await;
            (true, over.unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into())))
        }
        over = &mut using => (false, over),
    };
    drop(raw);
    match over {
        Ok(how) => match how["exit_code"].as_u64() {
            None if leaving => {
                eprintln!("left it running; `sei terminal attach {id}` goes back");
                Ok(())
            }
            None | Some(0) => Ok(()),
            Some(code) => Err((
                u8::try_from(code).unwrap_or(1),
                format!("the terminal ended with exit code {code}"),
            )),
        },
        Err(e) => {
            let (code, why) = fail(e);
            Err((
                code,
                format!(
                    "{why}. What was typed last may not have arrived; if the terminal is still in \
                     `sei terminal list`, `sei terminal attach {id}` shows what it is like now"
                ),
            ))
        }
    }
}
