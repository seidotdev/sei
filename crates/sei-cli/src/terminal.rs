//! Terminals in a workspace, here or in a paired Space.
use crate::{call, fail, send};
use clap::Subcommand;
use sei_types::id::WorkspaceSurfaceId;
use serde_json::json;
use std::path::Path;

#[cfg(unix)]
mod attached;
#[cfg(unix)]
use attached::{attach, size};

#[cfg(windows)]
fn size() -> Option<(u16, u16)> {
    None
}

/// shortcut: the console of Windows needs calls of its own; add them with the first terminal there.
#[cfg(windows)]
async fn attach(_: &Path, _: WorkspaceSurfaceId) -> Result<(), (u8, String)> {
    Err((
        1,
        "`sei` on Windows itself cannot show a terminal yet".into(),
    ))
}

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
