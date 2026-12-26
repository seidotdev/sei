//! A connection between a device and a Space when somebody on the way misbehaves.
use futures_util::{SinkExt, StreamExt};
use sei_crypto::Identity;
use sei_link::{
    local::LinkError,
    offer::Paths,
    remote::{self, Greeting, Pair, Standing},
};
use sei_types::{error::ErrorCode, schema::DeviceKind};
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    WebSocketStream, accept_async,
    tungstenite::{Message, client::IntoClientRequest, protocol::Role},
};

type Ws = WebSocketStream<tokio::io::DuplexStream>;

/// Two ends of a WebSocket, client first.
async fn wire() -> (Ws, Ws) {
    let (a, b) = tokio::io::duplex(1 << 20);
    (
        WebSocketStream::from_raw_socket(a, Role::Client, None).await,
        WebSocketStream::from_raw_socket(b, Role::Server, None).await,
    )
}

fn greeting() -> Greeting {
    let pair = Pair {
        offer: "offer".into(),
        token: "token".into(),
        label: "phone".into(),
        kind: DeviceKind::Cli,
    };
    Greeting { pair: Some(pair) }
}

async fn message(ws: &mut Ws) -> Message {
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

/// The library is all that an application has: nothing else in it may set up the encryption. The
/// test starts itself again, since what a process trusts is told to it from outside.
#[tokio::test]
#[expect(deprecated)]
async fn a_relay_is_reached_over_tls_by_this_library_alone_if_its_name_is_vouched_for() {
    const AT: &str = "SEI_TEST_RELAY";
    if let Ok(url) = std::env::var(AT) {
        let said = remote::open(&url).await.map(drop);
        println!(
            "said: {}",
            said.map_or_else(|e| e.to_string(), |()| "connected".into())
        );
        return;
    }
    let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let key = made.signing_key.serialize_der().try_into().unwrap();
    let with = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(with)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key)
        .unwrap();
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("wss://localhost:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if let Ok(stream) = tls.accept(stream).await {
                let _ = accept_async(stream).await;
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let vouched = dir.path().join("ca.pem");
    std::fs::write(&vouched, made.cert.pem()).unwrap();
    for (file, expected) in [
        (Some(&vouched), "said: connected"),
        (None, "certificate"),
        // As on a phone: no file says what it trusts. That is no reason to give up.
        (Some(&dir.path().join("none")), "certificate"),
    ] {
        let mut again = tokio::process::Command::new(std::env::current_exe().unwrap());
        again.args([
            "--exact",
            "--nocapture",
            "a_relay_is_reached_over_tls_by_this_library_alone_if_its_name_is_vouched_for",
        ]);
        again
            .env(AT, &url)
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR");
        if let Some(file) = file {
            again.env("SSL_CERT_FILE", file);
        }
        let out = again.output().await.unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains(expected), "{file:?}: {said}");
    }
}

