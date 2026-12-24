//! A Space that cannot be reached keeps a connection open here, and a device that asks for it by
//! its route is joined to it. Both speak a protocol of their own, sealed from end to end: this
//! sees who connects from where, how much passes and when, and nothing else. It writes nothing
//! down.
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use sei_crypto::{KEY_LEN, SIGNATURE_LEN};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error, Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode},
    },
};

/// Anything larger is not one of ours.
pub const MAX_FRAME: usize = 70 * 1024;
const PER_ADDRESS: usize = 32;
const PER_SPACE: usize = 64;
/// Connections that have not said what they want.
const UNKNOWN: usize = 512;
const FIRST: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(90);
/// What one device and its Space may send each way, on average, after a first burst.
const PER_SECOND: u64 = 4 * 1024 * 1024;
const BURST: u64 = 16 * 1024 * 1024;

/// What a Space signs, together with the nonce it is given, to have its route.
pub const PURPOSE: &str = "sei-relay-host-v1";
/// A hint in the clear, as the Space itself could give one: it is not here now.
const NOT_THERE: &[u8; 5] = b"SEI\x01\x03";

type Ws = WebSocketStream<TcpStream>;

#[derive(Default)]
struct State {
    addresses: HashMap<IpAddr, usize>,
    /// By route: where to tell a Space about its next visitor, and how many it has.
    spaces: HashMap<String, Space>,
    /// By visitor: who waits for the Space's own connection for it.
    awaited: HashMap<String, oneshot::Sender<Ws>>,
    unknown: usize,
}

struct Space {
    generation: u64,
    tell: mpsc::Sender<[u8; 16]>,
    visitors: usize,
}

type Shared = Arc<Mutex<State>>;

/// Counts something out again when it is dropped.
struct Counted<F: FnMut(&mut State)>(Shared, F);

impl<F: FnMut(&mut State)> Drop for Counted<F> {
    fn drop(&mut self) {
        (self.1)(&mut self.0.lock().unwrap());
    }
}

pub async fn serve(listener: TcpListener) {
    let shared = Shared::default();
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            // Out of descriptors, most likely; some connection will end.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let known = {
            let mut state = shared.lock().unwrap();
            if state.unknown >= UNKNOWN {
                continue;
            }
            state.unknown += 1;
            Counted(shared.clone(), |state: &mut State| state.unknown -= 1)
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let asked = timeout(FIRST, wanted(stream, peer.ip().to_canonical(), &shared)).await;
            drop(known);
            match asked {
                Ok(Some((ws, Wanted::Host, _counted))) => host(ws, &shared).await,
                Ok(Some((ws, Wanted::Link(route), _counted))) => link(ws, &shared, route).await,
                Ok(Some((ws, Wanted::Visit(waiting), _))) => {
                    let _ = waiting.send(ws);
                }
                _ => {}
            }
        });
    }
}

enum Wanted {
    Host,
    Link(String),
    Visit(oneshot::Sender<Ws>),
}

type Slot = Counted<Box<dyn FnMut(&mut State) + Send>>;

async fn wanted(
    mut stream: TcpStream,
    peer: IpAddr,
    shared: &Shared,
) -> Option<(Ws, Wanted, Option<Slot>)> {
    const HEALTH: &[u8] = b"GET /healthz ";
    let mut start = [0; HEALTH.len()];
    loop {
        match stream.peek(&mut start).await.ok()? {
            0 => return None,
            n if n < start.len() && HEALTH.starts_with(&start[..n]) => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            _ => break,
        }
    }
    if start == HEALTH {
        let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\nconnection: close\r\n\r\nok\n";
        let _ = stream.write_all(ok).await;
        return None;
    }
    let mut found = None;
    #[allow(clippy::result_large_err)] // The library's own signature.
    let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        // A proxy on this machine says whom it speaks for; anybody else could only claim to.
        let from = (request.headers().get("x-forwarded-for"))
            .filter(|_| peer.is_loopback())
            .and_then(|list| list.to_str().ok()?.rsplit(',').next()?.trim().parse().ok())
            .map_or(peer, |ip: IpAddr| ip.to_canonical());
        match find(shared, block(from), request.uri().path()) {
            Ok(wanted) => {
                found = Some(wanted);
                Ok(response)
            }
            Err(status) => {
                let mut refusal = ErrorResponse::new(None);
                *refusal.status_mut() = status;
                Err(refusal)
            }
        }
    };
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let ws = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(limits)).await;
    let (wanted, slot) = found?;
    Some((ws.ok()?, wanted, slot))
}

