//! Brings notices of Spaces to phones that are asleep. It has nothing to do with a relay, and
//! whoever runs one brings the address and the accounts at Apple and Google.
//!
//! A Space registers a phone's token under a key that it made for that alone. The phone has to
//! prove that what is sent to the token gets to it, and only then may that key send there, and
//! nowhere else. What it sends cannot be read here. Nothing about a phone or a Space is logged.
mod grants;
mod provider;

use bytes::Bytes;
use data_encoding::BASE64;
use grants::{CONFIRM, Grants, No, Route, Signed};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use provider::{Fate, Message, Providers, now};
use sei_crypto::{PublicKey, SIGNATURE_LEN, push::SEALED};
use sei_types::push::{self, Provider};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::net::{TcpListener, TcpStream};

const LARGEST: usize = 8 * 1024;
const CONNECTIONS: usize = 512;
/// For a whole request, with the time that a provider takes.
const REQUEST: Duration = Duration::from_secs(20);
/// Nobody needs a notice after that.
const LONGEST: u32 = 24 * 60 * 60;
const HOUR: Duration = Duration::from_secs(60 * 60);
/// So many at once, and as many again in this time.
const PER_ADDRESS: (u32, Duration) = (240, Duration::from_secs(60));
const CHALLENGES_PER_ADDRESS: (u32, Duration) = (30, HOUR);
const CHALLENGES_PER_PHONE: (u32, Duration) = (10, HOUR);
const NOTICES: (u32, Duration) = (20, Duration::from_secs(5 * 60));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// It speaks plain HTTP here. Something in front of it has the public address and HTTPS.
    pub listen: SocketAddr,
    /// The file it keeps its registrations in.
    pub state: PathBuf,
    pub apns: Option<Apns>,
    pub fcm: Option<Fcm>,
}

/// An account at Apple. Neither has a default: each belongs to whoever runs this.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apns {
    /// `https://api.push.apple.com`, or `https://api.sandbox.push.apple.com` for builds that are
    /// still developed.
    pub endpoint: String,
    /// The application's bundle ID.
    pub topic: String,
    pub team_id: String,
    pub key_id: String,
    /// The `.p8` file.
    pub key_file: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fcm {
    /// `https://fcm.googleapis.com`.
    pub endpoint: String,
    pub service_account_file: PathBuf,
}

impl Config {
    pub fn read(path: &Path) -> io::Result<Self> {
        let invalid = |what: &str| {
            let message = format!("{}: {what}", path.display());
            io::Error::new(io::ErrorKind::InvalidData, message)
        };
        let text = fs::read_to_string(path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        let mut config: Self = toml::from_str(&text).map_err(|e| invalid(e.message()))?;
        if config.apns.is_none() && config.fcm.is_none() {
            return Err(invalid(
                "set apns, fcm or both; without an account it can send nothing",
            ));
        }
        let endpoints = (config.apns.iter_mut().map(|apns| &mut apns.endpoint))
            .chain(config.fcm.iter_mut().map(|fcm| &mut fcm.endpoint));
        for endpoint in endpoints {
            if !endpoint.starts_with("https://") {
                return Err(invalid("an endpoint starts with https://"));
            }
            endpoint.truncate(endpoint.trim_end_matches('/').len());
        }
        Ok(config)
    }
}

/// Trust whom this machine trusts.
// shortcut: `ring` has no post-quantum key exchange, which is all the deprecation says. Move to
// `aws-lc-rs` together with `sei-proxy`.
#[expect(deprecated)]
pub fn native_tls() -> io::Result<rustls::ClientConfig> {
    use hyper_rustls::ConfigBuilderExt;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_native_roots()?
        .with_no_client_auth())
}

pub struct Gateway {
    grants: Grants,
    providers: Providers,
    limits: Limits,
}