/// The invitation's token is in the first message, which can be lost or sent again by anybody.
/// So the Space only counts whoever goes on to prove that it holds the key right now.
#[tokio::test]
async fn pairing_only_noise_ik_handshake_and_untrusted_5b_hint_handling() {
    let (host, phone) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let key = host.public();
    let (device, mut to_device) = wire().await;
    let (mut to_host, at_host) = wire().await;
    let calling = tokio::spawn(async move {
        let called = remote::call(device, &phone, &key, &greeting()).await;
        called.map(|(_, standing)| standing)
    });
    let served = tokio::spawn(async move {
        let caller = remote::greet(at_host, &host).await?;
        assert_eq!(caller.greeting().pair.unwrap().token, "token");
        caller.admit(Standing::Pairing).await.map(|_| ())
    });
    // The first message is lost, so the device sends the very same one again.
    let first = message(&mut to_device).await;
    let again = message(&mut to_device).await;
    assert_eq!(first, again);
    to_host.send(first.clone()).await.unwrap();
    let answer = message(&mut to_host).await;
    // The answer is lost too. The Space repeats it and takes no second caller.
    to_host.send(again).await.unwrap();
    assert_eq!(message(&mut to_host).await, answer);
    to_device.send(answer).await.unwrap();
    assert_eq!(calling.await.unwrap().unwrap(), Standing::Pairing);
    assert!(!served.is_finished(), "nothing counts before this");
    let ready = message(&mut to_device).await;
    to_host.send(ready).await.unwrap();
    served.await.unwrap().unwrap();

    // Somebody who recorded the first message can repeat it, and gets no further.
    let host = Identity::generate().unwrap();
    let key = host.public();
    let (_, first) = sei_crypto::initiate(&Identity::generate().unwrap(), &key, b"{}").unwrap();
    let (mut replayer, at_host) = wire().await;
    let served = tokio::spawn(async move {
        let caller = remote::greet(at_host, &host).await?;
        caller.admit(Standing::Paired).await.map(|_| ())
    });
    replayer.send(Message::Binary(first.into())).await.unwrap();
    message(&mut replayer).await;
    let made_up = Message::Binary(vec![7; 64].into());
    replayer.send(made_up).await.unwrap();
    assert!(served.await.unwrap().is_err());

    // Nor does the right device count when it says anything else than that it is ready.
    let host = Identity::generate().unwrap();
    let me = Identity::generate().unwrap();
    let (initiator, first) = sei_crypto::initiate(&me, &host.public(), b"{}").unwrap();
    let (mut device, at_host) = wire().await;
    let served = tokio::spawn(async move {
        let caller = remote::greet(at_host, &host).await?;
        caller.admit(Standing::Paired).await.map(|_| ())
    });
    device.send(Message::Binary(first.into())).await.unwrap();
    let answer = message(&mut device).await.into_data();
    let (mut secure, _) = initiator.finish(&answer).unwrap();
    for part in secure.seal(sei_crypto::Channel::Rpc, b"{}").unwrap() {
        device.send(Message::Binary(part.into())).await.unwrap();
    }
    assert!(served.await.unwrap().is_err());

    // What a relay says in the clear is a reason to try later, and never "revoked".
    for code in 0..=u8::MAX {
        let (device, mut relay) = wire().await;
        let hint = Message::Binary([b"SEI\x01".as_slice(), &[code]].concat().into());
        relay.send(hint).await.unwrap();
        let me = Identity::generate().unwrap();
        let said = remote::call(device, &me, &key, &Greeting::default()).await;
        let revoked = matches!(said.err().unwrap(),
            LinkError::Refused(e) if e.code == ErrorCode::DeviceRevoked);
        assert!(!revoked, "{code}");
    }
    // Only the Space itself can say that.
    let host = Identity::generate().unwrap();
    let key = host.public();
    let (device, at_host) = wire().await;
    tokio::spawn(async move {
        remote::greet(at_host, &host).await.unwrap().revoked().await;
    });
    let me = Identity::generate().unwrap();
    let said = remote::call(device, &me, &key, &Greeting::default()).await;
    assert!(matches!(said, Err(LinkError::Refused(e)) if e.code == ErrorCode::DeviceRevoked));
}

#[tokio::test]
async fn host_fingerprint_mismatch_refuses_connection_without_sending_credentials() {
    let (expected, other) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    // Another Space answers. It cannot read whom the device is or what it says.
    let (device, at_other) = wire().await;
    let served = tokio::spawn(async move { remote::greet(at_other, &other).await.map(|_| ()) });
    let me = Identity::generate().unwrap();
    let called = remote::call(device, &me, &expected.public(), &greeting()).await;
    assert!(
        matches!(called, Err(LinkError::Refused(e)) if e.code == ErrorCode::FingerprintMismatch)
    );
    assert!(served.await.unwrap().is_err());

    // Neither can one that makes up an answer instead of saying that it is another.
    let (device, mut fake) = wire().await;
    let key = expected.public();
    let me = Identity::generate().unwrap();
    let known = me.public();
    let calling = tokio::spawn(async move {
        remote::call(device, &me, &key, &greeting())
            .await
            .map(|_| ())
    });
    let first = message(&mut fake).await.into_data();
    let shows = |bytes: &[u8]| first.windows(bytes.len()).any(|part| part == bytes);
    assert!(!shows(b"token") && !shows(&known));
    fake.send(Message::Binary(vec![1; 120].into()))
        .await
        .unwrap();
    let said = calling.await.unwrap();
    assert!(matches!(said, Err(LinkError::Refused(e)) if e.code == ErrorCode::FingerprintMismatch));
    // And it heard nothing after that.
    assert!(!matches!(fake.next().await, Some(Ok(Message::Binary(_)))));
}

