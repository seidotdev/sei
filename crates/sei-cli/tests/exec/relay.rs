//! Signing in for the official relay, against stand-ins for the sign-in service and that relay.
//! Neither of them exists yet, and nothing here leaves this machine.
use super::quic::{LONG, Phone, SOON, call, code, ended, follow_link, here, invite, until};
use super::remote::{devices, forge, paired, run, there};
use super::transfer::{PASS, done, receive, secret, stop, used};
use super::*;
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use iroh_relay::server::{
    Access, AccessControl, ClientRequest, RelayConfig, RelayUrls, Server, ServerConfig,
};
use sei_link::{local::LinkError, peer::Protocol};
use sei_relay_grant::{SigningKey, Verified, space_certificate, verify};
use sei_types::{error::ErrorCode, schema::DeviceKind};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, ErrorKind, Write},
    net::{SocketAddr, TcpListener},
    os::unix::fs::PermissionsExt,
    process::Child,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::time::{sleep, timeout};

/// The key of the stand-in for the service.
fn key() -> SigningKey {
    SigningKey::from_bytes(&[42; 32])
}

struct Asked {
    space: [u8; 32],
    confirmed: Option<[u8; 16]>,
}

#[derive(Default)]
struct Desk {
    logins: HashMap<String, Asked>,
    /// How often anybody connected.
    reached: usize,
    /// What it answers next, instead of what it should.
    instead: Option<(&'static str, Value)>,
}

/// The sign-in service. It checks what a Space signed.
#[derive(Clone)]
pub(super) struct Service {
    pub(super) url: String,
    desk: Arc<Mutex<Desk>>,
}

impl Service {
    pub(super) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let service = Self {
            url,
            desk: Arc::default(),
        };
        let own = service.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                own.desk.lock().unwrap().reached += 1;
                let Some(request) = proxy::request(&mut stream) else {
                    continue;
                };
                let (status, body) = own.answer(&request);
                let body = body.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        service
    }

    fn answer(&self, request: &str) -> (&'static str, Value) {
        let mut desk = self.desk.lock().unwrap();
        if let Some(instead) = desk.instead.take() {
            return instead;
        }
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        let ask: Value = serde_json::from_str(body).unwrap();
        let bytes = |name: &str| {
            let text = ask[name].as_str().unwrap();
            HEXLOWER.decode(text.as_bytes()).unwrap()
        };
        let (space, login) = (bytes("space").try_into().unwrap(), bytes("login"));
        let new = head.starts_with("POST /v1/login ");
        assert!(new || head.starts_with("POST /v1/certificate "), "{head}");
        let when = match new {
            true => ask["time"].as_u64().unwrap().to_be_bytes().to_vec(),
            false => Vec::new(),
        };
        let purpose = match new {
            true => "sei-relay-login-request-v1",
            false => "sei-relay-login-collect-v1",
        };
        let signed = [&login[..], &when, self.url.as_bytes()].concat();
        let signature = bytes("signature").try_into().unwrap();
        assert!(sei_crypto::verify(&space, purpose, &signed, &signature));
        let login = HEXLOWER.encode(&login);
        if new {
            let confirmed = None;
            desk.logins.insert(login, Asked { space, confirmed });
            return (
                "200 OK",
                json!({ "code": "BCDF-GHJK", "expires_in": 600, "interval": 1 }),
            );
        }
        match &desk.logins[&login] {
            Asked {
                space: of,
                confirmed: Some(account),
            } if *of == space => {
                let certificate = space_certificate(&key(), 1, account, &space);
                ("200 OK", json!({ "certificate": certificate }))
            }
            _ => ("202 Accepted", json!({ "waiting": true })),
        }
    }

    /// The Owner confirms the one code that waits.
    fn confirm(&self, account: u8) {
        let mut desk = self.desk.lock().unwrap();
        let mut waits = desk.logins.values_mut().filter(|l| l.confirmed.is_none());
        waits.next().expect("nobody waits").confirmed = Some([account; 16]);
        assert!(waits.next().is_none());
    }

    fn says(&self, status: &'static str, body: Value) {
        self.desk.lock().unwrap().instead = Some((status, body));
    }

    pub(super) fn reached(&self) -> usize {
        self.desk.lock().unwrap().reached
    }
}

