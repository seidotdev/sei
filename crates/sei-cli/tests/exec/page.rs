//! Web pages that use a Space with the package made for them: always through a relay, which here
//! runs in this process.
use super::*;
use iroh_relay::server::{
    Access, AccessControl, ClientRequest, ConnectionId, RelayConfig, RelayUrls, Server,
    ServerConfig,
};
use sei_relay_grant::{Verified, verify};
use serde_json::{Value, json};
use std::{
    net::TcpListener,
    sync::{Arc, Mutex},
};

/// Who came to a relay with what, and who left, in order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Seen {
    Came([u8; 32], Option<Verified>),
    Left([u8; 32]),
}

#[derive(Debug)]
struct Door {
    /// What it says to everybody, if it lets nobody in.
    refuses: Option<&'static str>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl AccessControl for Door {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let who = *request.endpoint_id().as_bytes();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let shown = request.auth_token();
        let shown = shown.map(|grant| verify(&grant, &who, now, &[]));
        match (self.refuses, shown.transpose()) {
            (None, Ok(shown)) => {
                self.seen.lock().unwrap().push(Seen::Came(who, shown));
                Access::Allow
            }
            (why, _) => Access::Deny {
                reason: Some(why.unwrap_or("bad-grant").into()),
            },
        }
    }

    fn on_disconnect(&self, who: iroh_base::EndpointId, _: ConnectionId) {
        self.seen.lock().unwrap().push(Seen::Left(*who.as_bytes()));
    }
}

/// A relay for the rest of the test run. Others know it as `known_as` too.
pub fn relay(
    known_as: Option<&str>,
    refuses: Option<&'static str>,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (all, seen) = config(listener, known_as, refuses);
    std::thread::spawn(|| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let _server = Server::spawn(all).await.unwrap();
            std::future::pending::<()>().await;
        });
    });
    (url, seen)
}

/// The same at `listener`, for as long as what this returns is there.
pub async fn relay_at(listener: TcpListener, known_as: &str) -> Server {
    let (all, _) = config(listener, Some(known_as), None);
    Server::spawn(all).await.unwrap()
}

fn config(
    listener: TcpListener,
    known_as: Option<&str>,
    refuses: Option<&'static str>,
) -> (ServerConfig, Arc<Mutex<Vec<Seen>>>) {
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::default();
    let mut config = RelayConfig::from_http_listener(listener).unwrap();
    config.access = Arc::new(Door {
        refuses,
        seen: Arc::clone(&seen),
    });
    let names = [Some(&*url), known_as].into_iter().flatten();
    let names = names.map(|name| name.parse().unwrap());
    config.relay_urls = Some(RelayUrls::new(names).unwrap());
    let mut all = ServerConfig::default();
    all.relay = Some(config);
    (all, seen)
}

