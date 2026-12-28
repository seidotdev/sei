//! A terminal in this one.
use crate::{fail, open};
use sei_link::terminal::Said;
use sei_types::id::WorkspaceSurfaceId;
use std::{io, path::Path, time::Duration};
use tokio::sync::mpsc;

#[cfg(unix)]
#[path = "attached/unix.rs"]
mod screen;
#[cfg(windows)]
#[path = "attached/windows.rs"]
mod screen;
pub(super) use screen::size;
use screen::{Changed, Raw};

/// Ctrl-], as in telnet.
const LEAVE: u8 = 0x1d;
/// How long the last keys may take to arrive.
const LAST: Duration = Duration::from_secs(5);
/// Whatever the other terminal had switched on is off again in this one.
const RESTORE: &str = "\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1l\
    \x1b>\x1b[?25h\x1b[m\r\n";

pub(super) async fn attach(home: &Path, id: WorkspaceSurfaceId) -> Result<(), (u8, String)> {
    let mut connection = open(home).await.map_err(fail)?;
    let raw = Raw::enter().map_err(|e| (1, e.to_string()))?;
    let interactive = raw.is_some();
    let (say, said) = mpsc::channel(16);
    let (leave, mut left) = mpsc::channel::<()>(1);
    let typed = say.clone();
    // It blocks in its read, so it ends with this process.
    std::thread::spawn(move || {
        let mut keys = [0; 4096];
        while let Some(n @ 1..) = screen::read(&mut keys, interactive) {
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
        let mut changed = Changed::new().map_err(|e| (1, e.to_string()))?;
        tokio::spawn(async move {
            while changed.wait().await.is_some() {
                if let Some((cols, rows)) = size()
                    && say.send(Said::Resize(cols, rows).frame(id)).await.is_err()
                {
                    break;
                }
            }
        });
    }
    let mut out = screen::Out::new(interactive);
    let using = connection.terminal(id, size().filter(|_| interactive), said, |said| {
        let (Said::Data(bytes) | Said::Redraw(bytes)) = said else {
            return Ok(());
        };
        out.show(bytes)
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
