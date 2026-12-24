//! The gateway with Spaces and phones on one side, and Apple and Google on the other, as this
//! machine plays them.
mod services;

use data_encoding::BASE64;
use sei_crypto::{
    Signer,
    push::{PushKey, SEALED, seal},
};
use sei_push::{Config, Gateway};
use sei_types::push::{self, Provider};
use serde_json::{Value, json};
use services::Services;
use std::{net::SocketAddr, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const APPLE: &str = "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4";
const GOOGLE: &str = "dGhlIHBob25l:APA91b_some-phone";

async fn post(at: SocketAddr, path: &str, signature: &str, body: &[u8]) -> (u16, Value) {
    let mut stream = TcpStream::connect(at).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: push\r\n{}: {signature}\r\ncontent-length: {}\r\n\r\n",
        push::SIGNATURE,
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let _ = stream.write_all(body).await;
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer).await;
    let status = answer.split(' ').nth(1).unwrap_or("0").parse().unwrap();
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    (status, serde_json::from_str(body).unwrap_or_default())
}

fn sign(key: &Signer, path: &str, body: &[u8]) -> String {
    BASE64.encode(&key.sign(push::PURPOSE, &push::signed(path, body)))
}

fn now() -> i64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as i64
}

/// What a Space has of one registration.
struct Sender {
    at: SocketAddr,
    key: Signer,
    registration: String,
    seq: i64,
}

impl Sender {
    fn new(at: SocketAddr) -> Self {
        Self {
            at,
            key: Signer::generate().unwrap(),
            registration: String::new(),
            seq: 0,
        }
    }

    async fn ask(&self, path: &str, body: &Value) -> (u16, Value) {
        let body = body.to_string();
        let signature = sign(&self.key, path, body.as_bytes());
        post(self.at, path, &signature, body.as_bytes()).await
    }

    fn first(&self, provider: Provider, token: &str) -> Value {
        json!({ "sender": BASE64.encode(&self.key.public()), "provider": provider,
            "token": token, "at": now() })
    }

    async fn register(&mut self, provider: Provider, token: &str) -> (u16, Value) {
        let (status, said) = self.ask(push::REGISTER, &self.first(provider, token)).await;
        self.registration = said["registration"].as_str().unwrap_or_default().into();
        (status, said)
    }

    async fn next(&mut self, path: &str, more: Value) -> (u16, Value) {
        self.seq += 1;
        let mut body = json!({ "registration": self.registration, "seq": self.seq });
        for (name, value) in more.as_object().unwrap() {
            body[name] = value.clone();
        }
        self.ask(path, &body).await
    }

    async fn confirm(&mut self, challenge: &str) -> (u16, Value) {
        self.next(push::CONFIRM, json!({ "challenge": challenge }))
            .await
    }

    async fn send(&mut self) -> (u16, Value) {
        let sealed = BASE64.encode(&[7; SEALED]);
        self.next(push::SEND, json!({ "ttl": 600, "sealed": sealed }))
            .await
    }
}

async fn gateway(services: &Services) -> SocketAddr {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sei-push.toml");
    std::fs::write(&file, &services.config).unwrap();
    let config = Config::read(&file).unwrap();
    let listener = TcpListener::bind(config.listen).await.unwrap();
    let at = listener.local_addr().unwrap();
    let gateway = Gateway::open(&config, services.tls.clone()).unwrap();
    tokio::spawn(gateway.serve(listener));
    at
}

/// The phone gives back what came to it.
async fn agreed(services: &Services, at: SocketAddr, provider: Provider, token: &str) -> Sender {
    let mut space = Sender::new(at);
    assert_eq!(space.register(provider, token).await.0, 202);
    let got = services.got().pop().unwrap();
    let challenge = got.sei()["challenge"].as_str().unwrap();
    assert_eq!(space.confirm(challenge).await.0, 200);
    space
}

fn error(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["error"].as_str().unwrap_or_default())
}

fn state(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join("state.db")).unwrap()
}

