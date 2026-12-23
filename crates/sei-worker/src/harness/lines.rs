//! One JSON value per line, in both directions, over a vendor's stdio.
use std::io;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    process::ChildStdout,
    sync::mpsc,
};

/// A longer line ends the connection instead of growing without bound.
const MAX_LINE: usize = 64 * 1024 * 1024;

/// Write what is sent to `lines`, so that a sender never waits for the vendor to read. Stdin
/// closes with the last sender.
pub async fn feed(mut stdin: impl AsyncWrite + Unpin, mut lines: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(line) = lines.recv().await {
        if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
}

pub struct Lines<R = ChildStdout> {
    output: BufReader<R>,
    line: Vec<u8>,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    pub fn new(output: R) -> Self {
        Self {
            output: BufReader::new(output),
            line: Vec::new(),
        }
    }

    /// One line, without its end. Cancel safe: what was read stays in `self.line`.
    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let chunk = self.output.fill_buf().await?;
            if chunk.is_empty() {
                // A line without its end was cut off, so it is not a frame.
                return Ok(None);
            }
            let end = chunk.iter().position(|b| *b == b'\n');
            let taken = end.unwrap_or(chunk.len());
            self.line.extend_from_slice(&chunk[..taken]);
            self.output.consume(end.map_or(taken, |end| end + 1));
            if self.line.len() > MAX_LINE {
                return Err(io::Error::other("a frame is too long"));
            }
            if end.is_some() {
                return Ok(Some(std::mem::take(&mut self.line)));
            }
        }
    }
}
