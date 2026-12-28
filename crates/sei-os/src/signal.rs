//! How a process is asked to end.
use std::io;

/// Hears that this process should end, from the system or a person.
pub struct Terminate {
    #[cfg(unix)]
    asked: tokio::signal::unix::Signal,
    /// Only a console tells: that it closes, that Windows does, or that somebody wants the end.
    #[cfg(windows)]
    asked: (
        tokio::signal::windows::CtrlClose,
        tokio::signal::windows::CtrlShutdown,
        tokio::signal::windows::CtrlBreak,
    ),
}

impl Terminate {
    pub fn new() -> io::Result<Self> {
        #[cfg(unix)]
        use tokio::signal::unix::{SignalKind, signal};
        #[cfg(windows)]
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
        Ok(Self {
            #[cfg(unix)]
            asked: signal(SignalKind::terminate())?,
            #[cfg(windows)]
            asked: (ctrl_close()?, ctrl_shutdown()?, ctrl_break()?),
        })
    }

    pub async fn recv(&mut self) {
        #[cfg(unix)]
        self.asked.recv().await;
        #[cfg(windows)]
        tokio::select! {
            _ = self.asked.0.recv() => {}
            _ = self.asked.1.recv() => {}
            _ = self.asked.2.recv() => {}
        }
    }
}
