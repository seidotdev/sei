//! `sei web`: the page of this Space for a browser on the same machine, and a small relay for it,
//! since a page reaches a Space in no other way. Both are on one port of 127.0.0.1, need neither a
//! sign-in nor the internet, and are gone with the command.
//!
//! Nothing here writes a request to the log: what a page shows the relay is in its address.
use super::{peers::Up, *};
use crate::interaction::invalid;
use bytes::Bytes;
use http_body_util::Full;
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, body::Incoming, header, header::HeaderValue,
    server::conn::http1, service::Service,
};
use hyper_util::rt::TokioIo;
use iroh_relay::{
    http::ProtocolVersion,
    server::{
        Access, AccessControl, ClientRequest, RelayUrls,
        clients::Clients,
        http_server::{BytesBody, RelayService, RelayServiceWithNotify},
        streams::MaybeTlsStream,
    },
};
use sei_link::peer::RelayState;
use sei_os::net::UnixStream;
use sei_relay_grant::{Error, PROVISIONAL_SECONDS, Verified, verify};
use sei_types::envelope::{Flag, Position};
use std::{convert::Infallible, net::Ipv4Addr, path::Component, sync::OnceLock};
use tokio::{net::TcpListener, sync::Semaphore};

/// Connections that have not become one to the relay, and how long each may take.
const OPEN: usize = 64;
const PATIENCE: Duration = Duration::from_secs(30);
/// To prove a key to the relay.
const LOGIN: Duration = Duration::from_secs(10);
/// A page runs nothing but its own files, and talks to nobody else.
const POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; \
    connect-src 'self'; style-src 'self'; img-src 'self'; font-src 'self'; base-uri 'none'; \
    form-action 'none'; frame-ancestors 'none'; require-trusted-types-for 'script'";

/// Who may use the small relay: this Space, and whoever shows that it let them in.
#[derive(Debug)]
struct Guard {
    space: [u8; 32],
    clients: OnceLock<Clients>,
}

impl AccessControl for Guard {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let who = request.endpoint_id();
        if *who.as_bytes() == self.space {
            return Access::Allow;
        }
        let now = super::relay::now();
        let shown = request.auth_token();
        let shown = shown.map(|grant| verify(&grant, who.as_bytes(), now, &[]));
        let why = match shown {
            Some(Ok(Verified::Device { space })) if space == self.space => return Access::Allow,
            Some(Ok(Verified::Provisional { space, expires_at })) if space == self.space => {
                let (clients, id) = (self.clients.get().cloned(), request.connection_id());
                // Whoever made it may have named any time.
                let left = expires_at.saturating_sub(now).min(PROVISIONAL_SECONDS);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(left)).await;
                    clients.map(|clients| clients.disconnect(who, Some(id)))
                });
                return Access::Allow;
            }
            // The words that every relay uses.
            Some(Ok(_)) => "space-offline",
            Some(Err(Error::Expired)) => "expired",
            Some(Err(_)) => "bad-grant",
            None => "not-allowed",
        };
        let reason = Some(why.into());
        Access::Deny { reason }
    }
}

/// Whether a request came to this machine under its own name, and from no other website. Another one
/// can point a name of its own here, but cannot hide that name; and a browser always says which page
/// opens a WebSocket.
fn from_here(headers: &HeaderMap, port: u16, relay: bool) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return false;
    };
    let named =
        |name: &str| (host.as_bytes()).eq_ignore_ascii_case(format!("{name}:{port}").as_bytes());
    let own = format!("http://{}", String::from_utf8_lossy(host.as_bytes()));
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let page = match (origins.next(), origins.next()) {
        (Some(origin), None) => origin.as_bytes().eq_ignore_ascii_case(own.as_bytes()),
        // A page is opened with the cookies of everything else on this machine.
        (None, _) => !relay || !headers.contains_key(header::COOKIE),
        _ => false,
    };
    page && (named("127.0.0.1") || named("localhost"))
}