/// Which Spaces have been at the relay, and whom it turned away.
#[derive(Default, Debug)]
pub(super) struct Book {
    pub(super) here: HashSet<[u8; 32]>,
    pub(super) away: Vec<([u8; 32], &'static str)>,
    /// Lets no device in any more, for this reason.
    blocks: Option<&'static str>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Door(pub(super) Arc<Mutex<Book>>);

impl Door {
    pub(super) fn block(&self) {
        self.shut("blocked");
    }

    pub(super) fn shut(&self, why: &'static str) {
        self.0.lock().unwrap().blocks = Some(why);
    }

    /// How often it turned somebody away.
    pub(super) fn refused(&self) -> usize {
        self.0.lock().unwrap().away.len()
    }
}

impl AccessControl for Door {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let who = *request.endpoint_id().as_bytes();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let keys = [(1, key().verifying_key())];
        let mut book = self.0.lock().unwrap();
        let shown = request.auth_token();
        let why = match shown.map(|grant| verify(&grant, &who, now, &keys)) {
            Some(Ok(Verified::Space { .. })) => {
                book.here.insert(who);
                return Access::Allow;
            }
            Some(Ok(Verified::Device { .. })) if let Some(why) = book.blocks => why,
            Some(Ok(Verified::Device { space } | Verified::Provisional { space, .. }))
                if book.here.contains(&space) =>
            {
                return Access::Allow;
            }
            Some(Ok(_)) => "space-offline",
            Some(Err(_)) => "bad-grant",
            None => "sign-in-needed",
        };
        book.away.push((who, why));
        let reason = Some(why.into());
        Access::Deny { reason }
    }
}

/// The official relay, which wants a certificate from the Space. At `at`, or a free port.
pub(super) async fn official(at: Option<SocketAddr>) -> (Server, SocketAddr, Door) {
    let at = at.unwrap_or("127.0.0.1:0".parse().unwrap());
    // While it was gone, a connection of another test may have got its port.
    let until = Instant::now() + Duration::from_secs(20);
    let listener = loop {
        match TcpListener::bind(at) {
            Err(e) if e.kind() == ErrorKind::AddrInUse && Instant::now() < until => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            bound => break bound.unwrap(),
        }
    };
    let at = listener.local_addr().unwrap();
    let (server, door) = official_as(listener, &format!("http://{at}")).await;
    (server, at, door)
}

pub(super) async fn official_as(listener: TcpListener, url: &str) -> (Server, Door) {
    let door = Door::default();
    let mut config = RelayConfig::from_http_listener(listener).unwrap();
    config.access = Arc::new(door.clone());
    config.relay_urls = Some(RelayUrls::new([url.parse().unwrap()]).unwrap());
    let mut all = ServerConfig::default();
    all.relay = Some(config);
    (Server::spawn(all).await.unwrap(), door)
}

fn start(dir: &Path, service: &Service, relay: &str, more: &[&str]) -> Resident {
    let mut start = command(dir, "hang", &[&["daemon", "start"], more].concat());
    start.env("SEI_TEST_LOOPBACK", "1");
    start.env("SEI_TEST_OFFICIAL", format!("{} {relay}", service.url));
    let out = start.output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    Resident(dir.to_owned())
}

/// `sei relay login`, up to where it waits, and what it said until then.
fn login(dir: &Path) -> (Child, String) {
    let mut login = command(dir, "hang", &["relay", "login"]);
    let mut login = login.stdout(Stdio::piped()).spawn().unwrap();
    let mut out = BufReader::new(login.stdout.as_mut().unwrap());
    let mut said = String::new();
    while !said.contains("Waiting") {
        assert!(out.read_line(&mut said).unwrap() > 0, "it ended: {said}");
    }
    (login, said)
}

pub(super) fn sign_in(dir: &Path, service: &Service, account: u8) {
    let (mut waits, _) = login(dir);
    service.confirm(account);
    assert!(waits.wait().unwrap().success());
}

pub(super) async fn status(dir: &Path) -> Value {
    here(dir, "relay.status", json!({})).await.unwrap()
}

fn retry(device: &Path, relay: &str) -> (i32, String, String) {
    let mut retry = command(device, "hang", &["space", "retry", "work"]);
    retry.env("SEI_TEST_LOOPBACK", "1");
    let out = retry
        .env("SEI_TEST_OFFICIAL", format!("- {relay}"))
        .output();
    let out = out.unwrap();
    (
        out.status.code().unwrap(),
        text(&out.stdout),
        text(&out.stderr),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_signs_in_once_and_no_device_has_to_do_anything_for_it() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    super::remote::configure(dir, None);
    let service = Service::start();
    let (_relay, at, door) = official(None).await;
    let relay = format!("http://{at}");
    let _daemon = start(dir, &service, &relay, &[]);

    // Paired while there is no relay at all: nobody is led to one, or goes there.
    let (mut near, _) = Phone::paired(dir, false).await;
    assert_eq!(near.known.paths.relay_url, None);
    // One that is somewhere else by now goes to the official relay only when it is asked to, once.
    let (device, _) = paired(dir, "away", &[]);
    let device = device.path();
    forge(device, |space| {
        space["addresses"] = json!(["127.0.0.1:1"]);
    });
    let seen = || {
        let seen = door.0.lock().unwrap();
        seen.here.len() + seen.away.len()
    };
    let (code, _, said) = there(device, &["agents"]);
    assert!(code != 0 && said.contains("sei relay login"), "{said}");
    assert!(said.contains("sei space retry work"), "{said}");
    assert_eq!(seen(), 0);
    let (code, _, said) = retry(device, &relay);
    assert!(code != 0 && said.contains("space-offline"), "{said}");
    assert!(said.contains("sei relay login"), "{said}");
    let before = seen();
    assert_ne!(before, 0);
    assert_ne!(there(device, &["agents"]).0, 0);
    assert_eq!(seen(), before);
    let set = here(dir, "space.set_relay", json!({ "url": relay })).await;
    assert!(matches!(set, Err(LinkError::Refused(e)) if e.message.contains("sei relay login")));
    let is = status(dir).await;
    let (_, space) = near.known.endpoint_keys().unwrap();
    assert_eq!(
        (&is["relay"], &is["signed_in"], &is["state"]),
        (&Value::Null, &json!(false), &json!("off"))
    );
    assert_eq!(is["endpoint_id"], HEXLOWER.encode(&space));
    assert!(door.0.lock().unwrap().here.is_empty());
    assert_eq!(service.reached(), 0);

    // It opens no browser and wants none here: a person takes the code to any other machine.
    let over = near.come().await.unwrap();
    let (mut waits, said) = login(dir);
    assert!(said.contains(&format!("Open {} in any browser", service.url)));
    let with_code = said.lines().filter(|line| line.contains("BCDF-GHJK"));
    let with_code: Vec<_> = with_code.map(str::trim).collect();
    assert_eq!(with_code, ["BCDF-GHJK"], "never in an address");
    let shown: String = said.split_whitespace().collect();
    assert!(shown.contains(&HEXLOWER.encode(&space)), "{said}");
    // Something that passes does not end the wait, and before the confirmation nothing changes.
    service.says("503 Service Unavailable", json!({}));
    sleep(Duration::from_secs(3)).await;
    assert!(waits.try_wait().unwrap().is_none());
    assert_eq!(status(dir).await["signed_in"], false);
    assert!(!over.is_closed());
    service.confirm(7);
    assert!(waits.wait().unwrap().success());

    let file = dir.join("space/relay-certificate.json");
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let certificate: String = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    until("the relay to be used", async || {
        status(dir).await["state"] == "connected"
    })
    .await;
    let (_, told, _) = run(dir, &["relay", "status"]);
    for part in [&relay, "yes", "connected", &HEXLOWER.encode(&space)] {
        assert!(told.contains(part), "{told}");
    }
    // Whoever is connected hears of the relay at once.
    assert!(!matches!(ended(&over).await, LinkError::Refused(_)));
    near.come().await.unwrap();
    assert_eq!(near.known.paths.relay_url.as_deref(), Some(&*relay));
    // Whoever was away finds it with what it got when it was paired, and keeps that.
    let before = seen();
    assert_ne!(there(device, &["agents"]).0, 0);
    assert_eq!(seen(), before);
    let (code, _, said) = retry(device, &relay);
    assert_eq!(code, 0, "{said}");
    done(there(device, &["agents"]));
    assert!(run(device, &["space", "list"]).1.contains(&relay));
    assert_eq!(devices(dir).len(), 2);
    // A new one never signs in either.
    let (mut new, offer) = Phone::new(&invite(dir, json!({})).await, true).await;
    new.pair(&offer, DeviceKind::Android).await;
    let over = new.come().await.unwrap();

    // To leave asks nobody, and takes nothing but the way through that relay.
    let (before, asked) = (devices(dir), service.reached());
    assert!(run(dir, &["relay", "logout"]).1.contains("Signed out"));
    assert!(!file.exists());
    timeout(LONG, over.closed()).await.unwrap();
    // It is told there, and has no way then.
    assert!(new.come().await.is_err());
    assert_eq!(new.known.paths.relay_url, None);
    near.come().await.unwrap();
    assert_eq!(near.known.paths.relay_url, None);
    let names = |all: Vec<Value>| all.into_iter().map(|d| d["id"].clone()).collect::<Vec<_>>();
    assert_eq!(names(devices(dir)), names(before));
    assert_eq!(status(dir).await["state"], "off");
    assert_eq!(service.reached(), asked);
    // Another account is as good.
    sign_in(dir, &service, 8);
    until("the relay to be used", async || {
        status(dir).await["state"] == "connected"
    })
    .await;
    follow_link(&mut new, dir).await;
    new.come().await.unwrap();

    let log = fs::read_to_string(dir.join("space/daemon.log")).unwrap();
    for hidden in ["BCDF", &certificate, &certificate[60..90]] {
        assert!(!log.contains(hidden), "{log}");
    }
}

/// A STUN server that sees everybody at port 1024 of 203.0.113.8, as with a router that changes ports,
/// or of another address with that last number. It keeps from which ports it was asked.
pub(super) fn stun() -> (String, Arc<Mutex<Vec<u16>>>, Arc<AtomicU8>) {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = socket.local_addr().unwrap().to_string();
    let asked: Arc<Mutex<Vec<u16>>> = Arc::default();
    let last = Arc::new(AtomicU8::new(8));
    let (own, says) = (asked.clone(), last.clone());
    std::thread::spawn(move || {
        let mut ask = [0; 64];
        while let Ok((n, from)) = socket.recv_from(&mut ask) {
            assert_eq!(n, 20);
            own.lock().unwrap().push(from.port());
            let mut answer = [&[1, 1, 0, 12], &ask[4..20], &[0, 0x20, 0, 8, 0, 1]].concat();
            answer.extend((1024_u16 ^ 0x2112).to_be_bytes());
            let ip = 0xcb00_7100 | u32::from(says.load(Ordering::SeqCst));
            answer.extend((ip ^ 0x2112_a442).to_be_bytes());
            let _ = socket.send_to(&answer, from);
        }
    });
    (at, asked, last)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_opens_its_port_anew_once_to_find_out_its_public_address() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    super::remote::configure(dir, None);
    let service = Service::start();
    let (server, at, _door) = official(None).await;
    let (stun, asked, _) = stun();
    let up = |more: &[&str]| {
        let mut start = command(dir, "hang", &[&["daemon", "start"], more].concat());
        start.env("SEI_TEST_LOOPBACK", "1");
        start.env("SEI_TEST_OFFICIAL", format!("{} http://{at}", service.url));
        let started = start.env("SEI_TEST_STUN", &stun).output().unwrap();
        assert!(started.status.success());
        Resident(dir.to_owned())
    };
    let daemon = up(&[]);
    let (mut near, _) = Phone::paired(dir, false).await;
    let over = near.come().await.unwrap();
    let port = near.known.paths.addresses[0].port();
    // Without that relay nobody is asked.
    assert!(asked.lock().unwrap().is_empty());

    // It comes again to hear of the relay. The port was open before there was one, so to ask from
    // there it has to be opened anew.
    sign_in(dir, &service, 7);
    timeout(LONG, over.closed()).await.unwrap();
    until("the port to be asked for", async || {
        asked.lock().unwrap().contains(&port)
    })
    .await;
    until("the phone to be back", async || near.come().await.is_ok()).await;
    let ports = near.known.paths.addresses.iter().map(|at| at.port());
    assert_eq!(ports.collect::<HashSet<_>>(), [port, 1024].into());
    let over = near.come().await.unwrap();
    // What is asked at the start.
    sleep(Duration::from_secs(6)).await;
    assert!(!over.is_closed());

    // The network is the same when only the relay was gone.
    let before = asked.lock().unwrap().len();
    server.shutdown().await.unwrap();
    let _relay = official(Some(at)).await;
    until("it to ask again", async || {
        asked.lock().unwrap().len() > before
    })
    .await;
    sleep(Duration::from_secs(2)).await;
    assert!(call(&over, "device.list", json!({})).await.is_ok());

    // Nor is anybody asked offline, or with a relay of one's own.
    let count = || asked.lock().unwrap().len();
    drop(daemon);
    let before = count();
    let daemon = up(&["--offline"]);
    near.come().await.unwrap();
    sleep(Duration::from_secs(3)).await;
    assert_eq!(count(), before);
    drop(daemon);
    let _daemon = up(&[]);
    until("it to ask at the start", async || count() > before).await;
    let own = super::page::relay(None, None).0;
    let set = here(dir, "space.set_relay", json!({ "url": own })).await;
    assert_eq!(set.unwrap()["relay"], *own);
    until("the phone to hear of it", async || {
        near.come().await.is_ok() && near.known.paths.relay_url.as_deref() == Some(&*own)
    })
    .await;
    let before = count();
    sleep(Duration::from_secs(6)).await;
    assert_eq!(count(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_in_that_does_not_work_says_why_and_changes_nothing() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    super::remote::configure(dir, None);
    let service = Service::start();
    let _daemon = start(dir, &service, "http://127.0.0.1:1", &[]);
    let file = dir.join("space/relay-certificate.json");
    let says = |word: &str| json!({ "error": word });
    // What it answers when a code is asked for.
    for (status, body, exit, why) in [
        ("401 Unauthorized", says("wrong-clock"), 1, "clock"),
        ("429 Too Many Requests", says("too-many"), 1, "ten minutes"),
        ("400 Bad Request", says("bad-request"), 4, "bad-request"),
        ("400 Bad Request", says("\u{1b}[2J"), 4, "400"),
        (
            "200 OK",
            json!({ "code": "A\u{1b}[2J", "expires_in": 9 }),
            4,
            "200",
        ),
        (
            "302 Found",
            json!({ "code": "AA-AA", "expires_in": 9 }),
            4,
            "302",
        ),
    ] {
        service.says(status, body);
        let (code, out, said) = run(dir, &["relay", "login"]);
        assert!(code == exit && said.contains(why), "{code} {said}");
        assert!(out.is_empty() && !said.contains('\u{1b}'), "{out}{said:?}");
    }
    // And when the certificate is.
    let own = status(dir).await["endpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let own: [u8; 32] = HEXLOWER.decode(own.as_bytes()).unwrap().try_into().unwrap();
    let right = space_certificate(&key(), 1, &[7; 16], &own);
    let mut later = BASE64URL_NOPAD.decode(right.as_bytes()).unwrap();
    later[0] = 2;
    let gives = |certificate: &str| json!({ "certificate": certificate });
    for (status, body, why) in [
        ("403 Forbidden", says("blocked"), "blocked"),
        ("404 Not Found", says("unknown"), "expired"),
        (
            "200 OK",
            gives(&space_certificate(&key(), 1, &[7; 16], &[9; 32])),
            "no certificate for this Space",
        ),
        (
            "200 OK",
            gives(&BASE64URL_NOPAD.encode(&later)),
            "no certificate",
        ),
        ("200 OK", gives(&right[4..]), "no certificate"),
        ("200 OK", json!({}), "no certificate"),
    ] {
        let params = json!({ "login": "00".repeat(16), "until": u64::MAX, "interval": 1 });
        service.says(status, body);
        match here(dir, "relay.collect", params).await {
            Err(LinkError::Refused(e)) => assert!(e.message.contains(why), "{}", e.message),
            other => panic!("{why}: {:?}", other.is_ok()),
        }
        assert!(!file.exists(), "{why}");
    }
    // A code that nobody confirms ends by itself.
    let asked = here(dir, "relay.login", json!({})).await.unwrap();
    let end = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() + 1;
    let params = json!({ "login": asked["login"], "until": end, "interval": 1 });
    let late = timeout(LONG, here(dir, "relay.collect", params)).await;
    assert_eq!(code(late.unwrap()), ErrorCode::Conflict);
    assert_eq!(status(dir).await["signed_in"], false);

    // Offline nobody is asked, and whoever waited for a code hears it.
    let (mut waits, _) = login(dir);
    assert_eq!(run(dir, &["daemon", "start", "--offline"]).0, 0);
    until("the wait to end", async || {
        waits.try_wait().unwrap().is_some_and(|end| !end.success())
    })
    .await;
    let before = service.reached();
    let (code, _, said) = run(dir, &["relay", "login"]);
    assert!(code == 1 && said.contains("offline"), "{said}");
    sleep(SOON * 2).await;
    assert_eq!(service.reached(), before);
}

/// The last thing that the Owner chose is what counts, and nobody else gets the certificate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_in_takes_the_place_of_a_relay_of_ones_own_until_the_next_choice() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let (_own, own_at, _) = official(None).await;
    let own = format!("http://{own_at}");
    super::remote::configure(dir, Some(&own));
    let service = Service::start();
    let (_relay, at, door) = official(None).await;
    let relay = format!("http://{at}");
    let _daemon = start(dir, &service, &relay, &[]);
    let _phone = Phone::paired(dir, false).await;
    assert_eq!(status(dir).await["relay"], *own);
    sign_in(dir, &service, 7);
    until("the relay to be used", async || {
        status(dir).await["state"] == "connected"
    })
    .await;
    assert_eq!(status(dir).await["relay"], *relay);
    assert_eq!(door.0.lock().unwrap().here.len(), 1);
    // This one would take a certificate, and gets none.
    let set = here(dir, "space.set_relay", json!({ "url": own })).await;
    assert!(matches!(set, Err(LinkError::Refused(e)) if e.message.contains("sign-in-needed")));
    let left = here(dir, "relay.logout", json!({})).await.unwrap();
    assert_eq!(
        (&left["signed_out"], &left["relay"]),
        (&json!(true), &json!(own))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_find_a_space_again_after_a_move_and_after_the_relay_or_the_computer_was_off() {
    let (from, _project, _session) = used();
    let from = from.path();
    super::remote::configure(from, None);
    let service = Service::start();
    let (server, at, _) = official(None).await;
    let relay = format!("http://{at}");
    let up = start(from, &service, &relay, &[]);
    sign_in(from, &service, 7);
    let (mut phone, _) = Phone::paired(from, true).await;
    phone.come().await.unwrap().close();
    drop(up);

    let (to, request) = receive();
    let to = to.path();
    super::remote::configure(to, None);
    let file = from.join("space.package");
    let file = file.to_str().unwrap();
    let send = ["space", "export", file, "--move-to", &request];
    done(secret(from, &send, PASS));
    done(secret(to, &["space", "import", file], PASS));
    let up = start(to, &service, &relay, &[]);
    // The certificate was for the old key, so it stayed behind, and the Owner signs in once more.
    assert_eq!(status(to).await["signed_in"], false);
    sign_in(to, &service, 7);
    follow_link(&mut phone, to).await;
    let over = phone.come().await.unwrap();
    assert_eq!(devices(to).len(), 1);

    // The relay starts again and knows nobody. Whoever comes first is told that the Space is not
    // there, which is not that somebody has to sign in.
    drop(up);
    timeout(LONG, over.closed()).await.unwrap();
    server.shutdown().await.unwrap();
    let (server, _, door) = official(Some(at)).await;
    match phone.dial(Protocol::Client).await {
        Err(LinkError::Unreachable(why)) => assert!(why.contains("space-offline"), "{why}"),
        other => panic!("{:?}", other.is_ok()),
    }
    assert!(door.0.lock().unwrap().here.is_empty());
    let _up = start(to, &service, &relay, &[]);
    until("the phone to be back", async || {
        phone.dial(Protocol::Client).await.is_ok()
    })
    .await;
    // Also when only the relay was gone. Whoever was refused there tries again after a pause that
    // grows to half a minute.
    server.shutdown().await.unwrap();
    let (_server, _, door) = official(Some(at)).await;
    until("the Space to be back", async || {
        !door.0.lock().unwrap().here.is_empty()
    })
    .await;
    let back = async {
        while phone.dial(Protocol::Client).await.is_err() {
            sleep(SOON).await;
        }
    };
    timeout(LONG * 2, back).await.unwrap();
    stop(to);
}

/// A device that gets to one of the two only, one that knows of the first only, and an application that
/// hears nothing any more from the relay that it uses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_waits_at_both_official_relays_and_an_application_that_loses_one_loses_nothing() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let _far = super::remote::configure_far(dir, None);
    let service = Service::start();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (first, wire) = super::sdk::wire(listener.local_addr().unwrap().to_string()).await;
    let (_one, door) = official_as(listener, &first).await;
    let (_two, at, other_door) = official(None).await;
    let other = format!("http://{at}");
    let log = dir.join("turns.log");
    let mut start = command(dir, "hang", &["daemon", "start"]);
    start.env("SEI_TEST_LOOPBACK", "1");
    start.env(
        "SEI_TEST_OFFICIAL",
        format!("{} {first} {other}", service.url),
    );
    let started = start.env("FAKE_TURNS_LOG", &log).output().unwrap();
    assert!(started.status.success(), "{}", text(&started.stderr));
    let _daemon = Resident(dir.to_owned());
    sign_in(dir, &service, 7);

    // The certificate leads to both, after one sign-in.
    let (old, _) = Phone::paired(dir, true).await;
    assert_eq!(old.known.paths.relay_url.as_deref(), Some(&*first));
    assert_eq!(old.known.paths.other_relays, std::slice::from_ref(&other));
    let both = async || {
        let is = status(dir).await;
        let others = is["others"].as_array().unwrap();
        is["state"] == "connected" && others.len() == 1 && others[0]["state"] == "connected"
    };
    until("both to be used", both).await;
    let (_, told, _) = run(dir, &["relay", "status"]);
    assert!(told.contains(&first) && told.contains(&other), "{told}");
    let space = old.known.endpoint_keys().unwrap().1;
    for door in [&door, &other_door] {
        assert!(door.0.lock().unwrap().here.contains(&space));
    }
    // This one looks at the first only, as an earlier version does.
    let over = old.dial(Protocol::Client).await.unwrap();
    call(&over, "device.list", json!({})).await.unwrap();
    let (mut elsewhere, _) = Phone::paired(dir, true).await;
    let mut known = elsewhere.known.clone();
    known.paths.relay_url = Some(other.clone());
    known.paths.other_relays.clear();
    elsewhere.keep(known).await;
    let there = elsewhere.dial(Protocol::Client).await.unwrap();
    call(&there, "device.list", json!({})).await.unwrap();

    let session = busy(dir, &project, "fake:hold it", &log);
    let device = tempfile::tempdir().unwrap();
    let link = super::remote::invite(dir, &[]);
    // Only the application is to lose what comes from there, not the Space.
    let came = wire.came.load(Ordering::SeqCst);
    wire.spared.store(came, Ordering::SeqCst);
    let kind = sei_client::DeviceKind::Ios;
    sei_client::pair(device.path(), &link, "work", "app", kind)
        .await
        .unwrap();
    let client = sei_client::Client::new(device.path(), Some("work"));
    let list = json!({ "target": session });
    client.call("agent.queue_list", list, None).await.unwrap();
    let following = client.follow(&session, None);
    let mut seen = Vec::new();
    let next = async |seen: &mut Vec<String>| match following.next().await.unwrap() {
        Some((sei_client::Seen::Event { event, .. }, _)) => {
            seen.push(event["id"].as_str().unwrap().to_owned());
        }
        Some(_) => {}
        None => panic!("it ended"),
    };
    while seen.len() < super::sdk::history(dir, &session).len() {
        timeout(LONG, next(&mut seen)).await.unwrap();
    }

    // The Space takes the message, and the application does not hear of that.
    wire.deaf.store(true, Ordering::SeqCst);
    let since = Instant::now();
    let params = json!({ "target": session, "content": "then test it" });
    let sent = client.call("agent.send", params, Some(sei_client::new_key()));
    timeout(LONG, sent).await.unwrap().unwrap();
    assert!(since.elapsed() < LONG, "{:?}", since.elapsed());
    assert_eq!(waiting(dir, &session).len(), 1, "it was sent twice");
    let stop = json!({ "session_id": session });
    client.call("session.stop", stop, None).await.unwrap();
    until("all to be seen", async || {
        let _ = timeout(SOON, next(&mut seen)).await;
        seen.len() >= super::sdk::history(dir, &session).len()
    })
    .await;
    assert_eq!(seen, super::sdk::history(dir, &session));
    // Whoever is where it works notices nothing.
    assert!(!over.is_closed() && !there.is_closed());

    // What the Space takes away is gone at both, and so is the way after signing out.
    let app = devices(dir).into_iter().find(|d| d["label"] == "app");
    let id = app.unwrap()["id"].as_str().unwrap().to_owned();
    assert_eq!(run(dir, &["device", "revoke", &id]).0, 0);
    let said = client.call("bot.list", json!({}), None).await;
    assert!(
        matches!(said, Err(sei_client::Error::Refused { .. })),
        "{said:?}"
    );
    assert_eq!(run(dir, &["relay", "logout"]).0, 0);
    for over in [&over, &there] {
        timeout(LONG, over.closed()).await.unwrap();
    }
    until("both to be left", async || {
        status(dir).await["state"] == "off"
    })
    .await;
    // It is told there, and has no way then.
    assert!(elsewhere.come().await.is_err());
    assert_eq!(elsewhere.known.paths.relays().count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_page_goes_on_at_the_other_official_relay_when_the_first_falls_silent() {
    page_at_two_relays(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_page_that_one_official_relay_blocks_does_not_go_to_the_other() {
    page_at_two_relays(true).await;
}

/// `SEI_WEB_SDK` is a folder where the npm package is installed; see `scripts/check-web.sh`.
async fn page_at_two_relays(blocks: bool) {
    let Some(app) = std::env::var_os("SEI_WEB_SDK").map(PathBuf::from) else {
        eprintln!("skipped: SEI_WEB_SDK is not set");
        return;
    };
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let _far = super::remote::configure_far(dir, None);
    let service = Service::start();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (first, wire) = super::sdk::wire(listener.local_addr().unwrap().to_string()).await;
    let (_one, door) = official_as(listener, &first).await;
    let (_two, at, _) = official(None).await;
    let other = format!("http://{at}");
    let log = dir.join("turns.log");
    let mut start = command(dir, "hang", &["daemon", "start"]);
    start.env("SEI_TEST_LOOPBACK", "1");
    let both = format!("{} {first} {other}", service.url);
    start.env("SEI_TEST_OFFICIAL", both);
    let started = start.env("FAKE_TURNS_LOG", &log).output().unwrap();
    assert!(started.status.success(), "{}", text(&started.stderr));
    let _daemon = Resident(dir.to_owned());
    sign_in(dir, &service, 7);
    let (_phone, _) = Phone::paired(dir, true).await;
    until("both to be used", async || {
        let is = status(dir).await;
        is["state"] == "connected" && is["others"][0]["state"] == "connected"
    })
    .await;

    let session = busy(dir, &project, "fake:hold it", &log);
    let silence = dir.join("silence");
    let knows = json!({
        "session": session,
        "link": super::remote::invite(dir, &[]),
        "other": other,
        "blocks": blocks,
        "silence": silence,
    });
    // Only the page is to lose what comes from there, not the Space.
    let came = wire.came.load(Ordering::SeqCst);
    wire.spared.store(came, Ordering::SeqCst);
    let page = tokio::task::spawn_blocking(move || {
        super::page::node(&app, "relays.mjs", include_str!("relays.mjs"), &knows)
    });
    let falls = async {
        while !silence.exists() {
            sleep(Duration::from_millis(20)).await;
        }
        if blocks {
            door.block();
            wire.cut.notify_waiters();
        } else {
            wire.deaf.store(true, Ordering::SeqCst);
        }
        std::future::pending::<()>().await;
    };
    let told = tokio::select! {
        told = page => told.unwrap(),
        () = falls => unreachable!(),
    };
    if blocks {
        return;
    }
    assert_eq!(waiting(dir, &session).len(), 1, "it was sent twice");
    assert_eq!(told["events"], json!(super::sdk::history(dir, &session)));
    let took = told["took"].as_f64().unwrap();
    assert!(took < LONG.as_millis() as f64, "{took} ms");
}
