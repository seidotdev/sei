//! Which addresses a request that carries a credential may go to.
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use hyper::{body::Body, client::conn::http1};
use hyper_util::rt::TokioIo;
use ipnet::IpNet;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpStream;
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use url::{Host, Url};

const CONNECT: Duration = Duration::from_secs(10);

/// Networks that are not the public Internet: this machine, the local network, a provider's
/// own network, and the metadata service of a cloud.
const CLOSED: [&str; 17] = [
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.168.0.0/16",
    "224.0.0.0/4",
    "240.0.0.0/4",
    "::/128",
    "::1/128",
    "::ffff:0:0/96",
    "fc00::/7",
    "fe80::/10",
    "fec0::/10",
    "ff00::/8",
];

/// Why a request went nowhere, or its answer is not passed on.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The address, or the one it was sent on to, is not a public one.
    Address(&'static str),
    /// Nothing was sent: the other side could not be reached.
    Unreached(String),
    /// It was sent, and the answer only names another place. Nobody went there.
    Elsewhere,
    /// Something was sent, and no usable answer came.
    Lost(String),
}

pub struct Egress {
    tls: TlsConnector,
    closed: Vec<IpNet>,
    loopback: bool,
    offline: Arc<AtomicBool>,
}

impl Egress {
    /// `loopback` opens this machine's own addresses. It is for tests. Nothing goes anywhere once
    /// `offline` is set.
    // shortcut: `ring` has no post-quantum key exchange, which is all the deprecation says. Move
    // to `aws-lc-rs` when a C toolchain on every build target is acceptable.
    #[expect(deprecated)]
    pub fn new(loopback: bool, offline: Arc<AtomicBool>) -> io::Result<Self> {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        // Named, because a program that has two of them has no default.
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            tls: TlsConnector::from(Arc::new(tls)),
            closed: CLOSED.map(|net| net.parse().expect("a network")).into(),
            loopback,
            offline,
        })
    }

    /// For an address that the user named, which may be in a private network. Never for one that
    /// comes from anybody else.
    pub fn named(mut self) -> Self {
        self.closed.clear();
        self
    }

    pub fn offline(&self) -> bool {
        self.offline.load(Ordering::Relaxed)
    }

    pub fn open(&self, ip: IpAddr) -> bool {
        if self.loopback && ip.is_loopback() {
            return true;
        }
        !self.closed.iter().any(|net| net.contains(&ip))
            && inside(ip).is_none_or(|v4| self.open(v4.into()))
    }

    /// One closed address among several closes them all.
    fn all_open(&self, at: &[SocketAddr]) -> bool {
        at.iter().all(|at| self.open(at.ip()))
    }

    pub(crate) async fn connect<B>(
        &self,
        url: &Url,
    ) -> Result<(http1::SendRequest<B>, http1::Connection<Io, B>), Refused>
    where
        B: Body + 'static,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let io = TokioIo::new(self.reach(url).await?);
        (http1::handshake(io).await).map_err(|e| Refused::Unreached(e.to_string()))
    }

    /// Open a WebSocket. What its address says besides the host is a secret for whoever made it.
    pub async fn socket(&self, url: &Url) -> Result<Socket, Refused> {
        let stream = self.reach(url).await?;
        let made = tokio_tungstenite::client_async(url.as_str(), stream);
        let made = tokio::time::timeout(CONNECT, made).await;
        match made {
            Ok(Ok((socket, _))) => Ok(Socket(socket)),
            Ok(Err(_)) => Err(Refused::Unreached("it opened no WebSocket".into())),
            Err(_) => Err(Refused::Unreached("no WebSocket in time".into())),
        }
    }

    /// Connect to exactly an address that was looked at. The name is resolved once, so it cannot
    /// mean another one afterwards.
    pub async fn reach(&self, url: &Url) -> Result<Box<dyn Stream>, Refused> {
        let unreached = |e: &dyn std::fmt::Display| Refused::Unreached(e.to_string());
        // Before the name is looked up, which would already tell somebody.
        if self.offline() {
            return Err(unreached(&"this Space is offline"));
        }
        let https = matches!(url.scheme(), "https" | "wss" | "imaps" | "smtps");
        if !https && !self.loopback {
            return Err(Refused::Address("only https is allowed"));
        }
        let usual = match url.scheme() {
            "imaps" => 993,
            "smtps" => 465,
            _ => 443,
        };
        let port = url.port_or_known_default().unwrap_or(usual);
        let host = url.host().ok_or(Refused::Address("there is no host"))?;
        let at: Vec<SocketAddr> = match &host {
            Host::Ipv4(ip) => vec![(*ip, port).into()],
            Host::Ipv6(ip) => vec![(*ip, port).into()],
            Host::Domain(name) => {
                let found = tokio::time::timeout(CONNECT, tokio::net::lookup_host((*name, port)));
                let found = found.await.map_err(|_| unreached(&"no address in time"))?;
                found.map_err(|e| unreached(&e))?.collect()
            }
        };
        if !self.all_open(&at) {
            return Err(Refused::Address(
                "the address is on this machine or a private network",
            ));
        }
        let tcp = tokio::time::timeout(CONNECT, TcpStream::connect(&at[..]));
        let tcp = tcp.await.map_err(|_| unreached(&"no connection in time"))?;
        let tcp = tcp.map_err(|e| unreached(&e))?;
        let _ = tcp.set_nodelay(true);
        Ok(if https {
            let name = match &host {
                Host::Domain(name) => ServerName::try_from((*name).to_owned())
                    .map_err(|_| Refused::Address("the host has no valid name"))?,
                Host::Ipv4(ip) => ServerName::from(IpAddr::from(*ip)),
                Host::Ipv6(ip) => ServerName::from(IpAddr::from(*ip)),
            };
            let tls = tokio::time::timeout(CONNECT, self.tls.connect(name, tcp));
            let tls = tls.await.map_err(|_| unreached(&"no TLS in time"))?;
            Box::new(tls.map_err(|e| unreached(&e))?)
        } else {
            Box::new(tcp)
        })
    }
}