fn answer(status: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Response<BytesBody> {
    let mut answer = Response::new(Box::new(Full::new(body.into())) as BytesBody);
    *answer.status_mut() = status;
    for (name, value) in [
        (header::CONTENT_TYPE, kind),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
        (
            header::HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ] {
        (answer.headers_mut()).insert(name, HeaderValue::from_static(value));
    }
    answer
}

fn nothing(status: StatusCode) -> Response<BytesBody> {
    let why = status.canonical_reason().unwrap_or_default();
    answer(status, "text/plain", why)
}

/// A file of the page.
async fn file(page: &Path, path: &str) -> Response<BytesBody> {
    let path = path.trim_start_matches('/');
    let path = Path::new(if path.is_empty() { "index.html" } else { path });
    let kind = match path.extension().and_then(|kind| kind.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        _ => return nothing(StatusCode::NOT_FOUND),
    };
    if !path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return nothing(StatusCode::NOT_FOUND);
    }
    match tokio::fs::read(page.join(path)).await {
        Ok(found) => answer(StatusCode::OK, kind, found),
        Err(_) => nothing(StatusCode::NOT_FOUND),
    }
}

async fn respond(
    request: Request<Incoming>,
    port: u16,
    page: &Path,
    relay: &RelayServiceWithNotify,
) -> Response<BytesBody> {
    let path = request.uri().path();
    let joins = path == "/relay";
    // Before anything else: who may use the relay is only asked once there is a connection to it.
    if !from_here(request.headers(), port, joins) {
        return nothing(StatusCode::FORBIDDEN);
    }
    if request.method() != Method::GET {
        return nothing(StatusCode::METHOD_NOT_ALLOWED);
    }
    match path {
        "/relay" => (relay.call(request).await)
            .unwrap_or_else(|_| nothing(StatusCode::INTERNAL_SERVER_ERROR)),
        // How somebody finds out that a relay is there.
        "/ping" => answer(StatusCode::OK, "text/plain", ""),
        // For a browser this would be another device, which has to be paired too.
        _ if !request.headers()[header::HOST]
            .as_bytes()
            .starts_with(b"127.") =>
        {
            let mut there = nothing(StatusCode::TEMPORARY_REDIRECT);
            let at = (request.uri().path_and_query()).map_or("/", |at| at.as_str());
            let at = format!("http://127.0.0.1:{port}{at}");
            match HeaderValue::from_str(&at) {
                Ok(at) => there.headers_mut().insert(header::LOCATION, at),
                Err(_) => return nothing(StatusCode::NOT_FOUND),
            };
            there
        }
        _ => file(page, path).await,
    }
}

/// Answer whoever connects, for as long as this is polled.
async fn listen(listener: TcpListener, port: u16, page: &Path, relay: &RelayService) {
    let slots = Arc::new(Semaphore::new(OPEN));
    let mut open = tokio::task::JoinSet::new();
    let page: Arc<Path> = page.into();
    loop {
        while open.try_join_next().is_some() {}
        let slot = slots.clone().acquire_owned().await;
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let _ = stream.set_nodelay(true);
        let (page, relay) = (page.clone(), relay.clone());
        open.spawn(async move {
            let _slot = slot;
            let relay = RelayServiceWithNotify::with_timeout(relay, Arc::default(), LOGIN);
            let serve = hyper::service::service_fn(|request| async {
                Ok::<_, Infallible>(respond(request, port, &page, &relay).await)
            });
            // One request each, so that nobody holds a place without asking for something.
            let served = http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(MaybeTlsStream::Plain(stream)), serve)
                .with_upgrades();
            let _ = tokio::time::timeout(PATIENCE, served).await;
        });
    }
}

/// Have the page there for as long as whoever asked stays connected.
pub(super) async fn open(
    stream: &mut UnixStream,
    shared: &View,
    id: String,
    params: &Value,
) -> bool {
    let (read, mut write) = stream.split();
    match serve(&read, &mut write, shared, &id, params).await {
        Ok(()) => false,
        Err(why) => reply(&mut write, id, Err(why)).await.is_ok(),
    }
}