/// A Space at a relay with a Session that is busy, and the relay.
struct Used {
    // It ends before its folder is gone.
    _daemon: Resident,
    dir: tempfile::TempDir,
    session: String,
    relay: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// Pages know the relay as `way`.
fn used(way: &str) -> Used {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let (relay, seen) = relay(Some(way), None);
    let config = format!(
        "listen = \"127.0.0.1:0\"\n[relay]\nendpoint = \"{relay}\"\npublic_endpoint = \"{way}\"\n"
    );
    fs::write(dir.path().join("space/config.toml"), config).unwrap();
    let log = dir.path().join("turns.log");
    let daemon = resident(dir.path(), &log);
    let session = busy(dir.path(), &project, "migrate the db", &log);
    Used {
        _daemon: daemon,
        dir,
        session,
        relay,
        seen,
    }
}

/// An address of this machine for something that a script starts there.
fn free() -> String {
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", free.local_addr().unwrap())
}

/// The package, and the browsers to try, which `SEI_WEB_DRIVERS` names by their WebDriver, such as
/// `chromedriver geckodriver`.
fn browsers() -> Option<(PathBuf, String)> {
    let app = std::env::var_os("SEI_WEB_SDK").map(PathBuf::from);
    let all = app.zip(std::env::var("SEI_WEB_DRIVERS").ok());
    if all.is_none() {
        eprintln!("skipped: SEI_WEB_SDK or SEI_WEB_DRIVERS is not set");
    }
    all
}

/// Run `script` as `name` next to the package that is installed in `app`, tell it what it `knows`,
/// and return what it printed.
pub(super) fn node(app: &Path, name: &str, script: &str, knows: &Value) -> Value {
    let file = app.join(name);
    fs::write(&file, script).unwrap();
    fs::write(app.join("browser.mjs"), include_str!("browser.mjs")).unwrap();
    let mut node = Command::new("timeout");
    node.args(["75", "node"]).arg(&file).arg(knows.to_string());
    let out = node.output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    serde_json::from_slice(&out.stdout).unwrap()
}

/// `SEI_WEB_SDK` is a folder where the npm package is installed; see `scripts/check-web.sh`.
#[test]
fn a_web_page_follows_a_session_over_a_network_that_fails_and_nothing_happens_twice() {
    let Some(app) = std::env::var_os("SEI_WEB_SDK").map(PathBuf::from) else {
        eprintln!("skipped: SEI_WEB_SDK is not set");
        return;
    };
    // The script sits there between the page and the relay, and can lose what is said.
    let way = free();
    let used = used(&way);
    let dir = used.dir.path();
    let links = [(); 2].map(|()| remote::invite(dir, &[]));
    let knows = json!({
        "session": used.session,
        "links": links,
        "address": remote::run(dir, &["space", "link"]).1,
        "relay": used.relay,
        "way": way,
        "relays": {
            "expired": relay(None, Some("expired")).0,
            "offline": relay(None, Some("space-offline")).0,
            "closed": relay(None, Some("month-used-up: open again on 2027-01-01")).0,
            "share": relay(None, Some("share-used-up: open again on 2027-01-01")).0,
            "empty": relay(None, None).0,
        },
    });
    let told = node(&app, "page.mjs", include_str!("page.mjs"), &knows);
    assert_eq!(waiting(dir, &used.session).len(), 1);
    assert_eq!(told["events"], json!(sdk::history(dir, &used.session)));

    // To pair, then with what a link gives, and then with its own.
    let (came, _) = its(&used, &told);
    assert!(came.starts_with(&["link", "link", "own"]), "{came:?}");
}

/// What the device that a script told of showed the relay each time it came, and how often it left.
fn its(used: &Used, told: &Value) -> (Vec<&'static str>, usize) {
    let device = data_encoding::BASE64.decode(told["device"].as_str().unwrap().as_bytes());
    let device: [u8; 32] = device.unwrap().try_into().unwrap();
    let (mut came, mut left) = (Vec::new(), 0);
    for seen in used.seen.lock().unwrap().iter() {
        match seen {
            Seen::Left(who) if *who == device => left += 1,
            Seen::Came(who, shown) if *who == device => came.push(match shown {
                Some(Verified::Provisional { .. }) => "link",
                Some(Verified::Device { .. }) => "own",
                _ => "nothing",
            }),
            _ => {}
        }
    }
    (came, left)
}

#[test]
fn tabs_of_one_browser_share_one_connection_and_the_relay_cannot_read_it() {
    let Some((app, drivers)) = browsers() else {
        return;
    };
    let way = free();
    let used = used(&way);
    for driver in drivers.split_whitespace() {
        let link = remote::invite(used.dir.path(), &[]);
        let knows = json!({
            "driver": driver,
            "link": link,
            "session": used.session,
            "relay": used.relay,
            "way": way,
        });
        let told = node(&app, "tabs.mjs", include_str!("tabs.mjs"), &knows);
        // To pair, for the two tabs, and for the tab that came when both were gone.
        let all = vec!["link", "own", "own"];
        wait_for("the browser left", || its(&used, &told).1 == all.len());
        assert_eq!(its(&used, &told).0, all, "{driver}");
    }
}

#[test]
fn a_browser_uses_the_page_of_its_own_machine_offline_and_other_websites_do_not() {
    let Some((app, drivers)) = browsers() else {
        return;
    };
    let page = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| fs::write(page.path().join(name), text).unwrap();
    write("index.html", "<script type=module src=/page.js></script>");
    write("page.js", include_str!("own-page.js"));
    let sdk = page.path().join("sdk");
    fs::create_dir(&sdk).unwrap();
    for file in fs::read_dir(app.join("node_modules/@sei_dev/sdk")).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), sdk.join(file.file_name())).unwrap();
    }
    let (dir, _repo, _project) = space();
    let tests = [("SEI_TEST_WEB_PAGE", page.path().to_str().unwrap())];
    let _daemon = web::start(dir.path(), &["--offline"], &tests);
    for driver in drivers.split_whitespace() {
        let web = web::Web::open(dir.path());
        let knows = json!({ "driver": driver, "link": web.link, "port": web.port });
        let told = node(&app, "own.mjs", include_str!("own.mjs"), &knows);
        // The next browser is another device.
        let device = told["device"].as_str().unwrap();
        assert_eq!(remote::run(dir.path(), &["device", "revoke", device]).0, 0);
    }
}