fn has(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

#[tokio::test]
async fn only_whoever_a_phone_agreed_to_sends_to_it_and_only_what_it_alone_can_read() {
    for (provider, token) in [(Provider::Apns, APPLE), (Provider::Fcm, GOOGLE)] {
        let dir = tempfile::tempdir().unwrap();
        let services = Services::start(dir.path()).await;
        let at = gateway(&services).await;
        let mut space = Sender::new(at);
        let first = space.first(provider, token);
        let (status, said) = space.register(provider, token).await;
        assert_eq!((status, &said["expires_in"]), (202, &json!(300)));

        // Whoever knows a token causes nothing that a person sees.
        let got = services.got().pop().unwrap();
        assert_eq!(got.token, token);
        match provider {
            Provider::Apns => {
                assert_eq!(got.headers["apns-push-type"], "background");
                assert_eq!(got.body["aps"], json!({ "content-available": 1 }));
            }
            Provider::Fcm => assert!(got.body["message"]["notification"].is_null()),
        }
        let sent = got.sei()["challenge"].as_str().unwrap().to_owned();
        assert!(
            !said.to_string().contains(&sent),
            "the Space knows it already"
        );
        // Nor can they send before the phone agreed, or by guessing.
        assert_eq!(error(&space.send().await), (403, "not_confirmed"));
        assert_eq!(
            error(&space.confirm("guess").await),
            (403, "wrong_challenge")
        );
        assert_eq!(space.confirm(&sent).await.0, 200);
        assert_eq!(error(&space.confirm(&sent).await), (403, "not_confirmed"));

        let real = Signer::generate().unwrap();
        let phone = PushKey::generate().unwrap();
        let secret = b"Pay the invoice of Example Ltd?";
        let sealed = seal(&real, &phone.public(), &space.registration, secret).unwrap();
        let text = BASE64.encode(&sealed);
        let more = json!({ "ttl": 600, "sealed": text });
        assert_eq!(space.next(push::SEND, more).await.0, 200);
        let got = services.got().pop().unwrap();
        assert_eq!(
            (got.token.as_str(), &got.sei()["sealed"]),
            (token, &json!(text))
        );
        let named = got.sei()["registration"].as_str().unwrap();
        let opened = phone.open(&real.public(), named, &sealed).unwrap();
        assert_eq!(opened, secret);
        if provider == Provider::Apns {
            // What it shows if the phone cannot open it says nothing, and Apple takes no more.
            let shown = json!({ "title": "Sei", "body": "Something needs you" });
            assert_eq!(got.body["aps"]["alert"], shown);
            assert_eq!(got.body["aps"]["mutable-content"], 1);
            assert!(got.body.to_string().len() <= 4096);
        }

        // Neither the same request nor one by somebody else counts, and none names a phone.
        let before = services.got().len();
        let same = json!({ "registration": space.registration, "seq": space.seq, "ttl": 600,
            "sealed": text });
        assert_eq!(
            error(&space.ask(push::SEND, &same).await),
            (409, "replayed")
        );
        assert_eq!(
            error(&space.ask(push::REGISTER, &first).await),
            (409, "replayed")
        );
        let mut stranger = Sender::new(at);
        stranger.registration = space.registration.clone();
        stranger.seq = 100;
        assert_eq!(error(&stranger.send().await), (401, "unauthorized"));
        let other = json!({ "token": token, "ttl": 600, "sealed": text });
        assert_eq!(
            error(&space.next(push::SEND, other).await),
            (400, "invalid")
        );
        // What is signed for one thing is not signed for another.
        let body = json!({ "registration": space.registration, "seq": 99 }).to_string();
        let signature = sign(&space.key, push::SEND, body.as_bytes());
        let answer = post(at, push::REVOKE, &signature, body.as_bytes()).await;
        assert_eq!(error(&answer), (401, "unauthorized"));

        // Revoked, nothing is left of the phone, and the first request does not bring it back.
        assert!(has(&state(dir.path()), token));
        assert_eq!(space.next(push::REVOKE, json!({})).await.0, 200);
        assert_eq!(error(&space.send().await), (410, "gone"));
        assert_eq!(
            error(&space.ask(push::REGISTER, &first).await),
            (409, "replayed")
        );
        assert!(!has(&state(dir.path()), token));
        assert_eq!(services.got().len(), before);
    }
}

#[tokio::test]
async fn guesses_floods_and_old_requests_end() {
    let dir = tempfile::tempdir().unwrap();
    let services = Services::start(dir.path()).await;
    let at = gateway(&services).await;

    let mut guesser = Sender::new(at);
    guesser.register(Provider::Apns, APPLE).await;
    let sent = services.got()[0].sei()["challenge"]
        .as_str()
        .unwrap()
        .to_owned();
    for _ in 0..4 {
        assert_eq!(
            error(&guesser.confirm("guess").await),
            (403, "wrong_challenge")
        );
    }
    assert_eq!(error(&guesser.confirm("guess").await), (410, "gone"));
    assert_eq!(error(&guesser.confirm(&sent).await), (410, "gone"));

    // However it is written, it is one phone.
    for nth in 1..10 {
        let token = if nth % 2 == 0 {
            APPLE.into()
        } else {
            APPLE.to_uppercase()
        };
        assert_eq!(
            Sender::new(at).register(Provider::Apns, &token).await.0,
            202
        );
    }
    let answer = Sender::new(at).register(Provider::Apns, APPLE).await;
    assert_eq!(error(&answer), (429, "limited"));
    assert_eq!(services.got().len(), 10);

    let mut space = agreed(&services, at, Provider::Fcm, GOOGLE).await;
    for _ in 0..20 {
        assert_eq!(space.send().await.0, 200);
    }
    assert_eq!(error(&space.send().await), (429, "limited"));
    // Nobody else waits for that one.
    let mut other = agreed(&services, at, Provider::Fcm, "another-phone-altogether").await;
    assert_eq!(other.send().await.0, 200);
    // Signed in once for all of them.
    assert_eq!(services.seen.lock().unwrap().signed_in, 1);

    let old = Sender::new(at);
    let mut body = old.first(Provider::Fcm, GOOGLE);
    body["at"] = json!(now() - 11 * 60 * 1000);
    assert_eq!(
        error(&old.ask(push::REGISTER, &body).await),
        (401, "expired")
    );
    let as_long = format!("{}/../../v1/other", "a".repeat(64));
    for token in [as_long.as_str(), "a b", "", &"a".repeat(3000)] {
        for provider in [Provider::Apns, Provider::Fcm] {
            let answer = Sender::new(at).register(provider, token).await;
            assert_eq!(error(&answer), (422, "token_refused"), "{token}");
        }
    }
    let plain = json!({ "ttl": 600, "sealed": BASE64.encode(b"hello") });
    assert_eq!(
        error(&other.next(push::SEND, plain).await),
        (400, "invalid")
    );
    let large = json!({ "sealed": "A".repeat(9000) });
    assert_eq!(
        error(&other.next(push::SEND, large).await),
        (413, "too_large")
    );
    assert_eq!(post(at, push::SEND, "", b"{}").await.0, 401);
}

#[tokio::test]
async fn a_phone_that_is_gone_is_forgotten_and_a_provider_that_is_down_is_not_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let services = Services::start(dir.path()).await;
    let at = gateway(&services).await;
    for (provider, token, gone) in [
        (Provider::Apns, APPLE, (410, "Unregistered")),
        (Provider::Fcm, GOOGLE, (404, "UNREGISTERED")),
    ] {
        let mut space = agreed(&services, at, provider, token).await;
        services.fails(token, (503, "ServiceUnavailable"));
        assert_eq!(error(&space.send().await), (503, "provider_unreachable"));
        services.seen.lock().unwrap().fails.clear();
        assert_eq!(space.send().await.0, 200);
        assert!(has(&state(dir.path()), token));
        services.fails(token, gone);
        assert_eq!(error(&space.send().await), (410, "gone"));
        assert!(!has(&state(dir.path()), token));
        // One that leads nowhere from the start is not kept either.
        let answer = Sender::new(at).register(provider, token).await;
        assert_eq!(error(&answer), (422, "token_refused"));
        assert!(!has(&state(dir.path()), token));
    }
}