/// Returns without an error once nobody is there any more who asked for it. Before that, they are
/// told where the page is, with a link for a browser that is not paired yet.
async fn serve(
    read: &sei_os::net::ReadHalf<'_>,
    write: &mut sei_os::net::WriteHalf<'_>,
    shared: &View,
    id: &str,
    params: &Value,
) -> Result<(), SeiError> {
    let network = &shared.network;
    let none = || {
        error(
            ErrorCode::Conflict,
            "this version of Sei has no web page yet",
        )
    };
    let page = network.page.as_deref().ok_or_else(none)?;
    let port = (params["port"].as_u64())
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port >= 1024)
        .ok_or_else(|| invalid("port is a number from 1024 to 65535"))?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await;
    let listener = listener.map_err(|e| {
        let why = format!(
            "port {port} of this machine cannot be used: {e}. If `sei web` runs already, use that \
             one, or else name another port with --port"
        );
        error(ErrorCode::Conflict, &why)
    })?;
    let url = format!("http://127.0.0.1:{port}");
    let space = network.host(&shared.path).await.map_err(internal)?;
    let guard = Arc::new(Guard {
        space: space.transport.public(),
        clients: OnceLock::new(),
    });
    let names = [&*url, &format!("http://localhost:{port}")];
    let names = names.map(|name| name.parse().expect("a valid address"));
    let relay = RelayService::builder()
        .relay_urls(RelayUrls::new(names).map_err(internal)?)
        // An earlier one lets a relay pass a signature on to another relay.
        .min_protocol_version(ProtocolVersion::V3)
        .access(guard.clone())
        .build()
        .map_err(internal)?;
    let _ = guard.clients.set(relay.clients().clone());
    let up = Up::at_page(shared, &url).await.map_err(internal)?;
    let there = async {
        let peer = &up.reached().peer;
        match peer.relay_answer().await {
            RelayState::Connected => {}
            other => {
                return Err(internal(format!(
                    "its own relay is out of reach: {other:?}"
                )));
            }
        }
        let made = network::invite(shared, &json!({}), Some(&url)).await?;
        // It opens this page. Others give the one on the internet, which may not come here.
        let offer = (made["link"].as_str()).and_then(|link| link.split_once('#'));
        let link = &format!("{url}/#{}", offer.map_or("", |(_, offer)| offer));
        let told = Envelope::Event {
            sub_id: id.to_owned(),
            topic: "web.open".into(),
            position: Position::Live { ephemeral: Flag },
            data: json!({ "url": url, "link": link }),
        };
        let ended = tokio::select! {
            () = async {
                if frame::write(write, &told).await.is_ok() {
                    closed(read).await;
                }
            } => Ok(()),
            why = stopping(shared) => Err(why),
        };
        network.withdraw(link);
        ended
    };
    let ended = tokio::select! {
        ended = there => ended,
        () = listen(listener, port, page, &relay) => unreachable!("it goes on"),
    };
    tokio::join!(up.end(network), relay.shutdown());
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machines_own_pages_get_through() {
        let ask = |relay, all: &[(&'static str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in all {
                headers.append(*name, value.parse().unwrap());
            }
            from_here(&headers, 7346, relay)
        };
        for host in ["127.0.0.1:7346", "localhost:7346", "LOCALHOST:7346"] {
            let own = format!("http://{host}");
            for relay in [true, false] {
                assert!(ask(relay, &[("host", host)]), "{host}");
                assert!(ask(relay, &[("host", host), ("origin", &own)]), "{host}");
                for origin in [
                    "https://evil.test",
                    "null",
                    "",
                    "http://127.0.0.1",
                    "http://localhost:7347",
                    "https://localhost:7346",
                    "http://localhost:7346.evil.test",
                    "http://[::1]:7346",
                ] {
                    let all = [("host", host), ("origin", origin)];
                    assert!(!ask(relay, &all), "{host} {origin}");
                }
                let twice = [("host", host), ("origin", &own), ("origin", &own)];
                assert!(!ask(relay, &twice));
            }
            // Every other page of this machine can leave a cookie there.
            let all = [("host", host), ("cookie", "a=b")];
            assert_eq!((ask(false, &all), ask(true, &all)), (true, false));
        }
        for host in [
            "evil.test",
            "evil.test:7346",
            "127.0.0.1.evil.test:7346",
            "127.0.0.1",
            "localhost:7345",
            "[::1]:7346",
        ] {
            assert!(!ask(false, &[("host", host)]), "{host}");
            let own = format!("http://{host}");
            assert!(!ask(false, &[("host", host), ("origin", &own)]), "{host}");
        }
        assert!(!ask(false, &[]));
        let twice = [("host", "localhost:7346"), ("host", "evil.test")];
        assert!(!ask(false, &twice));
    }
}
