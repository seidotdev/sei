//! Length-prefixed frames: a big-endian `u32` length, then that many bytes of JSON.
use sei_types::envelope::Envelope;
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Largest frame accepted on a local socket. Checked before any buffer is allocated.
pub const MAX_FRAME: u32 = 4 * 1024 * 1024;

/// Read one frame. `None` means the peer closed cleanly between frames.
pub async fn read<R: AsyncReadExt + Unpin>(reader: &mut R) -> io::Result<Option<Envelope>> {
    let Some(body) = read_body(reader).await? else {
        return Ok(None);
    };
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The same, without looking at what the frame says.
pub async fn read_body<R: AsyncReadExt + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(header);
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds 4 MiB",
        ));
    }
    let mut body = vec![0; len as usize];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

pub async fn write<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    envelope: &Envelope,
) -> io::Result<()> {
    write_body(writer, &serde_json::to_vec(envelope)?).await
}

pub async fn write_body<W: AsyncWriteExt + Unpin>(writer: &mut W, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len())
        .ok()
        .filter(|len| *len <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds 4 MiB"))?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}