/// How often something may be done. Kept in memory: a restart gives everybody a fresh start.
#[derive(Default)]
struct Limits(Mutex<HashMap<(&'static str, String), Left>>);

/// How many are left, as of when.
type Left = (f64, Instant);

impl Limits {
    fn allow(&self, what: &'static str, who: String, (most, within): (u32, Duration)) -> bool {
        let mut kept = self.0.lock().unwrap();
        // Whoever was away for an hour is back at the full number, whatever that is.
        if kept.len() >= 100_000 {
            kept.retain(|_, (_, at)| at.elapsed() < HOUR);
        }
        let (left, at) = kept
            .entry((what, who))
            .or_insert((f64::from(most), Instant::now()));
        let back = at.elapsed().as_secs_f64() / within.as_secs_f64() * f64::from(most);
        *left = (*left + back).min(f64::from(most));
        *at = Instant::now();
        let allowed = *left >= 1.0;
        if allowed {
            *left -= 1.0;
        }
        allowed
    }
}

type Answer = (StatusCode, Value);

fn no(status: StatusCode, why: &str) -> Answer {
    (status, json!({ "error": why }))
}

/// Refuses before the body is wanted, but reads it first: closing on bytes still unread resets the
/// connection, and the client loses the answer.
async fn refuse(request: Request<Incoming>, status: StatusCode, why: &str) -> Answer {
    let _ = Limited::new(request.into_body(), LARGEST).collect().await;
    no(status, why)
}

impl From<No> for Refusal {
    fn from(no: No) -> Self {
        Self(match no {
            No::Gone => (StatusCode::GONE, "gone"),
            No::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            No::Replayed => (StatusCode::CONFLICT, "replayed"),
            No::Expired => (StatusCode::UNAUTHORIZED, "expired"),
            No::Wrong => (StatusCode::FORBIDDEN, "wrong_challenge"),
            No::State => (StatusCode::FORBIDDEN, "not_confirmed"),
            No::Full => (StatusCode::TOO_MANY_REQUESTS, "limited"),
            No::Broken => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        })
    }
}

struct Refusal((StatusCode, &'static str));

const LIMITED: Refusal = Refusal((StatusCode::TOO_MANY_REQUESTS, "limited"));
const INVALID: Refusal = Refusal((StatusCode::BAD_REQUEST, "invalid"));

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, Refusal> {
    // The parser's message could quote a token.
    serde_json::from_slice(body).map_err(|_| INVALID)
}

fn bytes<const N: usize>(text: &str) -> Option<[u8; N]> {
    BASE64.decode(text.as_bytes()).ok()?.try_into().ok()
}

impl Gateway {
    pub fn open(config: &Config, tls: rustls::ClientConfig) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            grants: Grants::open(&config.state)?,
            providers: Providers::new(&config.apns, &config.fcm, tls)?,
            limits: Limits::default(),
        }))
    }

    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        let room = Arc::new(tokio::sync::Semaphore::new(CONNECTIONS));
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                // Out of descriptors, most likely; some connection will end.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let Ok(slot) = room.clone().try_acquire_owned() else {
                continue;
            };
            let gateway = self.clone();
            tokio::spawn(async move {
                let one = gateway.connection(stream, peer.ip().to_canonical());
                let _ = tokio::time::timeout(REQUEST, one).await;
                drop(slot);
            });
        }
    }

    async fn connection(self: Arc<Self>, stream: TcpStream, peer: IpAddr) {
        let answer = service_fn(move |request: Request<Incoming>| {
            let gateway = self.clone();
            async move {
                let (status, body) = gateway.answer(peer, request).await;
                let answer = Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Full::new(Bytes::from(body.to_string())));
                Ok::<_, std::convert::Infallible>(answer.unwrap_or_default())
            }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(5))
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), answer)
            .await;
    }

    async fn answer(&self, peer: IpAddr, request: Request<Incoming>) -> Answer {
        let path = request.uri().path().to_owned();
        if request.method() == Method::GET && path == "/healthz" {
            return (StatusCode::OK, json!({ "ok": true }));
        }
        // A proxy on this machine says whom it speaks for; anybody else could only claim to.
        let from = (request.headers().get("x-forwarded-for"))
            .filter(|_| peer.is_loopback())
            .and_then(|list| list.to_str().ok()?.rsplit(',').next()?.trim().parse().ok())
            .map_or(peer, |ip: IpAddr| ip.to_canonical());
        let from = block(from).to_string();
        if !self.limits.allow("request", from.clone(), PER_ADDRESS) {
            return refuse(request, StatusCode::TOO_MANY_REQUESTS, "limited").await;
        }
        if request.method() != Method::POST {
            return refuse(request, StatusCode::NOT_FOUND, "not_found").await;
        }
        let signature = (request.headers().get(push::SIGNATURE))
            .and_then(|text| bytes::<SIGNATURE_LEN>(text.to_str().ok()?));
        let Some(signature) = signature else {
            return refuse(request, StatusCode::UNAUTHORIZED, "unauthorized").await;
        };
        let body = match Limited::new(request.into_body(), LARGEST).collect().await {
            Ok(body) => body.to_bytes(),
            Err(_) => return no(StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
        };
        let signed = Signed {
            path: &path,
            body: &body,
            signature: &signature,
        };
        let done = match path.as_str() {
            push::REGISTER => self.register(&signed, from).await,
            push::CONFIRM => self.confirm(&signed),
            push::SEND => self.send(&signed).await,
            push::REVOKE => self.revoke(&signed),
            _ => Err(Refusal((StatusCode::NOT_FOUND, "not_found"))),
        };
        done.unwrap_or_else(|Refusal((status, why))| no(status, why))
    }

    async fn register(&self, request: &Signed<'_>, from: String) -> Result<Answer, Refusal> {
        let asked: push::Register = parse(request.body)?;
        let sender: PublicKey = bytes(&asked.sender).ok_or(INVALID)?;
        Grants::fresh(request, &sender, asked.at, now())?;
        if !self.providers.takes(asked.provider, &asked.token) {
            return Err(Refusal((StatusCode::UNPROCESSABLE_ENTITY, "token_refused")));
        }
        let phone = format!("{:x}", Sha256::digest(phone(asked.provider, &asked.token)));
        if !self.limits.allow("address", from, CHALLENGES_PER_ADDRESS)
            || !self.limits.allow("phone", phone, CHALLENGES_PER_PHONE)
        {
            return Err(LIMITED);
        }
        let to = Route {
            provider: asked.provider,
            token: asked.token,
        };
        let (id, challenge) = self.grants.begin(&sender, &to, now())?;
        let message = Message::Challenge(&challenge);
        let fate = (self.providers)
            .send(to.provider, &to.token, &id, message)
            .await;
        if fate != Fate::Taken {
            self.grants.end(&id, now())?;
        }
        Ok(match fate {
            Fate::Taken => (
                StatusCode::ACCEPTED,
                json!(push::Registered {
                    registration: id,
                    expires_in: CONFIRM as u64,
                }),
            ),
            Fate::Later => no(StatusCode::SERVICE_UNAVAILABLE, "provider_unreachable"),
            Fate::Gone => no(StatusCode::UNPROCESSABLE_ENTITY, "token_refused"),
            Fate::Refused => no(StatusCode::BAD_GATEWAY, "provider_refused"),
        })
    }

    fn confirm(&self, request: &Signed<'_>) -> Result<Answer, Refusal> {
        let asked: push::Confirm = parse(request.body)?;
        let (id, seq) = (&asked.registration, asked.seq);
        (self.grants).confirm(request, id, seq, &asked.challenge, now())?;
        Ok((StatusCode::OK, json!({})))
    }

    async fn send(&self, request: &Signed<'_>) -> Result<Answer, Refusal> {
        let asked: push::Send = parse(request.body)?;
        // Nothing but a sealed notice has this size.
        if bytes::<SEALED>(&asked.sealed).is_none() || asked.ttl > LONGEST {
            return Err(INVALID);
        }
        let to = (self.grants).route(request, &asked.registration, asked.seq, now())?;
        if !self
            .limits
            .allow("notice", asked.registration.clone(), NOTICES)
        {
            return Err(LIMITED);
        }
        let message = Message::Notice {
            sealed: &asked.sealed,
            ttl: asked.ttl,
        };
        let sent = (self.providers).send(to.provider, &to.token, &asked.registration, message);
        Ok(match sent.await {
            Fate::Taken => (StatusCode::OK, json!({})),
            Fate::Gone => {
                self.grants.end(&asked.registration, now())?;
                no(StatusCode::GONE, "gone")
            }
            Fate::Later => no(StatusCode::SERVICE_UNAVAILABLE, "provider_unreachable"),
            Fate::Refused => no(StatusCode::BAD_GATEWAY, "provider_refused"),
        })
    }

    fn revoke(&self, request: &Signed<'_>) -> Result<Answer, Refusal> {
        let asked: push::Revoke = parse(request.body)?;
        (self.grants).revoke(request, &asked.registration, asked.seq, now())?;
        Ok((StatusCode::OK, json!({})))
    }
}

/// One phone, however its token is written.
fn phone(provider: Provider, token: &str) -> String {
    match provider {
        Provider::Apns => format!("apns {}", token.to_ascii_lowercase()),
        Provider::Fcm => format!("fcm {token}"),
    }
}

/// Whoever has one address of the newer kind has a whole block of them.
fn block(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(ip) => Ipv4Addr::into(ip),
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX)).into(),
    }
}
