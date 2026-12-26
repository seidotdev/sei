//! Many byte streams over one connection between a Space and a Worker on another machine. Either
//! side opens them.
use crate::peer::{Class, Connection, classed};
use std::{io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};

pub trait Bytes: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Bytes for T {}
pub type Stream = Box<dyn Bytes>;

/// The first message on a stream says what it is for.
const MAX_HEAD: u32 = 1024 * 1024;
/// How long whoever opened a stream may take to say what for.
pub const SOON: Duration = Duration::from_secs(10);

/// Opens streams for as long as the connection lasts.
#[derive(Clone)]
pub struct Opener(Connection);

/// The streams of `connection`: what opens them there, and those that the other side opens.
pub fn of(connection: Connection) -> (Opener, mpsc::Receiver<Stream>) {
    let (inbound, streams) = mpsc::channel(32);
    let from = connection.clone();
    tokio::spawn(async move {
        while let Some(stream) = from.next().await {
            let inbound = inbound.clone();
            tokio::spawn(async move {
                if let Some((_, stream)) = classed(stream).await {
                    let _ = inbound.send(Box::new(stream) as Stream).await;
                }
            });
        }
    });
    (Opener::on(connection), streams)
}

impl Opener {
    /// For a side that gets the other's streams elsewhere.
    pub fn on(connection: Connection) -> Self {
        Self(connection)
    }

    /// A new stream, which starts with `head`.
    pub async fn open(&self, head: &serde_json::Value, class: Class) -> io::Result<Stream> {
        let gone = |_| io::Error::new(io::ErrorKind::BrokenPipe, "the connection ended");
        let mut stream = self.0.open(class).await.map_err(gone)?;
        say(&mut stream, head).await?;
        Ok(Box::new(stream))
    }

    pub fn is_open(&self) -> bool {
        !self.0.is_closed()
    }

    /// End the connection, and with it every stream.
    pub fn close(&self) {
        self.0.close();
    }

    /// Resolves once the connection has ended.
    pub async fn closed(&self) {
        self.0.closed().await;
    }
}

/// Send one JSON message.
pub async fn say(
    to: &mut (impl tokio::io::AsyncWrite + Unpin),
    what: &serde_json::Value,
) -> io::Result<()> {
    let body = serde_json::to_vec(what)?;
    let len = u32::try_from(body.len())
        .ok()
        .filter(|len| *len <= MAX_HEAD);
    to.write_u32(len.ok_or_else(|| io::Error::other("the message is too long"))?)
        .await?;
    to.write_all(&body).await?;
    to.flush().await
}

/// Read one JSON message.
pub async fn hear<T: serde::de::DeserializeOwned>(
    from: &mut (impl tokio::io::AsyncRead + Unpin),
) -> io::Result<T> {
    let len = from.read_u32().await?;
    if len > MAX_HEAD {
        return Err(io::Error::other("the message is too long"));
    }
    let mut body = vec![0; len as usize];
    from.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}