/// The program itself: what it wants to start, what it keeps over a restart, and what it says.
#[tokio::test]
async fn the_program_needs_its_accounts_keeps_its_registrations_and_names_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let services = Services::start(dir.path()).await;
    let file = |name: &str| dir.path().join(name);
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = services.config.replace("127.0.0.1:0", &free.to_string());
    std::fs::write(file("root.pem"), &services.pem).unwrap();
    let start = |config: &str| {
        std::fs::write(file("sei-push.toml"), config).unwrap();
        std::process::Command::new(env!("CARGO_BIN_EXE_sei-push"))
            .args(["--config", file("sei-push.toml").to_str().unwrap()])
            .env("SSL_CERT_FILE", file("root.pem"))
            .stderr(
                std::fs::File::options()
                    .append(true)
                    .create(true)
                    .open(file("log"))
                    .unwrap(),
            )
            .spawn()
            .unwrap()
    };
    let said = || std::fs::read_to_string(file("log")).unwrap();
    // Without an account it has nothing to do.
    let none = config.split("[apns]").next().unwrap();
    assert!(!start(none).wait().unwrap().success());
    assert!(said().contains("set apns, fcm or both"));
    // Nor does it send tokens in the open.
    let open = config.replace("https://localhost", "http://localhost");
    assert!(!start(&open).wait().unwrap().success());
    assert!(said().contains("starts with https://"));
    // A key that is open to everybody is not used.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file("apns.p8"), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!start(&config).wait().unwrap().success());
    assert!(said().contains("everybody on this machine"));
    std::fs::set_permissions(file("apns.p8"), std::fs::Permissions::from_mode(0o600)).unwrap();

    let up = || async {
        for _ in 0..200 {
            if TcpStream::connect(free).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("it does not start: {}", said());
    };
    let mut running = start(&config);
    up().await;
    let mut space = agreed(&services, free, Provider::Apns, APPLE).await;
    let mut google = agreed(&services, free, Provider::Fcm, GOOGLE).await;
    running.kill().unwrap();
    running.wait().unwrap();
    let mut running = start(&config);
    up().await;
    assert_eq!((space.send().await.0, google.send().await.0), (200, 200));
    space.seq -= 1;
    assert_eq!(error(&space.send().await), (409, "replayed"));
    // An answer could quote what it was asked.
    services.fails(APPLE, (400, APPLE));
    assert_eq!(error(&space.send().await), (502, "provider_refused"));
    running.kill().unwrap();
    running.wait().unwrap();

    let said = said();
    assert!(said.contains("Apple refused it: 400"), "{said}");
    for got in services.got() {
        let sei = got.sei();
        for word in [
            &sei["registration"],
            &sei["challenge"],
            &sei["sealed"],
            &json!(got.token),
        ] {
            let word = word.as_str().unwrap_or("nothing");
            assert!(!said.contains(word) || word == "nothing", "{said}");
        }
    }
    let mode = std::fs::metadata(file("state.db"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}
