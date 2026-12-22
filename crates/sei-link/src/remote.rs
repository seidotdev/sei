//! The encrypted connection to a Space on another machine: WebSocket messages that carry nothing
//! but the handshake and sealed records.
//!
//! Whoever carries them, a relay above all, may drop, delay, repeat or invent messages. So only
//! what arrives sealed decides anything that lasts.
use crate::{
    blob, frame,
    local::LinkError,
    offer::{Paths, Relay},
    terminal,
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{FuturesUnordered, SplitSink},
};
use sei_crypto::{Channel, Identity, Initiator, MAX_MESSAGE, PublicKey, Responder, Secure};
use sei_types::{
    error::{ErrorCode, SeiError},
    schema::{DeviceKind, DeviceTransport},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, net::IpAddr, sync::Mutex, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, UnixStream},
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{
        self, Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        protocol::WebSocketConfig,
    },
};

pub const PATH: &str = "/v1/link";
/// How long either side may take before the connection is verified.
pub const HANDSHAKE: Duration = Duration::from_secs(5);
const RESEND: Duration = Duration::from_secs(1);
const PING: Duration = Duration::from_secs(25);
/// Three pings without an answer.
const SILENCE: Duration = Duration::from_secs(80);
/// How long one message may wait for a side that does not read.
const STALLED: Duration = Duration::from_secs(5);

/// The only thing ever sent in the clear, five bytes in all. Anybody on the way can send one, so
/// it is a reason to try again later or elsewhere, and never to forget a pairing.
const HINT: &[u8; 4] = b"SEI\x01";
pub const NOT_FOR_ME: u8 = 1;
pub const NOT_KNOWN: u8 = 2;
/// From a relay: the Space is not connected to it, or has no room.
pub const NOT_THERE: u8 = 3;

pub type Outgoing = MaybeTlsStream<TcpStream>;
pub type Socket<S> = WebSocketStream<S>;

/// What the first message asks for. It can be a replay, so nothing is decided on it alone.
#[derive(Default, Serialize, Deserialize)]
pub struct Greeting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<Pair>,
}

#[derive(Serialize, Deserialize)]
pub struct Pair {
    pub offer: String,
    pub token: String,
    pub label: String,
    pub kind: DeviceKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    Paired,
    /// Nothing but pairing can be done on this connection.
    Pairing,
    Revoked,
}

fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

fn lost(e: tungstenite::Error) -> LinkError {
    match e {
        tungstenite::Error::Io(e) => LinkError::Io(e),
        e => LinkError::Unreachable(e.to_string()),
    }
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

/// Take a network connection as a WebSocket. Only a client of Sei's can make one: a web page
/// always names its origin, and one that had its own name point here names that as the host.
pub async fn accept(
    stream: TcpStream,
    names: &[String],
) -> Result<WebSocketStream<TcpStream>, LinkError> {
    let _ = stream.set_nodelay(true);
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
        if headers.contains_key("origin")
            || headers.contains_key("cookie")
            || !host.is_some_and(|host| named(host, names))
        {
            return refuse(StatusCode::FORBIDDEN);
        }
        Ok(response)
    };
    let upgraded = tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(limits()));
    (timeout(HANDSHAKE, upgraded).await.map_err(|_| late())?).map_err(lost)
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
    let made = tokio_tungstenite::connect_async_with_config(url, Some(limits()), true).await;
    made.map(|(ws, _)| ws).map_err(lost)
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

const READY: &[u8] = b"{\"ready\":true}";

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
    let payload = serde_json::to_vec(greeting).map_err(io::Error::from)?;
    let (initiator, first) = sei_crypto::initiate(me, host, &payload).map_err(broken)?;
    let answered = async {
        put(&mut ws, first.clone()).await?;
        loop {
            match timeout(RESEND, next(&mut ws)).await {
                Ok(answer) => return answer,
                Err(_) => put(&mut ws, first.clone()).await?,
            }
        }
    };
    let answer = (timeout(HANDSHAKE, answered).await).map_err(|_| late())??;
    let (mut secure, standing) = finish(initiator, &answer)?;
    if standing == Standing::Revoked {
        return Err(refused(
            ErrorCode::DeviceRevoked,
            "this device was revoked; pair it again to use it",
        ));
    }
    for message in secure.seal(Channel::Rpc, READY).map_err(broken)? {
        put(&mut ws, message).await?;
    }
    Ok((Wire { ws, secure }, standing))
}

