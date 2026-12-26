//! The encrypted connection to a Space on another machine: WebSocket messages that carry nothing
//! but the handshake and sealed records.
//!
//! Whoever carries them, a relay above all, may drop, delay, repeat or invent messages. So only
//! what arrives sealed decides anything that lasts.
use crate::{blob, frame, local::LinkError, offer::Paths, peer::Way, terminal};
use futures_util::{
    SinkExt, StreamExt,
    stream::{FuturesUnordered, SplitSink},
};
pub use sei_client_core::hail::{Greeting, NOT_FOR_ME, NOT_KNOWN, NOT_THERE, PATH, Pair, Standing};
use sei_client_core::hail::{HINT, Hail, READY};
use sei_crypto::{Channel, Identity, MAX_MESSAGE, PublicKey, Responder, Secure};
use sei_types::{
    error::{ErrorCode, SeiError},
    schema::DeviceTransport,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream,
    tungstenite::{
        self, Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        protocol::WebSocketConfig,
    },
};

/// How long either side may take before the connection is verified.
pub const HANDSHAKE: Duration = Duration::from_secs(5);
const RESEND: Duration = Duration::from_secs(1);
const PING: Duration = Duration::from_secs(25);
/// Three pings without an answer.
const SILENCE: Duration = Duration::from_secs(80);
/// How long one message may wait for a side that does not read.
const STALLED: Duration = Duration::from_secs(5);

pub type Outgoing = MaybeTlsStream<TcpStream>;
pub type Socket<S> = WebSocketStream<S>;

fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

fn lost(e: tungstenite::Error) -> LinkError {
    LinkError::Unreachable(e.to_string())
}

fn broken(e: sei_crypto::Error) -> LinkError {
    LinkError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn refused(code: ErrorCode, message: &str) -> LinkError {
    LinkError::Refused(SeiError {
        code,
        message: message.into(),
        retryable: false,
        details: None,
    })
}

fn late() -> LinkError {
    LinkError::Unreachable("it did not answer in time".into())
}

/// Take a network connection as a WebSocket. A web page always names its origin, so only the pages
/// in `origins` can make one, and one that had its own name point here names that as the host.
/// Who asks for the standard entrance in the open is told `about` it, and nothing more: a run
/// goes through the verified connection.
pub async fn accept(
    mut stream: TcpStream,
    about: &Value,
    names: &[String],
    origins: &[String],
) -> Result<WebSocketStream<TcpStream>, LinkError> {
    let _ = stream.set_nodelay(true);
    if (timeout(HANDSHAKE, in_the_open(&mut stream, about))
        .await
        .map_err(|_| late())?)
    .map_err(LinkError::Io)?
    {
        return Err(refused(
            ErrorCode::Unauthorized,
            "that was not a verified connection",
        ));
    }
    #[allow(clippy::result_large_err)] // The library's own signature.
    let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let headers = request.headers();
        let host = headers.get("host").and_then(|h| h.to_str().ok());
        let refuse = |status| {
            let mut refusal = ErrorResponse::new(None);
            *refusal.status_mut() = status;
            Err(refusal)
        };
        if request.uri().path() != PATH {
            return refuse(StatusCode::NOT_FOUND);
        }
        let page = match headers.get("origin") {
            Some(origin) => origins.iter().any(|known| origin == known.as_str()),
            None => !headers.contains_key("cookie"),
        };
        if !page || !host.is_some_and(|host| named(host, names)) {
            return refuse(StatusCode::FORBIDDEN);
        }
        Ok(response)
    };
    let upgraded = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(limits()));
    (timeout(HANDSHAKE, upgraded).await.map_err(|_| late())?).map_err(lost)
}

