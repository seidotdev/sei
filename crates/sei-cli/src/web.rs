//! The page of this Space, for a browser on this machine. It is there for as long as the command.
use sei_link::local::LinkError;
use serde_json::json;
use std::{io::IsTerminal, path::Path, process::Stdio};

pub async fn run(home: &Path, port: u16) -> Result<(), LinkError> {
    crate::remote::here_only()?;
    let mut connection = crate::open(home).await?;
    let mut opened = false;
    // It only waits, so it goes on with a daemon that takes over.
    let ask = json!({ "port": port, "wait": true });
    let there = connection.call_streaming("web.open", ask, None, |_, told| {
        let text = |key: &str| told[key].as_str().unwrap_or_default();
        let url = text("url");
        println!(
            "The page is at {url} until you end this command.\n\n\
             A browser that is not paired yet needs this link instead. It works once, for 5 \
             minutes, and gives access to whoever has it:\n\n{}\n",
            text("link")
        );
        // Without the link: other users of this machine can see what a program is started with.
        if !std::mem::replace(&mut opened, true) && std::io::stdout().is_terminal() {
            let opener = if cfg!(windows) {
                "explorer.exe"
            } else if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let mut browser = std::process::Command::new(opener);
            let browser = browser.arg(url).stdin(Stdio::null());
            // There may be none, such as over SSH.
            let _ = browser.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        }
    });
    there.await.map(|_| ())
}