#[tokio::test]
async fn lan_listener_rejects_plaintext_http_and_forged_origin_dns_rebinding() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let origins = ["https://deck.test".into()];
                let accepted =
                    remote::accept(stream, &json!({ "a": 1 }), &["home.test".into()], &origins)
                        .await;
                accepted.is_ok()
            });
        }
    });
    let ask = async |path: &str, header: Option<(&'static str, &str)>| {
        let mut request = format!("ws://{at}{path}").into_client_request().unwrap();
        if let Some((name, value)) = header {
            request.headers_mut().insert(name, value.parse().unwrap());
        }
        let stream = TcpStream::connect(at).await.unwrap();
        tokio_tungstenite::client_async(request, stream)
            .await
            .is_ok()
    };
    assert!(ask(remote::PATH, None).await);
    assert!(!ask("/", None).await);
    for header in [
        ("origin", "https://evil.test"),
        ("origin", "null"),
        ("origin", "http://127.0.0.1"),
        ("origin", "http://deck.test"),
        ("origin", "https://deck.test.evil.test"),
        ("cookie", "a=b"),
        ("host", "evil.test"),
        ("host", "evil.test:80"),
        ("host", "127.0.0.1.evil.test"),
    ] {
        assert!(!ask(remote::PATH, Some(header)).await, "{header:?}");
    }
    // The one page that was named.
    assert!(ask(remote::PATH, Some(("origin", "https://deck.test"))).await);
    for host in ["localhost", "127.0.0.1:1", "[::1]:7345", "HOME.test:7345"] {
        assert!(ask(remote::PATH, Some(("host", host))).await, "{host}");
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let plain = async |start: &str, rest: &str| {
        let mut plain = TcpStream::connect(at).await.unwrap();
        // It may come in pieces.
        plain.write_all(&start.as_bytes()[..3]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let rest = format!("{} HTTP/1.1\r\nhost: {at}\r\n{rest}", &start[3..]);
        plain.write_all(rest.as_bytes()).await.unwrap();
        let mut said = String::new();
        let _ = plain.read_to_string(&mut said).await;
        said
    };
    let said = plain(&format!("GET {}", remote::PATH), "\r\n").await;
    assert!(!said.contains(" 101 ") && !said.contains(" 200 "), "{said}");
    // The standard entrance says what it is, and runs nothing for somebody it does not know.
    let said = plain("GET /ag-ui/capabilities", "\r\n").await;
    assert!(
        said.starts_with("HTTP/1.1 200 ") && said.ends_with("{\"a\":1}"),
        "{said}"
    );
    // As much as a request may hold: it hears why, and not that its connection was reset.
    let run = format!("content-length: {}\r\n\r\n{}", 4 << 20, " ".repeat(4 << 20));
    let said = plain("POST /ag-ui", &run).await;
    assert!(
        said.starts_with("HTTP/1.1 401 ") && said.contains("pair this device"),
        "{said}"
    );
}

/// A dead address costs a moment, and what went wrong on each way is told.
#[tokio::test]
async fn path_selector_falls_back_from_unreachable_lan_to_e2ee_relay_with_diagnostic_funnel() {
    let host = Identity::generate().unwrap();
    let key = host.public();
    // It takes connections and never says a word.
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let paths = |relayed: bool| Paths {
        direct: vec![format!("ws://{}", dead.local_addr().unwrap())],
        relay: relayed.then(|| sei_link::offer::Relay {
            url: format!("ws://{}", relay.local_addr().unwrap()),
            route: "route".into(),
        }),
        ..Paths::default()
    };
    let (with, without) = (paths(true), paths(false));
    tokio::spawn(async move {
        let (stream, _) = relay.accept().await.unwrap();
        let ws = accept_async(stream).await.unwrap();
        let caller = remote::greet(ws, &host).await.unwrap();
        let _held = caller.admit(Standing::Paired).await.unwrap();
        std::future::pending::<()>().await;
    });
    let me = Identity::generate().unwrap();
    let start = Instant::now();
    let (made, probes) = remote::dial(&with, &me, &key, &Greeting::default()).await;
    let (_, _, path) = made.map_err(|e| e.to_string()).unwrap();
    assert_eq!(path, sei_types::schema::DeviceTransport::E2eeRelay);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    let told: Vec<_> = (probes.iter())
        .map(|p| (p.path, p.result.as_str()))
        .collect();
    use sei_types::schema::DeviceTransport::{E2eeRelay, Lan};
    let expected = [(Lan, "it did not answer in time"), (E2eeRelay, "connected")];
    assert!(
        told.iter()
            .zip(expected)
            .all(|(a, b)| a.0 == b.0 && a.1.contains(b.1)),
        "{told:?}"
    );
    // Nothing goes to a relay that was not switched on.
    let (made, probes) = remote::dial(&without, &me, &key, &Greeting::default()).await;
    assert!(made.is_err() && probes.len() == 1);
    // A port where nobody listens any more is not a fault of this machine.
    let nobody = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut gone = without;
    gone.direct = vec![format!("ws://{}", nobody.local_addr().unwrap())];
    drop(nobody);
    let (made, _) = remote::dial(&gone, &me, &key, &Greeting::default()).await;
    let why = made.map(drop).unwrap_err();
    assert!(matches!(why, LinkError::Unreachable(_)), "{why}");
}

/// Without another way, a network that takes longer than usual is waited for.
#[tokio::test]
async fn a_slow_network_is_still_a_way_to_the_space() {
    let host = Identity::generate().unwrap();
    let key = host.public();
    let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let paths = Paths {
        direct: vec![format!("ws://{}", slow.local_addr().unwrap())],
        ..Paths::default()
    };
    let host = Arc::new(host);
    tokio::spawn(async move {
        loop {
            let (stream, _) = slow.accept().await.unwrap();
            let host = host.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(900)).await;
                let Ok(ws) = accept_async(stream).await else {
                    return;
                };
                let caller = remote::greet(ws, &host).await.unwrap();
                let _held = caller.admit(Standing::Paired).await.unwrap();
                std::future::pending::<()>().await;
            });
        }
    });
    let me = Identity::generate().unwrap();
    let (made, probes) = remote::dial(&paths, &me, &key, &Greeting::default()).await;
    assert!(made.is_ok() && probes.len() == 1, "{probes:?}");
}