/// Answer a plain request for the standard entrance, and say whether it was one.
async fn in_the_open(stream: &mut TcpStream, about: &Value) -> io::Result<bool> {
    const ASKS: [&[u8]; 3] = [b"GET /ag-ui/capabilities ", b"POST /ag-ui ", b"GET /ag-ui "];
    let mut start = [0; 24];
    let found = loop {
        let read = stream.peek(&mut start).await?;
        let first = ASKS.iter().position(|ask| start[..read].starts_with(ask));
        // More has to come only while it can still become one of them.
        let open = ASKS
            .iter()
            .any(|ask| ask.len() > read && ask.starts_with(&start[..read]));
        if first.is_some() || read == 0 || !open {
            break first;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let Some(which) = found else {
        return Ok(false);
    };
    let (status, body) = match which {
        0 => ("200 OK", about.clone()),
        _ => (
            "401 Unauthorized",
            json!({ "error": { "code": ErrorCode::Unauthorized,
                "message": "pair this device first, and send runs through its connection" } }),
        ),
    };
    let body = body.to_string();
    let answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(answer.as_bytes()).await?;
    stream.shutdown().await?;
    // Closing with something unread would take the answer away again. A request has 4 MiB at most.
    let mut rest = (&mut *stream).take(5 << 20);
    let _ = timeout(RESEND, tokio::io::copy(&mut rest, &mut tokio::io::sink())).await;
    Ok(true)
}

/// A bare address cannot be pointed elsewhere, unlike a name.
fn named(host: &str, names: &[String]) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => host,
    };
    let bare = name.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<IpAddr>().is_ok()
        || name.eq_ignore_ascii_case("localhost")
        || names.iter().any(|known| known.eq_ignore_ascii_case(name))
}

/// Open a WebSocket, for a client or towards a relay.
pub async fn open(url: &str) -> Result<WebSocketStream<Outgoing>, LinkError> {
    let tls = url.starts_with("wss:").then(trust).transpose()?;
    let made =
        tokio_tungstenite::connect_async_tls_with_config(url, Some(limits()), true, tls).await;
    made.map(|(ws, _)| ws).map_err(lost)
}

/// What this machine trusts, and the usual authorities: a phone does not tell a library which it
/// trusts. Which cryptography is used must not depend on what else is in the application.
#[expect(deprecated)]
fn trust() -> Result<Connector, LinkError> {
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let with = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(with)
        .with_safe_default_protocol_versions()
        .map_err(|e| LinkError::Unreachable(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

async fn next<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> Result<Vec<u8>, LinkError> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(message))) => return Ok(message.into()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Err(e)) => return Err(lost(e)),
            _ => return Err(LinkError::Unreachable("it closed the connection".into())),
        }
    }
}

async fn put<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    message: Vec<u8>,
) -> Result<(), LinkError> {
    ws.send(Message::Binary(message.into())).await.map_err(lost)
}

/// Somebody who sent a first message that only this Space could read.
pub struct Caller<S> {
    ws: WebSocketStream<S>,
    first: Vec<u8>,
    responder: Responder,
}

/// Read a connection's first message.
pub async fn greet<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: WebSocketStream<S>,
    me: &Identity,
) -> Result<Caller<S>, LinkError> {
    let first = (timeout(HANDSHAKE, next(&mut ws)).await).map_err(|_| late())??;
    match Responder::read(me, &first) {
        Ok(responder) => Ok(Caller {
            ws,
            first,
            responder,
        }),
        Err(e) => {
            hint(ws, NOT_FOR_ME).await;
            Err(broken(e))
        }
    }
}

async fn hint<S: AsyncRead + AsyncWrite + Unpin>(mut ws: WebSocketStream<S>, code: u8) {
    let said = async {
        put(&mut ws, [HINT.as_slice(), &[code]].concat()).await?;
        ws.close(None).await.map_err(lost)
    };
    let _ = timeout(Duration::from_secs(1), said).await;
}

impl<S: AsyncRead + AsyncWrite + Unpin> Caller<S> {
    pub fn peer(&self) -> &PublicKey {
        self.responder.peer()
    }

    pub fn greeting(&self) -> Greeting {
        serde_json::from_slice(self.responder.payload()).unwrap_or_default()
    }

    pub async fn turn_away(self) {
        hint(self.ws, NOT_KNOWN).await;
    }

    /// Say so where nobody on the way can have made it up. The device then stops for good.
    pub async fn revoked(mut self) {
        let Ok((_, answer)) = self.responder.answer(&standing(Standing::Revoked)) else {
            return;
        };
        let said = async {
            put(&mut self.ws, answer).await?;
            self.ws.close(None).await.map_err(lost)
        };
        let _ = timeout(Duration::from_secs(1), said).await;
    }

