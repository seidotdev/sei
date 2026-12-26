//! `sei web`, with stand-ins for the page and for the browser.
use super::quic::{LONG, Phone, SOON, call, code, ended, until};
use super::relay::{Service, official};
use super::remote::{configure, run};
use super::*;
use sei_link::{
    identity::{Host, write_private},
    local::LinkError,
    offer::Offer,
    peer::{Peer, Protocol, Relay, RelayState},
};
use sei_relay_grant::{SigningKey, device_grant, provisional_grant};
use sei_types::{error::ErrorCode, schema::DeviceKind};
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream, UdpSocket},
    process::Child,
    time::Instant,
};

/// `sei web` that is ready, and the link for a browser.
pub struct Web {
    command: Child,
    pub link: String,
    pub port: u16,
}

impl Web {
    pub fn open(dir: &Path) -> Self {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut command = command(dir, "hang", &["web", "--port", &port.to_string()]);
        let mut command = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(command.stdout.as_mut().unwrap());
        let mut said = String::new();
        while !said.contains("#pair=") {
            assert!(out.read_line(&mut said).unwrap() > 0, "it ended: {said}");
        }
        assert!(
            said.contains(&format!("http://127.0.0.1:{port} ")),
            "{said}"
        );
        let link = said.lines().last().unwrap().to_owned();
        // It opens this page, and not one on the internet.
        assert!(link.starts_with(&format!("http://127.0.0.1:{port}/#pair=")));
        Self {
            command,
            link,
            port,
        }
    }

    /// What it answers to a request with these lines after the first one.
    fn ask(&self, first: &str, lines: &[&str]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let ask = format!("{first} HTTP/1.1\r\n{}\r\n\r\n", lines.join("\r\n"));
        stream.write_all(ask.as_bytes()).unwrap();
        let mut said = Vec::new();
        // One to the relay stays open.
        stream.set_read_timeout(Some(SOON / 5)).unwrap();
        let _ = stream.read_to_end(&mut said);
        String::from_utf8_lossy(&said).into_owned()
    }

    /// End the command, as when its terminal is closed.
    async fn end(&mut self) {
        self.command.kill().unwrap();
        self.command.wait().unwrap();
        let start = Instant::now();
        until("the port to be free", async || {
            TcpListener::bind(("127.0.0.1", self.port)).is_ok()
        })
        .await;
        assert!(start.elapsed() < SOON, "{:?}", start.elapsed());
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.command.kill();
        let _ = self.command.wait();
    }
}

pub fn start(dir: &Path, more: &[&str], tests: &[(&str, &str)]) -> Resident {
    let mut start = command(dir, "hang", &[&["daemon", "start"], more].concat());
    let start = start
        .env("SEI_TEST_LOOPBACK", "1")
        .envs(tests.iter().copied());
    let out = start.output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    Resident(dir.to_owned())
}