/// Whoever has one address of the newer kind has a whole block of them.
fn block(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(ip) => Ipv4Addr::into(ip),
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX)).into(),
    }
}

fn find(shared: &Shared, from: IpAddr, path: &str) -> Result<(Wanted, Option<Slot>), StatusCode> {
    let mut state = shared.lock().unwrap();
    // Only the Space that was told about a visitor knows its name.
    if let Some(visitor) = path.strip_prefix("/v1/visit/") {
        let waiting = (state.awaited.remove(visitor)).ok_or(StatusCode::NOT_FOUND)?;
        return Ok((Wanted::Visit(waiting), None));
    }
    let wanted = match path.strip_prefix("/v1/link/") {
        Some(route) if route.len() <= 64 => Wanted::Link(route.to_owned()),
        None if path == "/v1/host" => Wanted::Host,
        _ => return Err(StatusCode::NOT_FOUND),
    };
    let count = state.addresses.entry(from).or_default();
    if *count >= PER_ADDRESS {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    *count += 1;
    let out: Box<dyn FnMut(&mut State) + Send> = Box::new(move |state| {
        if let Some(count) = state.addresses.get_mut(&from) {
            *count -= 1;
            if *count == 0 {
                state.addresses.remove(&from);
            }
        }
    });
    Ok((wanted, Some(Counted(shared.clone(), out))))
}

/// Keep a Space's connection, and tell it about each visitor.
async fn host(mut ws: Ws, shared: &Shared) {
    let Ok(nonce) = sei_crypto::random::<32>() else {
        return;
    };
    let proof = async {
        ws.send(Message::Binary(nonce.to_vec().into())).await.ok()?;
        loop {
            match ws.next().await?.ok()? {
                Message::Binary(proof) => return Some(proof),
                Message::Ping(_) | Message::Pong(_) => {}
                _ => return None,
            }
        }
    };
    let Ok(Some(proof)) = timeout(FIRST, proof).await else {
        return;
    };
    let Some(route) = proven(&proof, &nonce) else {
        return;
    };
    let (tell, mut told) = mpsc::channel(PER_SPACE);
    let generation = u64::from_be_bytes(nonce[..8].try_into().expect("8 bytes"));
    {
        // A Space that connects again takes the place of what is left of its old connection.
        let mut state = shared.lock().unwrap();
        let visitors = state.spaces.get(&route).map_or(0, |space| space.visitors);
        let space = Space {
            generation,
            tell,
            visitors,
        };
        state.spaces.insert(route.clone(), space);
    }
    let _registered = Counted(shared.clone(), move |state: &mut State| {
        if (state.spaces.get(&route)).is_some_and(|space| space.generation == generation) {
            state.spaces.remove(&route);
        }
    });
    // It is reachable from now on.
    if ws.send(Message::Binary(Vec::new().into())).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            visitor = told.recv() => {
                let Some(visitor) = visitor else { return };
                let name = Message::Binary(visitor.to_vec().into());
                if !matches!(timeout(FIRST, ws.send(name)).await, Ok(Ok(()))) {
                    return;
                }
            }
            said = timeout(IDLE, ws.next()) => match said {
                Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
                _ => return,
            },
        }
    }
}

