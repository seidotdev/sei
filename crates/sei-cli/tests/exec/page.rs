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
    std::thread::spawn(|| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let _server = Server::spawn(all).await.unwrap();
            std::future::pending::<()>().await;
        });
    });
    (url, seen)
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
fn used(way: Option<&str>) -> Used {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let (relay, seen) = relay(way, None);
    let public = way.map_or(String::new(), |way| {
        format!("public_endpoint = \"{way}\"\n")
    });
    let config = format!("listen = \"127.0.0.1:0\"\n[relay]\nendpoint = \"{relay}\"\n{public}");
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

/// Run `script` as `name` next to the package that is installed in `app`, tell it what it `knows`,
/// and return what it printed.
fn node(app: &Path, name: &str, script: &str, knows: &Value) -> Value {
    let file = app.join(name);
    fs::write(&file, script).unwrap();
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
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let way = format!("http://{}", free.local_addr().unwrap());
    let used = used(Some(&way));
    drop(free);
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
            "empty": relay(None, None).0,
        },
    });
    let told = node(&app, "page.mjs", include_str!("page.mjs"), &knows);
    assert_eq!(waiting(dir, &used.session).len(), 1);
    assert_eq!(told["events"], json!(sdk::history(dir, &used.session)));

    // What only a link gives was gone before it came with its own.
    let its = its(&used, &told);
    let begins = ["came for now", "left", "came"];
    assert!(its.windows(3).any(|some| some == begins), "{its:?}");
}

/// When the device was at the relay that a script told of, which is never twice at once: the relay
/// would leave one of them without a word.
fn its(used: &Used, told: &Value) -> Vec<&'static str> {
    let device = data_encoding::BASE64.decode(told["device"].as_str().unwrap().as_bytes());
    let device: [u8; 32] = device.unwrap().try_into().unwrap();
    let its: Vec<_> = (used.seen.lock().unwrap().iter())
        .filter_map(|seen| match seen {
            Seen::Came(who, _) if *who != device => None,
            Seen::Came(_, Some(Verified::Provisional { .. })) => Some("came for now"),
            Seen::Came(_, Some(Verified::Device { .. })) => Some("came"),
            Seen::Came(..) => Some("came with nothing"),
            Seen::Left(who) => (*who == device).then_some("left"),
        })
        .collect();
    let mut there = 0;
    for one in &its {
        there += if *one == "left" { -1 } else { 1 };
        assert!(there <= 1, "{its:?}");
    }
    its
}

/// `SEI_WEB_DRIVERS` names the WebDriver of each browser to try, such as `chromedriver geckodriver`.
#[test]
fn tabs_of_one_browser_share_one_connection() {
    let app = std::env::var_os("SEI_WEB_SDK").map(PathBuf::from);
    let drivers = std::env::var("SEI_WEB_DRIVERS");
    let (Some(app), Ok(drivers)) = (app, drivers) else {
        eprintln!("skipped: SEI_WEB_SDK or SEI_WEB_DRIVERS is not set");
        return;
    };
    let used = used(None);
    for driver in drivers.split_whitespace() {
        let link = remote::invite(used.dir.path(), &[]);
        let knows = json!({ "driver": driver, "link": link, "relay": used.relay });
        let told = node(&app, "tabs.mjs", include_str!("tabs.mjs"), &knows);
        wait_for("the browser left the relay", || {
            its(&used, &told).last() == Some(&"left")
        });
        // The last is for the tab that came when the others were gone.
        let all = ["came for now", "left", "came", "left", "came", "left"];
        assert_eq!(its(&used, &told), all, "{driver}");
    }
}