/// A folder with a page, and something next to it.
fn page() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("page");
    fs::create_dir(&page).unwrap();
    let write = |name: &str, text: &str| fs::write(page.join(name), text).unwrap();
    write("index.html", "<title>here</title>");
    write("core.wasm", "\0asm");
    write("notes.txt", "not of the page");
    write("../outside.html", "not of the page");
    let page = page.to_str().unwrap().to_owned();
    (dir, page)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_browser_on_the_same_machine_needs_neither_the_internet_nor_a_sign_in() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    configure(dir, None);
    // As if somebody had signed in before.
    let certificate = dir.join("space/relay-certificate.json");
    write_private(&certificate, &"signed", true).unwrap();
    let service = Service::start();
    let (_relay, at, door) = official(None).await;
    let both = format!("{} http://{at}", service.url);
    let (_page, page) = page();
    let tests = [
        ("SEI_TEST_OFFICIAL", both.as_str()),
        ("SEI_TEST_WEB_PAGE", page.as_str()),
    ];
    let _daemon = start(dir, &["--offline"], &tests);
    let mut web = Web::open(dir);
    let port = web.port;
    let own = format!("http://127.0.0.1:{port}");

    let (mut browser, offer) = Phone::new(&web.link, true).await;
    assert_eq!(offer.paths.relay_url.as_ref(), Some(&own));
    assert!(offer.paths.addresses.is_empty() && offer.paths.direct.is_empty());
    let id = browser.pair(&offer, DeviceKind::Web).await;
    let over = browser.come().await.unwrap();
    call(&over, "session.list", json!({})).await.unwrap();
    // Whatever the Space tells it leads to the same place.
    assert_eq!(browser.known.paths.relay_url.as_ref(), Some(&own));
    // The other name of this machine is as good.
    let mut by_name = browser.known.clone();
    by_name.paths.relay_url = Some(format!("http://localhost:{port}"));
    browser.keep(by_name).await;
    let over = browser.dial(Protocol::Deck).await.unwrap();
    call(&over, "session.list", json!({})).await.unwrap();

    // A second one at the same place says what is wrong, and the first one goes on.
    let (exit, _, said) = run(dir, &["web", "--port", &port.to_string()]);
    assert!(
        exit == 1 && said.contains("cannot be used"),
        "{exit} {said}"
    );
    assert!(!over.is_closed());
    // This browser alone can be shut out.
    assert_eq!(run(dir, &["device", "revoke", &id]).0, 0);
    let why = ended(&over).await;
    assert!(matches!(why, LinkError::Refused(e) if e.code == ErrorCode::DeviceRevoked));

    // Nobody elsewhere heard of any of this, and it is over with the command. What it needed is
    // gone too: its link, and what kept the daemon there.
    web.end().await;
    let mut unused = Web::open(dir);
    unused.end().await;
    let again = Web::open(dir);
    let old = Offer::parse(&unused.link).unwrap();
    let mut late = Offer::parse(&again.link).unwrap();
    (late.offer, late.token) = (old.offer, old.token);
    let (late, offer) = Phone::new(&late.link().unwrap(), true).await;
    let said = late.ask_to_pair(&offer, DeviceKind::Web).await;
    assert_eq!(code(said), ErrorCode::Unauthorized);
    drop(again);
    let book = door.0.lock().unwrap();
    assert!(book.here.is_empty() && book.away.is_empty(), "{book:?}");
    assert_eq!(service.reached(), 0);
    let log = fs::read_to_string(dir.join("space/daemon.log")).unwrap();
    let shown = [offer.grant.as_deref(), browser.known.relay_grant()];
    for grant in shown {
        assert!(!log.contains(grant.unwrap()), "{log}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_and_its_relay_are_for_this_machine_and_this_space_only() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    configure(dir, None);
    let (_page, page) = page();
    let tests = [("SEI_TEST_WEB_PAGE", page.as_str())];
    let _daemon = start(dir, &[], &tests);
    let mut web = Web::open(dir);
    let port = web.port;
    let own = format!("host: 127.0.0.1:{port}");
    let by_name = format!("host: localhost:{port}");

    let got = web.ask("GET /", &[&own]);
    assert!(got.starts_with("HTTP/1.1 200 ") && got.ends_with("<title>here</title>"));
    let policy = (got.lines()).find(|line| line.starts_with("content-security-policy: "));
    let policy = policy.unwrap();
    for part in [
        "default-src 'none'",
        "script-src 'self' 'wasm-unsafe-eval';",
        "connect-src 'self';",
        "frame-ancestors 'none'",
    ] {
        assert!(policy.contains(part), "{policy}");
    }
    let wasm = web.ask("GET /core.wasm", &[&own]);
    assert!(wasm.contains("content-type: application/wasm"), "{wasm}");
    // The same page under the other name would be another device.
    let moved = web.ask("GET /index.html?a=b", &[&by_name]);
    assert!(moved.starts_with("HTTP/1.1 307 "), "{moved}");
    assert!(moved.contains(&format!(
        "location: http://127.0.0.1:{port}/index.html?a=b\r\n"
    )));
    for path in ["/notes.txt", "/none.js", "/../outside.html"] {
        let got = web.ask(&format!("GET {path}"), &[&own]);
        assert!(got.starts_with("HTTP/1.1 404 "), "{path} {got}");
    }

    // Another website that points a name of its own here, or opens a WebSocket to it.
    let opens = |version: &str, more: &[&str]| {
        let version = format!("sec-websocket-protocol: {version}");
        let upgrade = [
            "connection: upgrade",
            "upgrade: websocket",
            "sec-websocket-version: 13",
            "sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==",
            &version,
        ];
        web.ask("GET /relay", &[&upgrade, more].concat())
    };
    let (v2, v3) = ("iroh-relay-v2", "iroh-relay-v3");
    let page = |origin: &str| format!("origin: http://{origin}:{port}");
    for host in [("127.0.0.1", &own), ("localhost", &by_name)] {
        assert!(opens(v3, &[host.1, &page(host.0)]).starts_with("HTTP/1.1 101 "));
        assert!(opens(v2, &[host.1, &page(host.0)]).starts_with("HTTP/1.1 426 "));
        for origin in ["evil.test", "127.0.0.1.evil.test"] {
            let got = opens(v3, &[host.1, &page(origin)]);
            assert!(got.starts_with("HTTP/1.1 403 "), "{got}");
        }
        assert!(opens(v3, &[host.1, "cookie: a=b"]).starts_with("HTTP/1.1 403 "));
        assert!(web.ask("GET /ping", &[host.1]).starts_with("HTTP/1.1 200 "));
    }
    for path in ["/", "/ping"] {
        let got = web.ask(
            &format!("GET {path}"),
            &[&format!("host: evil.test:{port}")],
        );
        assert!(
            got.starts_with("HTTP/1.1 403 ") && !got.contains("here"),
            "{got}"
        );
    }

    // It is not there for other machines. This finds an address of this one, and sends nothing.
    let any = UdpSocket::bind("0.0.0.0:0").unwrap();
    any.connect("192.0.2.1:9").unwrap();
    let outward = any.local_addr().unwrap().ip();
    assert!(TcpStream::connect((outward, port)).is_err(), "{outward}");

    // Who has nothing from this Space, or something from another one, does not get in.
    let space = Host::open(&dir.join("space")).unwrap().transport.private();
    let space = SigningKey::from_bytes(&space);
    let stranger = SigningKey::from_bytes(&[5; 32]);
    let who = stranger.verifying_key().to_bytes();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let come = async |grant: Option<String>| {
        let url = format!("http://127.0.0.1:{port}");
        let relay = Relay { url, grant };
        let peer = Peer::bind(&stranger.to_bytes(), Some(&[]), Some(&relay), false).await;
        let peer = peer.unwrap();
        (peer.relay_answer().await, peer)
    };
    for (grant, why) in [
        (None, "not-allowed"),
        (Some(device_grant(&stranger, &who)), "space-offline"),
        (Some(provisional_grant(&stranger, now)), "space-offline"),
        (Some(device_grant(&space, &[6; 32])), "bad-grant"),
        (Some(provisional_grant(&space, now - 301)), "expired"),
    ] {
        let (said, peer) = come(grant).await;
        assert_eq!(said, RelayState::Refused(why.into()));
        peer.close().await;
    }
    let (said, peer) = come(Some(device_grant(&space, &who))).await;
    assert_eq!(said, RelayState::Connected);
    peer.close().await;
    // What a link gives ends, also for whoever is there with it.
    let (said, peer) = come(Some(provisional_grant(&space, now - 296))).await;
    assert_eq!(said, RelayState::Connected);
    until(
        "its time to be over",
        async || matches!(peer.relay(), RelayState::Refused(why) if why == "expired"),
    )
    .await;

    // Whoever stops the daemon does not get a new one because of a page.
    super::transfer::stop(dir);
    let start = Instant::now();
    assert_eq!(web.command.wait().unwrap().code(), Some(4));
    assert!(start.elapsed() < LONG && daemon_gone(dir));
}

#[test]
fn without_a_built_in_page_the_command_says_so() {
    let (dir, _repo, _project) = space();
    let _daemon = start(dir.path(), &[], &[]);
    let (exit, out, said) = run(dir.path(), &["web"]);
    assert!(
        exit == 1 && out.is_empty() && said.contains("no web page yet"),
        "{exit} {said}"
    );
    assert_eq!(run(dir.path(), &["web", "--port", "80"]).0, 2);
}