/// The route of whoever proved to hold its key.
fn proven(proof: &[u8], nonce: &[u8]) -> Option<String> {
    let (key, signature) = proof.split_at_checked(KEY_LEN)?;
    let key: [u8; KEY_LEN] = key.try_into().ok()?;
    let signature: [u8; SIGNATURE_LEN] = signature.try_into().ok()?;
    sei_crypto::verify(&key, PURPOSE, nonce, &signature)
        .then(|| BASE64URL_NOPAD.encode(&Sha256::digest(key)[..16]))
}

/// Join a visitor to the Space it asks for. What it says meanwhile waits in its connection.
async fn link(mut ws: Ws, shared: &Shared, route: String) {
    let Some((space, _visiting, _waiting)) = announce(shared, &route) else {
        let said = async {
            ws.send(Message::Binary(NOT_THERE.to_vec().into())).await?;
            ws.close(None).await
        };
        let _ = timeout(FIRST, said).await;
        return;
    };
    let Ok(Ok(space)) = timeout(FIRST, space).await else {
        return;
    };
    let ((mut to_up, mut from_up), (mut to_down, mut from_down)) = (ws.split(), space.split());
    // Each direction waits for its own reader, so nothing piles up here.
    let (up, down) = tokio::select! {
        why = pump(&mut from_up, &mut to_down) => (why, CloseCode::Normal),
        why = pump(&mut from_down, &mut to_up) => (CloseCode::Normal, why),
    };
    let close = |code| {
        Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        }))
    };
    let _ = timeout(FIRST, async {
        tokio::join!(to_up.send(close(up)), to_down.send(close(down)))
    })
    .await;
}

type Released = Counted<Box<dyn FnMut(&mut State) + Send>>;

fn announce(shared: &Shared, route: &str) -> Option<(oneshot::Receiver<Ws>, Released, Released)> {
    let visitor = sei_crypto::random::<16>().ok()?;
    let name = HEXLOWER.encode(&visitor);
    let mut state = shared.lock().unwrap();
    let space = state.spaces.get_mut(route)?;
    if space.visitors >= PER_SPACE || space.tell.try_send(visitor).is_err() {
        return None;
    }
    space.visitors += 1;
    let (found, wait) = oneshot::channel();
    state.awaited.insert(name.clone(), found);
    let route = route.to_owned();
    let gone: Box<dyn FnMut(&mut State) + Send> = Box::new(move |state| {
        if let Some(space) = state.spaces.get_mut(&route) {
            space.visitors = space.visitors.saturating_sub(1);
        }
    });
    let given_up: Box<dyn FnMut(&mut State) + Send> = Box::new(move |state| {
        state.awaited.remove(&name);
    });
    Some((
        wait,
        Counted(shared.clone(), gone),
        Counted(shared.clone(), given_up),
    ))
}

/// Carry messages one way until that ends, and say what the sender is to be told.
async fn pump(
    from: &mut (impl Stream<Item = Result<Message, Error>> + Unpin),
    to: &mut (impl Sink<Message, Error = Error> + Unpin),
) -> CloseCode {
    let (start, mut sent) = (Instant::now(), 0);
    loop {
        let message = match timeout(IDLE, from.next()).await {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(Error::Capacity(_)))) => return CloseCode::Size,
            Ok(_) => return CloseCode::Normal,
            Err(_) => return CloseCode::Away,
        };
        match message {
            Message::Binary(_) => {}
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => return CloseCode::Normal,
            _ => return CloseCode::Unsupported,
        }
        sent += message.len() as u64;
        // It is slowed down, not cut off.
        let due = Duration::from_secs_f64(sent.saturating_sub(BURST) as f64 / PER_SECOND as f64);
        tokio::time::sleep_until(start + due).await;
        if !matches!(timeout(IDLE, to.send(message)).await, Ok(Ok(()))) {
            return CloseCode::Normal;
        }
    }
}