    /// Answer, and wait until the other side proves that it is there now and holds its key.
    pub async fn admit(self, as_: Standing) -> Result<Wire<S>, LinkError> {
        let Self {
            mut ws,
            first,
            responder,
        } = self;
        let (mut secure, answer) = responder.answer(&standing(as_)).map_err(broken)?;
        let ready = async {
            put(&mut ws, answer.clone()).await?;
            loop {
                let message = next(&mut ws).await?;
                // It did not get the answer yet. The same one again gives nothing away.
                if message == first {
                    put(&mut ws, answer.clone()).await?;
                    continue;
                }
                return match secure.open(&message).map_err(broken)? {
                    Some((Channel::Rpc, body)) if body == READY => Ok(()),
                    _ => Err(broken(sei_crypto::Error::Unverified)),
                };
            }
        };
        (timeout(HANDSHAKE, ready).await).map_err(|_| late())??;
        Ok(Wire { ws, secure })
    }
}

fn standing(standing: Standing) -> Vec<u8> {
    json!(standing).to_string().into_bytes()
}

/// A verified connection.
pub struct Wire<S> {
    ws: WebSocketStream<S>,
    secure: Secure,
}

/// Call the Space that holds `host` over an open WebSocket.
pub async fn call<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: WebSocketStream<S>,
    me: &Identity,
    host: &PublicKey,
    greeting: &Greeting,
) -> Result<(Wire<S>, Standing), LinkError> {
    let hail = Hail::new(me, host, greeting)?;
    let answered = async {
        put(&mut ws, hail.first.clone()).await?;
        loop {
            match timeout(RESEND, next(&mut ws)).await {
                Ok(answer) => return answer,
                Err(_) => put(&mut ws, hail.first.clone()).await?,
            }
        }
    };
    let answer = (timeout(HANDSHAKE, answered).await).map_err(|_| late())??;
    let (mut secure, standing) = hail.answered(&answer)?;
    for message in secure.seal(Channel::Rpc, READY).map_err(broken)? {
        put(&mut ws, message).await?;
    }
    Ok((Wire { ws, secure }, standing))
}

impl<S: AsyncRead + AsyncWrite + Unpin> Wire<S> {
    pub async fn send(&mut self, value: &Value) -> Result<(), LinkError> {
        let body = value.to_string().into_bytes();
        for message in self.secure.seal(Channel::Rpc, &body).map_err(broken)? {
            put(&mut self.ws, message).await?;
        }
        Ok(())
    }

    pub async fn receive(&mut self) -> Result<Value, LinkError> {
        loop {
            let message = next(&mut self.ws).await?;
            if let Some((_, body)) = self.secure.open(&message).map_err(broken)? {
                return serde_json::from_slice(&body).map_err(|e| LinkError::Io(e.into()));
            }
        }
    }

    pub async fn close(mut self) {
        let _ = timeout(Duration::from_secs(1), self.ws.close(None)).await;
    }

    /// Carry what is said between this connection and `local`, which speaks as on the Space's
    /// own socket, in frames or HTTP, until either ends or `end` gives the last frame to send, if any.
    pub async fn carry(
        self,
        local: impl AsyncRead + AsyncWrite,
        end: impl Future<Output = Vec<u8>>,
    ) -> Result<(), LinkError> {
        let (sink, mut stream) = self.ws.split();
        let (mut read, mut write) = tokio::io::split(local);
        // Never held across an await: each direction has its own counter in it.
        let secure = Mutex::new(self.secure);
        let inward = async {
            let mut raw = false;
            loop {
                let message = match (timeout(SILENCE, stream.next()).await).map_err(|_| late())? {
                    Some(Ok(Message::Binary(message))) => message,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Err(e)) => return Err(lost(e)),
                    _ => return Ok(()),
                };
                let opened = secure.lock().unwrap().open(&message).map_err(broken)?;
                match opened {
                    Some((Channel::Http, body)) => {
                        raw = true;
                        write.write_all(&body).await?;
                    }
                    // Why the connection ends. HTTP has no place for it.
                    Some(_) if raw => return Ok(()),
                    Some((Channel::Rpc, body)) => frame::write_body(&mut write, &body).await?,
                    Some((channel, mut body)) => {
                        let mark = match channel {
                            Channel::Terminal => terminal::MARK,
                            _ => blob::MARK,
                        };
                        body.insert(0, mark);
                        frame::write_body(&mut write, &body).await?;
                    }
                    None => {}
                }
            }
        };
        let mut sink = Sealing {
            sink,
            secure: &secure,
        };
        let outward = async {
            let mut ping = tokio::time::interval_at(Instant::now() + PING, PING);
            let mut first = [0];
            let started = loop {
                tokio::select! {
                    started = read.read(&mut first) => break started?,
                    _ = ping.tick() => sink.put(Message::Ping(Vec::new().into())).await?,
                }
            };
            // The length of a frame starts with a zero, and nothing in HTTP does.
            let raw = first != [0];
            let mut read = (&first[..started]).chain(&mut read);
            loop {
                // The pinned read survives a ping: a frame half read must not be lost.
                let reading = async {
                    match raw {
                        true => piece(&mut read).await,
                        false => frame::read_body(&mut read).await,
                    }
                };
                tokio::pin!(reading);
                let body = loop {
                    tokio::select! {
                        body = &mut reading => break body?,
                        _ = ping.tick() => sink.put(Message::Ping(Vec::new().into())).await?,
                    }
                };
                let Some(body) = body else { return Ok(()) };
                match raw {
                    true => sink.seal_as(Channel::Http, &body).await?,
                    false => sink.seal(&body).await?,
                }
            }
        };
        let (result, last) = tokio::select! {
            // Also while a message still waits for a side that does not read.
            biased;
            last = end => (Ok(()), Some(last)),
            result = inward => (result, None),
            result = outward => (result, None),
        };
        let _ = timeout(Duration::from_millis(500), async {
            if let Some(last) = last.filter(|last| !last.is_empty()) {
                sink.seal(&last).await?;
            }
            sink.sink.close().await.map_err(lost)
        })
        .await;
        result
    }
}

