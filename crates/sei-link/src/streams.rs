//! Many byte streams over one connection between a Space and a Worker on another machine. Either
//! side opens them.
use crate::{
    blob, frame,
    peer::{self, Class, classed},
};
use std::{future::poll_fn, io, task::Poll, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream},
    net::UnixStream,
    sync::{mpsc, oneshot},
};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use yamux::{Config, Connection, Mode};

pub trait Bytes: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Bytes for T {}
/// One of either kind of connection.
pub type Stream = Box<dyn Bytes>;
type Open = oneshot::Sender<Compat<yamux::Stream>>;

/// Well inside a frame, and small enough that nothing waits long behind it.
const PIECE: usize = 64 * 1024;
/// Shorter ones hardly get smaller.
const SMALL: usize = 512;
/// How many streams may be open at once.
const MOST: usize = 4096;
/// The first message on a stream says what it is for.
const MAX_HEAD: u32 = 1024 * 1024;
const PLAIN: u8 = 0;
const PACKED: u8 = 1;
/// How long whoever opened a stream may take to say what for.
pub const SOON: Duration = Duration::from_secs(10);

/// Opens streams for as long as the connection lasts.
#[derive(Clone)]
pub struct Opener(Way);

#[derive(Clone)]
enum Way {
    Frames(mpsc::Sender<Open>),
    Peer(peer::Connection),
}

/// The streams of `connection`: what opens them there, and those that the other side opens.
pub fn of(connection: peer::Connection) -> (Opener, mpsc::Receiver<Stream>) {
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

fn gone() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the connection ended")
}

impl Opener {
    /// For a side that gets the other's streams elsewhere.
    pub fn on(connection: peer::Connection) -> Self {
        Self(Way::Peer(connection))
    }

    /// A new stream, which starts with `head`.
    pub async fn open(&self, head: &serde_json::Value, class: Class) -> io::Result<Stream> {
        let mut stream: Stream = match &self.0 {
            Way::Frames(opens) => {
                let (reply, stream) = oneshot::channel();
                opens.send(reply).await.map_err(|_| gone())?;
                Box::new(stream.await.map_err(|_| gone())?)
            }
            Way::Peer(connection) => Box::new(connection.open(class).await.map_err(|_| gone())?),
        };
        say(&mut stream, head).await?;
        Ok(stream)
    }

    pub fn is_open(&self) -> bool {
        match &self.0 {
            Way::Frames(opens) => !opens.is_closed(),
            Way::Peer(connection) => !connection.is_closed(),
        }
    }

    /// End the connection, and with it every stream.
    pub fn close(&self) {
        if let Way::Peer(connection) = &self.0 {
            connection.close();
        }
    }

