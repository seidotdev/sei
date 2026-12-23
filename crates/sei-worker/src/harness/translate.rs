//! Between Sei and an engine with a protocol of its own stands a program of a plugin. It only
//! translates: the engine is a process of the Worker, in the sandbox of the work, and the program
//! runs apart from it, in a room where it reaches nothing. All it can do is say something.
use super::lines::{Lines, feed};
use crate::{
    plugin::{Room, start},
    process::Guard,
};
use sei_plugin::harness::Line;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    process::{ChildStdin, ChildStdout},
    sync::mpsc,
};

/// How long it may still say something once the engine is gone.
const LAST: Duration = Duration::from_secs(1);

/// Where what is said to the engine goes, and what it says comes from.
pub type Ends = (
    Box<dyn AsyncWrite + Send + Unpin>,
    Box<dyn AsyncRead + Send + Unpin>,
);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Through {
    pub space: PathBuf,
    /// All files of the plugin, and which of them translates.
    pub plugin: PathBuf,
    pub program: String,
}

impl Through {
    /// Have it stand between, until either side is gone.
    pub fn start(&self, engine_in: ChildStdin, engine_out: ChildStdout) -> io::Result<Ends> {
        let own = tempfile::tempdir()?;
        let mut child = start(&Room {
            space: &self.space,
            plugin: &self.plugin,
            program: &self.program,
            project: None,
            own: own.path(),
        })?
        .command
        .spawn()?;
        let guard = Guard::new(&child)?;
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("its stdio is not piped"));
        };
        tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
        let (near, far) = tokio::io::duplex(64 << 10);
        let (from_sei, to_sei) = tokio::io::split(far);
        let (said, heard) = mpsc::unbounded_channel();
        let (engine, engine_gets) = mpsc::unbounded_channel();
        let (sei, sei_gets) = mpsc::unbounded_channel();
        tokio::spawn(feed(stdin, heard));
        tokio::spawn(feed(engine_in, engine_gets));
        tokio::spawn(feed(to_sei, sei_gets));
        // It begins once it is guarded.
        let _ = said.send(b"\n".to_vec());
        tokio::spawn(async move {
            // They end with this.
            let _kept = (child, guard, own);
            let (mut sei_says, mut engine_says) = (Lines::new(from_sei), Lines::new(engine_out));
            let mut says = Lines::new(stdout);
            let mut said = Some(said);
            let mut last = None;
            let line = |line: &Line| {
                let mut line = serde_json::to_vec(line).unwrap_or_default();
                line.push(b'\n');
                line
            };
            loop {
                let (open, over) = (said.is_some(), last);
                let next = tokio::select! {
                    // What it has to say about the engine comes before the end of that.
                    next = says.next() => {
                        match next.ok().flatten().and_then(|l| serde_json::from_slice(&l).ok()) {
                            Some(Line::Sei(message)) => {
                                let mut message = message.to_string().into_bytes();
                                message.push(b'\n');
                                let _ = sei.send(message);
                            }
                            Some(Line::Engine(line)) => {
                                let _ = engine.send((line + "\n").into_bytes());
                            }
                            // Gone, or what it says makes no sense.
                            None => break,
                        }
                        continue;
                    }
                    next = sei_says.next(), if open => {
                        let next = next.ok().flatten();
                        next.and_then(|l| serde_json::from_slice(&l).ok()).map(Line::Sei)
                    }
                    next = engine_says.next(), if open => {
                        let next = next.ok().flatten().map(String::from_utf8);
                        next.and_then(Result::ok).map(Line::Engine)
                    }
                    () = async { tokio::time::sleep_until(over.expect("checked")).await },
                        if over.is_some() => break,
                };
                match (next, &said) {
                    (Some(next), Some(said)) => drop(said.send(line(&next))),
                    _ => {
                        said = None;
                        last = Some(tokio::time::Instant::now() + LAST);
                    }
                }
            }
        });
        let (stdout, stdin) = tokio::io::split(near);
        Ok((Box::new(stdin), Box::new(stdout)))
    }
}