/// Messages both ways, for as long as the other side is heard from.
pub struct Socket(WebSocketStream<Box<dyn Stream>>);

impl Socket {
    /// The next message, or why there is none. Services send a ping at least every `silence`.
    pub async fn next(&mut self, silence: Duration) -> Result<Bytes, String> {
        loop {
            match tokio::time::timeout(silence, self.0.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => return Ok(text.into()),
                Ok(Some(Ok(Message::Binary(bytes)))) => return Ok(bytes),
                Ok(Some(Ok(Message::Close(Some(why))))) => {
                    return Err(format!("it was closed ({})", u16::from(why.code)));
                }
                Ok(Some(Ok(Message::Close(None))) | None) => return Err("it was closed".into()),
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) => return Err("it broke off".into()),
                Err(_) => return Err("nothing came any more".into()),
            }
        }
    }

    /// A text, or bytes.
    pub async fn say(&mut self, what: impl Into<Message>) -> Result<(), &'static str> {
        let said = tokio::time::timeout(CONNECT, self.0.send(what.into()));
        (said.await.is_ok_and(|said| said.is_ok()).then_some(())).ok_or("it broke off")
    }
}

pub trait Stream:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Sync + Unpin + std::fmt::Debug
{
}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Sync + Unpin + std::fmt::Debug> Stream
    for T
{
}
pub(crate) type Io = TokioIo<Box<dyn Stream>>;

/// The IPv4 address that a translated (NAT64) or tunnelled (6to4) one leads to.
fn inside(ip: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V6(ip) = ip else { return None };
    let o = ip.octets();
    match ip.segments() {
        [0x64, 0xff9b, 0, 0, 0, 0, ..] => Some(Ipv4Addr::new(o[12], o[13], o[14], o[15])),
        [0x2002, ..] => Some(Ipv4Addr::new(o[2], o[3], o[4], o[5])),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn a_name_that_also_leads_to_a_closed_address_is_closed() {
    let at = |all: &[&str]| all.iter().map(|at| at.parse().unwrap()).collect::<Vec<_>>();
    let egress = Egress::new(false, Arc::default()).unwrap();
    assert!(egress.all_open(&at(&["8.8.8.8:443", "[2606:4700::1111]:443"])));
    assert!(!egress.all_open(&at(&["8.8.8.8:443", "10.0.0.1:443"])));
}