    /// Resolves once the connection has ended.
    pub async fn closed(&self) {
        match &self.0 {
            Way::Frames(opens) => opens.closed().await,
            Way::Peer(connection) => drop(connection.closed().await),
        }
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

/// Use `framed`, which carries frames to the other side, for streams. The two sides differ in
/// `first`. Ends when the connection does.
pub fn over(framed: UnixStream, first: bool) -> (Opener, mpsc::Receiver<Stream>) {
    let (near, far) = tokio::io::duplex(4 * PIECE);
    let (opener, opens) = mpsc::channel(32);
    let (inbound, streams) = mpsc::channel(32);
    tokio::spawn(async move {
        tokio::select! {
            _ = carry(framed, far) => {}
            _ = drive(near, first, opens, inbound) => {}
        }
    });
    (Opener(Way::Frames(opener)), streams)
}

async fn carry(framed: UnixStream, far: DuplexStream) -> io::Result<()> {
    let (mut read, mut write) = framed.into_split();
    let (mut out, mut into) = tokio::io::split(far);
    let outward = async {
        let mut piece = vec![0; PIECE];
        loop {
            let n = out.read(&mut piece).await?;
            if n == 0 {
                return Ok(());
            }
            let packed = (n > SMALL)
                .then(|| zstd::bulk::compress(&piece[..n], 1).ok())
                .flatten()
                .filter(|packed| packed.len() < n);
            let (how, body) = match &packed {
                Some(packed) => (PACKED, &packed[..]),
                None => (PLAIN, &piece[..n]),
            };
            frame::write_body(&mut write, &[&[blob::MARK, how], body].concat()).await?;
        }
    };
    let inward = async {
        loop {
            let Some(body) = frame::read_body(&mut read).await? else {
                return Ok(());
            };
            match body.split_first_chunk() {
                Some(([blob::MARK, PLAIN], piece)) => into.write_all(piece).await?,
                Some(([blob::MARK, PACKED], piece)) => {
                    let piece = zstd::bulk::decompress(piece, PIECE)?;
                    into.write_all(&piece).await?;
                }
                // Such as why the other side ends this.
                _ => return Err(io::Error::other(String::from_utf8_lossy(&body))),
            }
        }
    };
    tokio::select! { done = outward => done, done = inward => done }
}

/// Drive the connection. Only this has it, and both sides may open streams.
async fn drive(
    near: DuplexStream,
    first: bool,
    mut opens: mpsc::Receiver<Open>,
    inbound: mpsc::Sender<Stream>,
) {
    let mut config = Config::default();
    config.set_max_num_streams(MOST);
    let mode = if first { Mode::Client } else { Mode::Server };
    let mut mux = Connection::new(near.compat(), config, mode);
    let mut opening: Option<Open> = None;
    loop {
        let next = poll_fn(|cx| {
            if opening.as_ref().is_none_or(Open::is_closed) {
                opening = match opens.poll_recv(cx) {
                    Poll::Ready(Some(open)) => Some(open),
                    Poll::Ready(None) => return Poll::Ready(None),
                    Poll::Pending => None,
                };
            }
            if opening.is_some()
                && let Poll::Ready(stream) = mux.poll_new_outbound(cx)
            {
                let Ok(stream) = stream else {
                    return Poll::Ready(None);
                };
                let _ = opening.take().expect("just seen").send(stream.compat());
                cx.waker().wake_by_ref();
            }
            match mux.poll_next_inbound(cx) {
                Poll::Ready(Some(Ok(stream))) => Poll::Ready(Some(stream)),
                Poll::Ready(_) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        });
        let Some(stream) = next.await else { return };
        // One that nobody takes ends here, and the connection goes on.
        let _ = inbound.try_send(Box::new(stream.compat()));
    }
}

#[cfg(test)]
#[tokio::test]
async fn both_sides_open_streams_and_a_slow_one_holds_nobody_up() {
    let (a, b) = UnixStream::pair().unwrap();
    let ((here, mut to_here), (there, mut to_there)) = (over(a, true), over(b, false));
    let head = serde_json::json!({ "op": "pull" });
    let mut slow = here.open(&head, Class::Bulk).await.unwrap();
    let mut slow_there = to_there.recv().await.unwrap();
    let said: serde_json::Value = hear(&mut slow_there).await.unwrap();
    assert_eq!(said, head);
    // Nobody reads this one, and it is more than fits anywhere.
    let big: Vec<u8> = (0..8 << 20)
        .map(|n: u32| (n.wrapping_mul(n) >> 7) as u8)
        .collect();
    let sent = big.clone();
    let sending = tokio::spawn(async move {
        slow_there.write_all(&sent).await.unwrap();
        slow_there.shutdown().await.unwrap();
    });
    let mut back = there
        .open(&serde_json::json!({ "op": "proxy" }), Class::Terminal)
        .await
        .unwrap();
    let mut back_here = to_here.recv().await.unwrap();
    let _: serde_json::Value = hear(&mut back_here).await.unwrap();
    back.write_all(b"still here").await.unwrap();
    back.shutdown().await.unwrap();
    let mut told = String::new();
    back_here.read_to_string(&mut told).await.unwrap();
    assert_eq!(told, "still here");
    let mut got = Vec::new();
    slow.read_to_end(&mut got).await.unwrap();
    sending.await.unwrap();
    assert!(got == big);
    drop(here);
    there.closed().await;
}