/// What there is to read now, or `None` at the end.
async fn piece(read: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Vec<u8>>> {
    let mut piece = Vec::with_capacity(60 << 10);
    let read = read.read_buf(&mut piece).await?;
    Ok((read > 0).then_some(piece))
}

struct Sealing<'a, S> {
    sink: SplitSink<WebSocketStream<S>, Message>,
    secure: &'a Mutex<Secure>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Sealing<'_, S> {
    async fn put(&mut self, message: Message) -> Result<(), LinkError> {
        let sent = timeout(STALLED, self.sink.send(message)).await;
        sent.map_err(|_| {
            refused(
                ErrorCode::SlowConsumer,
                "the other side does not read what it asked for",
            )
        })?
        .map_err(lost)
    }

    async fn seal(&mut self, body: &[u8]) -> Result<(), LinkError> {
        let (channel, body) = match body.split_first() {
            Some((&blob::MARK, piece)) => (Channel::Blob, piece),
            Some((&terminal::MARK, said)) => (Channel::Terminal, said),
            _ => (Channel::Rpc, body),
        };
        self.seal_as(channel, body).await
    }

    async fn seal_as(&mut self, channel: Channel, body: &[u8]) -> Result<(), LinkError> {
        let sealed = self.secure.lock().unwrap().seal(channel, body);
        for message in sealed.map_err(broken)? {
            self.put(Message::Binary(message.into())).await?;
        }
        Ok(())
    }
}

/// A Space's place at a relay.
pub struct Waiting {
    ws: WebSocketStream<Outgoing>,
    url: String,
    ping: tokio::time::Interval,
}

impl Waiting {
    pub async fn at(url: &str, signing: &sei_crypto::Signer) -> Result<Self, LinkError> {
        let taken = async {
            let mut ws = open(&format!("{url}/v1/host")).await?;
            let nonce = next(&mut ws).await?;
            // A relay could have another one's nonce signed and take the place there. It would
            // only see what any relay does.
            let signature = signing.sign("sei-relay-host-v1", &nonce);
            put(&mut ws, [&signing.public()[..], &signature].concat()).await?;
            next(&mut ws).await?;
            Ok::<_, LinkError>(ws)
        };
        let ws = (timeout(HANDSHAKE, taken).await.map_err(|_| late())?)?;
        Ok(Self {
            ws,
            url: url.to_owned(),
            ping: tokio::time::interval_at(Instant::now() + PING, PING),
        })
    }

    /// Wait for a device that asks for this Space, and give the way to it.
    pub async fn next(
        &mut self,
    ) -> Result<impl Future<Output = Result<WebSocketStream<Outgoing>, LinkError>> + use<>, LinkError>
    {
        loop {
            let said = tokio::select! {
                said = timeout(SILENCE, self.ws.next()) => said.map_err(|_| late())?,
                _ = self.ping.tick() => {
                    (self.ws.send(Message::Ping(Vec::new().into())).await).map_err(lost)?;
                    continue;
                }
            };
            match said {
                Some(Ok(Message::Binary(visitor))) => {
                    let name = data_encoding::HEXLOWER.encode(&visitor);
                    let url = format!("{}/v1/visit/{name}", self.url);
                    return Ok(async move { open(&url).await });
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Err(e)) => return Err(lost(e)),
                _ => return Err(LinkError::Unreachable("it closed the connection".into())),
            }
        }
    }
}

/// How one way to the Space went.
#[derive(Clone, Debug, Serialize)]
pub struct Probe {
    pub path: DeviceTransport,
    pub address: String,
    pub result: String,
}

/// Whether `url` leads through the private network that Tailscale makes.
fn through(url: &str) -> DeviceTransport {
    let host = url.split("://").nth(1).unwrap_or(url);
    let host = host.split_once('/').map_or(host, |(host, _)| host);
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    match host.parse::<IpAddr>() {
        Ok(ip) => network(ip),
        Err(_) => DeviceTransport::Lan,
    }
}

/// Whether an address belongs to this machine alone or to a private network.
pub fn private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || network(ip) == DeviceTransport::Tailscale
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// What a direct connection to `ip` is called.
pub(crate) fn way(ip: IpAddr) -> Way {
    match network(ip) {
        DeviceTransport::Tailscale => Way::Tailscale,
        _ if private(ip) => Way::Lan,
        _ => Way::Direct,
    }
}

pub fn network(ip: IpAddr) -> DeviceTransport {
    let tailscale = match ip.to_canonical() {
        IpAddr::V4(ip) => ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    };
    if tailscale {
        DeviceTransport::Tailscale
    } else {
        DeviceTransport::Lan
    }
}

type Dialled = (
    Result<(Wire<Outgoing>, Standing, DeviceTransport), LinkError>,
    Vec<Probe>,
);

/// Reach the Space by the best way that works. The better ones start first, and none waits for
/// another to give up. Returns how each one tried went.
pub async fn dial(paths: &Paths, me: &Identity, host: &PublicKey, greeting: &Greeting) -> Dialled {
    let (made, probes) = dial_once(paths, me, host, greeting, false).await;
    let slow = late().to_string();
    let certain = matches!(&made, Ok(_) | Err(LinkError::Refused(_)));
    if certain || probes.iter().all(|probe| probe.result != slow) {
        return (made, probes);
    }
    // There is no better way, and the network may only be slow.
    dial_once(paths, me, host, greeting, true).await
}

async fn dial_once(
    paths: &Paths,
    me: &Identity,
    host: &PublicKey,
    greeting: &Greeting,
    patient: bool,
) -> Dialled {
    let mut tries: FuturesUnordered<_> = (paths.addresses())
        .map(|(url, relay)| async move {
            let path = match relay {
                true => DeviceTransport::E2eeRelay,
                false => through(&url),
            };
            let (head_start, patience) = match path {
                DeviceTransport::Lan => (0, Duration::from_millis(350)),
                DeviceTransport::Tailscale => (150, Duration::from_millis(800)),
                _ => (400, HANDSHAKE),
            };
            let patience = if patient { HANDSHAKE } else { patience };
            tokio::time::sleep(Duration::from_millis(head_start)).await;
            let reached = timeout(patience, open(&url)).await;
            let made = match reached {
                Ok(Ok(ws)) => call(ws, me, host, greeting).await,
                Ok(Err(e)) => Err(e),
                Err(_) => Err(late()),
            };
            (path, url, made)
        })
        .collect();
    let mut probes = Vec::new();
    let mut worst: Option<LinkError> = None;
    while let Some((path, address, made)) = tries.next().await {
        let probe = |result: String| {
            probes.push(Probe {
                path,
                address,
                result,
            });
        };
        match made {
            Ok((wire, standing)) => {
                probe("connected".into());
                return (Ok((wire, standing, path)), probes);
            }
            Err(e) => {
                probe(e.to_string());
                // Revoked is certain, and holds on every other way too.
                let certain =
                    matches!(&e, LinkError::Refused(e) if e.code == ErrorCode::DeviceRevoked);
                if certain {
                    return (Err(e), probes);
                }
                // An answer from the wrong Space tells more than no answer.
                if worst.is_none() || matches!(e, LinkError::Refused(_)) {
                    worst = Some(e);
                }
            }
        }
    }
    let none = || LinkError::Unreachable("no address of the Space is known".into());
    (Err(worst.unwrap_or_else(none)), probes)
}
