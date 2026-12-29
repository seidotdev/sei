//! The terminal this command runs in, on Unix.
use super::RESTORE;
use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use std::io::{self, IsTerminal, Read, Write};
use tokio::signal::unix::{Signal, SignalKind, signal};

pub fn size() -> Option<(u16, u16)> {
    let size = rustix::termios::tcgetwinsize(io::stdout()).ok()?;
    (size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col, size.ws_row))
}

/// Passes every key on until dropped, also those that would stop this command.
pub struct Raw(Termios);

impl Raw {
    /// Nothing where there is no terminal.
    pub fn enter() -> io::Result<Option<Self>> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(None);
        }
        let before = tcgetattr(io::stdin())?;
        let mut raw = before.clone();
        cfmakeraw(&mut raw);
        tcsetattr(io::stdin(), SetArg::TCSANOW, &raw)?;
        Ok(Some(Self(before)))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = io::stdout().write_all(RESTORE.as_bytes());
        let _ = io::stdout().flush();
        let _ = tcsetattr(io::stdin(), SetArg::TCSANOW, &self.0);
    }
}

pub fn read(keys: &mut [u8], _: bool) -> Option<usize> {
    io::stdin().read(keys).ok()
}

/// Says when the terminal may have another size.
pub struct Changed(Signal);

impl Changed {
    pub fn new() -> io::Result<Self> {
        signal(SignalKind::window_change()).map(Self)
    }

    pub async fn wait(&mut self) -> Option<()> {
        self.0.recv().await
    }
}

pub struct Out;

impl Out {
    pub fn new(_: bool) -> Self {
        Self
    }

    pub fn show(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()
    }
}