/// A device that asks for much and reads nothing holds nobody up, least of all its own revocation.
#[cfg(unix)]
#[tokio::test]
async fn a_device_that_does_not_read_is_cut_off_at_once_when_revoked_and_soon_otherwise() {
    for revoked in [true, false] {
        let (host, phone) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let key = host.public();
        let (a, b) = tokio::io::duplex(64 * 1024);
        let device = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
        let at_host = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let served = async {
            let caller = remote::greet(at_host, &host).await.unwrap();
            caller.admit(Standing::Paired).await.unwrap()
        };
        let greeting = Greeting::default();
        let called = remote::call(device, &phone, &key, &greeting);
        let (wire, called) = tokio::join!(served, called);
        let _device = called.unwrap();
        let (mut daemon, local) = tokio::net::UnixStream::pair().unwrap();
        let writing = tokio::spawn(async move {
            // More than fits on the way.
            let body = serde_json::json!("x".repeat(500_000)).to_string();
            while sei_link::frame::write_body(&mut daemon, body.as_bytes())
                .await
                .is_ok()
            {}
        });
        let start = Instant::now();
        let end = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if !revoked {
                std::future::pending::<()>().await;
            }
            b"{}".to_vec()
        };
        let ended = tokio::time::timeout(Duration::from_secs(8), wire.carry(local, end)).await;
        let ended = ended.expect("it is let go");
        assert_eq!(start.elapsed() < Duration::from_secs(1), revoked);
        if !revoked {
            assert!(
                matches!(&ended, Err(LinkError::Refused(e)) if e.code == ErrorCode::SlowConsumer),
                "{ended:?}"
            );
        }
        writing.await.unwrap();
    }
}