fn finish(initiator: Initiator, answer: &[u8]) -> Result<(Secure, Standing), LinkError> {
    // Nothing secret went out: the first message can be read by nobody but the right host.
    let stranger = || {
        refused(
            ErrorCode::FingerprintMismatch,
            "what answered is not the Space this device was paired with, so nothing was sent to \
             it. If the Space's keys were replaced on purpose, pair again",
        )
    };
    if let Some(code) = answer.strip_prefix(HINT).filter(|_| answer.len() == 5) {
        return Err(match code[0] {
            NOT_FOR_ME => stranger(),
            NOT_KNOWN => LinkError::Unreachable(
                "the Space does not know this device, or the invitation is used up; if that \
                 stays so, pair again"
                    .into(),
            ),
            _ => LinkError::Unreachable("the Space is not connected to the relay now".into()),
        });
    }
    let (secure, payload) = initiator.finish(answer).map_err(|_| stranger())?;
    let standing = serde_json::from_slice(&payload).map_err(|_| stranger())?;
    Ok((secure, standing))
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

    /// Carry frames between this connection and `local`, which speaks as on the Space's own
    /// socket, until either ends or `end` gives the last frame to send.
    pub async fn carry(
        self,
        local: UnixStream,
        end: impl Future<Output = Vec<u8>>,
    ) -> Result<(), LinkError> {
        let (sink, mut stream) = self.ws.split();
        let (mut read, mut write) = local.into_split();
        // Never held across an await: each direction has its own counter in it.
        let secure = Mutex::new(self.secure);
        let inward = async {
            loop {
                let message = match (timeout(SILENCE, stream.next()).await).map_err(|_| late())? {
                    Some(Ok(Message::Binary(message))) => message,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Err(e)) => return Err(lost(e)),
                    _ => return Ok(()),
                };
                let opened = secure.lock().unwrap().open(&message).map_err(broken)?;
                match opened {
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
            loop {
                // The pinned read survives a ping: a frame half read must not be lost.
                let reading = frame::read_body(&mut read);
                tokio::pin!(reading);
                let body = loop {
                    tokio::select! {
                        body = &mut reading => break body?,
                        _ = ping.tick() => sink.put(Message::Ping(Vec::new().into())).await?,
                    }
                };
                let Some(body) = body else { return Ok(()) };
                sink.seal(&body).await?;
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
            if let Some(last) = last {
                sink.seal(&last).await?;
            }
            sink.sink.close().await.map_err(lost)
        })
        .await;
        result
    }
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

/// Reach the Space by the best way that works. The better ones start first, and none waits for
/// another to give up. Returns how each one tried went.
pub async fn dial(
    paths: &Paths,
    me: &Identity,
    host: &PublicKey,
    greeting: &Greeting,
) -> (
    Result<(Wire<Outgoing>, Standing, DeviceTransport), LinkError>,
    Vec<Probe>,
) {
    let direct = (paths.direct.iter()).map(|url| (through(url), format!("{url}{PATH}")));
    let relay = (paths.relay.iter()).map(|Relay { url, route }| {
        let url = url.trim_end_matches('/');
        (DeviceTransport::E2eeRelay, format!("{url}{PATH}/{route}"))
    });
    let mut tries: FuturesUnordered<_> = (direct.chain(relay))
        .map(|(path, url)| async move {
            let (head_start, patience) = match path {
                DeviceTransport::Lan => (0, 350),
                DeviceTransport::Tailscale => (150, 800),
                _ => (400, 5000),
            };
            tokio::time::sleep(Duration::from_millis(head_start)).await;
            let reached = timeout(Duration::from_millis(patience), open(&url)).await;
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
