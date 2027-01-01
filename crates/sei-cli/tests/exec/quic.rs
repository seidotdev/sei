//! Devices that reach a Space over encrypted connections of its own, directly and through a relay
//! in this process that lets in whom a Space vouches for.
use super::page::{Seen, relay};
use super::remote::{configure, devices, run};
use super::transfer::{PASS, done, receive, secret, stop, used};
use super::*;
use sei_link::{
    frame,
    local::LinkError,
    notice,
    offer::Offer,
    peer::{Class, Connection, Peer, Protocol, Relay},
    rpc,
    spaces::{self, Known},
    streams,
};
use sei_relay_grant::{Verified, verify};
use sei_types::{envelope::Envelope, error::ErrorCode, schema::DeviceKind};
use serde_json::{Value, json};
use std::{
    net::{SocketAddr, UdpSocket},
    sync::Arc,
};
use tokio::time::{Instant as At, sleep, timeout};

pub(super) const SOON: Duration = Duration::from_secs(1);
pub(super) const LONG: Duration = Duration::from_secs(20);

fn now() -> u64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()
}

/// Ask the Space on its own machine.
pub(super) async fn here(dir: &Path, method: &str, params: Value) -> Result<Value, LinkError> {
    let home = dir.join("space");
    let link = sei_link::local::connect(&home, false, None).await?;
    link.expect("no daemon").call(method, params).await
}

pub(super) async fn invite(dir: &Path, params: Value) -> String {
    let made = here(dir, "device.pair_create", params).await.unwrap();
    made["link"].as_str().unwrap().to_owned()
}

/// A device with what it keeps of the Space. It has no socket of its own if it is `far`, so that
/// only a relay leads anywhere.
pub(super) struct Phone {
    pub(super) known: Known,
    pub(super) far: bool,
    pub(super) peer: Arc<Peer>,
}

impl Phone {
    /// Open the peer for what is known now. A grant is only read when it begins.
    pub(super) async fn open(known: &Known, far: bool) -> Arc<Peer> {
        let grant = known.relay_grant().map(str::to_owned);
        let relay = (known.paths.relay_url.clone()).map(|url| Relay::new(url, grant));
        let (key, _) = known.endpoint_keys().unwrap();
        let sockets: Option<&[SocketAddr]> = far.then_some(&[]);
        Arc::new(
            Peer::bind(&key, sockets, relay.as_ref(), false)
                .await
                .unwrap(),
        )
    }

    pub(super) async fn new(link: &str, far: bool) -> (Self, Offer) {
        let offer = Offer::parse(link).unwrap();
        let known = Known::new("work", &offer).unwrap();
        let peer = Self::open(&known, far).await;
        (Self { known, far, peer }, offer)
    }

    /// Whether the Space is somewhere else now.
    async fn learn(&mut self, is: &Value) -> bool {
        let (known, moved) = self.known.learned(is).unwrap();
        self.keep(known).await;
        moved
    }

    pub(super) async fn keep(&mut self, known: Known) {
        if known != self.known {
            self.peer.close().await;
            self.peer = Self::open(&known, self.far).await;
            self.known = known;
        }
    }

    pub(super) async fn dial(&self, protocol: Protocol) -> Result<Connection, LinkError> {
        let (_, host) = self.known.endpoint_keys().unwrap();
        let direct = match self.far {
            true => &[][..],
            false => &self.known.paths.addresses,
        };
        timeout(LONG, self.peer.dial(&host, direct, protocol))
            .await
            .expect("it goes on dialling")
    }

    pub(super) async fn ask_to_pair(
        &self,
        offer: &Offer,
        kind: DeviceKind,
    ) -> Result<Value, LinkError> {
        let over = self.dial(Protocol::Pair).await?;
        let mut stream = over.open(Class::Control).await?;
        let ask = offer.pair("phone", kind);
        frame::write_body(&mut stream, &serde_json::to_vec(&ask).unwrap()).await?;
        let answer = frame::read_body(&mut stream).await?.expect("no answer");
        let answer: Value = serde_json::from_slice(&answer).unwrap();
        over.close();
        match serde_json::from_value(answer["error"].clone()) {
            Ok(refused) => Err(LinkError::Refused(refused)),
            Err(_) => Ok(answer),
        }
    }

    /// Pair, and return its ID.
    pub(super) async fn pair(&mut self, offer: &Offer, kind: DeviceKind) -> String {
        let answer = self.ask_to_pair(offer, kind).await.unwrap();
        self.learn(&answer).await;
        answer["device_id"].as_str().unwrap().to_owned()
    }

    /// One that is paired already, and its ID.
    pub(super) async fn paired(dir: &Path, far: bool) -> (Self, String) {
        let (mut phone, offer) = Self::new(&invite(dir, json!({})).await, far).await;
        let id = phone.pair(&offer, DeviceKind::Ios).await;
        (phone, id)
    }

    /// Connect, and learn what the Space says of itself.
    pub(super) async fn come(&mut self) -> Result<Connection, LinkError> {
        let is = self.greeting().await?;
        if self.learn(&is).await {
            let is = self.greeting().await?;
            self.learn(&is).await;
        }
        self.dial(Protocol::Client).await
    }

    async fn greeting(&self) -> Result<Value, LinkError> {
        let over = self.dial(Protocol::Client).await?;
        let greeting = call(&over, "", json!({})).await;
        over.close();
        greeting
    }
}

/// One request on a stream of its own. Without a method, it is what the Space says of itself.
pub(super) async fn call(
    over: &Connection,
    method: &str,
    params: Value,
) -> Result<Value, LinkError> {
    match (ask(over, method, params).await, over.is_closed()) {
        // The connection knows why, and the stream does not.
        (Err(LinkError::Io(_)), true) => Err(over.closed().await),
        (said, _) => said,
    }
}

async fn ask(over: &Connection, method: &str, params: Value) -> Result<Value, LinkError> {
    let mut stream = over.open(Class::Control).await?;
    let mut said = Value::Null;
    let hello = ("session.hello", rpc::hello("test", "0"));
    let asked = Some((method, params)).filter(|(method, _)| !method.is_empty());
    for (method, params) in [hello].into_iter().chain(asked) {
        let ask = rpc::request("1".into(), method, params, None);
        frame::write(&mut stream, &ask).await?;
        loop {
            match frame::read(&mut stream).await? {
                Some(Envelope::Response { reply, .. }) => {
                    let reply = serde_json::to_value(reply).unwrap();
                    if reply["ok"] != true {
                        let why = serde_json::from_value(reply["error"].clone());
                        return Err(LinkError::Refused(why.unwrap()));
                    }
                    said = reply["result"].clone();
                    break;
                }
                Some(_) => {}
                None => return Err(over.closed().await),
            }
        }
    }
    Ok(said)
}

#[track_caller]
pub(super) fn code<T>(result: Result<T, LinkError>) -> ErrorCode {
    match result {
        Err(LinkError::Refused(e)) => e.code,
        Err(e) => panic!("not refused: {e}"),
        Ok(_) => panic!("it worked"),
    }
}

pub(super) async fn ended(over: &Connection) -> LinkError {
    timeout(SOON, over.closed()).await.expect("it goes on")
}

pub(super) fn is_free(at: SocketAddr) -> bool {
    UdpSocket::bind(at).is_ok()
}

pub(super) async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let start = At::now();
    while !done().await {
        assert!(start.elapsed() < LONG, "{what} did not happen");
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_port_is_open_and_links_lead_there_only_while_somebody_may_come() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let at = UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    // What an earlier version was told about its relay stops nothing, and nobody edits it.
    let config = format!(
        "listen = \"{at}\"\nhost_names = [\"mac\"]\nweb_origins = [\"*\"]\n\
         [relay]\nendpoint = \"wss://relay.example\"\n"
    );
    fs::write(dir.join("space/config.toml"), &config).unwrap();
    let _daemon = resident(dir, &dir.join("turns.log"));
    sleep(Duration::from_millis(300)).await;
    assert!(is_free(at), "it is open for nobody");
    let link = invite(dir, json!({})).await;
    assert!(!is_free(at));
    let (mut phone, offer) = Phone::new(&link, false).await;
    // Its Owner never signed in anywhere, so no relay is ever named.
    assert_eq!(offer.paths.addresses, [at]);
    assert_eq!((&offer.paths.relay_url, &offer.grant), (&None, &None));
    let id = phone.pair(&offer, DeviceKind::Ios).await;
    assert_eq!(phone.known.paths.relay_url, None);
    let over = phone.come().await.unwrap();
    let list = call(&over, "device.list", json!({})).await.unwrap();
    assert_eq!(list["devices"][0]["way"], "lan");
    assert_eq!(list["devices"][0]["needs_pairing"], false);
    over.close();
    until("the way to be forgotten", async || {
        devices(dir)[0]["way"].is_null()
    })
    .await;

    here(dir, "device.revoke", json!({ "device_id": id }))
        .await
        .unwrap();
    until("the port to close", async || is_free(at)).await;
    assert_eq!(
        fs::read_to_string(dir.join("space/config.toml")).unwrap(),
        config
    );
    let log = fs::read_to_string(dir.join("space/daemon.log")).unwrap();
    let told = log.lines().filter(|line| line.contains("are ignored"));
    let told: Vec<_> = told.collect();
    assert_eq!(told.len(), 1, "{log}");
    for name in ["host_names", "web_origins", "[relay]"] {
        assert!(told[0].contains(name), "{told:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_whose_port_is_taken_says_so_and_goes_on() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let taken = UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = taken.local_addr().unwrap();
    fs::write(
        dir.join("space/config.toml"),
        format!("listen = \"{at}\"\n"),
    )
    .unwrap();
    let _daemon = resident(dir, &dir.join("turns.log"));
    // Nobody could use an invitation now.
    let refused = here(dir, "device.pair_create", json!({})).await;
    let Err(LinkError::Refused(refused)) = refused else {
        panic!("somebody was invited");
    };
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(refused.message.contains(&at.to_string()), "{refused:?}");
    let other_way = json!({ "url": relay(None, None).0 });
    here(dir, "space.set_relay", other_way).await.unwrap();
    let made = here(dir, "device.pair_create", json!({})).await.unwrap();
    let why = made["direct_error"].as_str().unwrap();
    assert!(why.contains(&at.to_string()), "{why}");
    assert_eq!(made["paths"]["addresses"], json!([]));
    assert_eq!(run(dir, &["agents"]).0, 0);
    drop(taken);
    until("the port to be used", async || {
        let made = here(dir, "space.address", json!({})).await.unwrap();
        made["paths"]["addresses"] == json!([at])
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invitation_lets_one_device_in_and_ends_after_five_wrong_tokens() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    configure(dir, None);
    let _daemon = resident(dir, &dir.join("turns.log"));
    let link = invite(dir, json!({})).await;
    let (first, offer) = Phone::new(&link, false).await;
    let (second, _) = Phone::new(&link, false).await;
    let (ios, unknown) = (
        DeviceKind::Ios,
        Offer {
            offer: "0".repeat(64),
            ..offer.clone()
        },
    );
    let wrong = Offer {
        token: "0".repeat(64),
        ..offer.clone()
    };
    let try_all = async |offers: &[(&Offer, DeviceKind)]| {
        for (offer, kind) in offers {
            let refused = first.ask_to_pair(offer, *kind).await;
            assert_eq!(code(refused), ErrorCode::Unauthorized);
        }
    };
    // Nobody else's invitation is hurt, and a Worker is told that it is wrong here.
    try_all(&[(&unknown, ios); 6]).await;
    try_all(&[(&offer, DeviceKind::Worker); 6]).await;
    try_all(&[(&wrong, ios); 4]).await;
    // Room is only made for what a request can need.
    let over = first.dial(Protocol::Pair).await.unwrap();
    let mut stream = over.open(Class::Control).await.unwrap();
    let huge = 1_u32 << 30;
    tokio::io::AsyncWriteExt::write_u32(&mut stream, huge)
        .await
        .unwrap();
    let said = timeout(SOON, frame::read_body(&mut stream)).await.unwrap();
    let said: Value = serde_json::from_slice(&said.unwrap().unwrap()).unwrap();
    assert_eq!(said["error"]["code"], "INVALID_PARAMS");
    over.close();
    // Nothing but pairing goes on with a key that nobody knows.
    let stranger = first.dial(Protocol::Client).await.unwrap();
    assert!(
        matches!(ended(&stranger).await, LinkError::Refused(e) if e.code == ErrorCode::Unauthorized)
    );
    // Both have the right token, and one of them gets in.
    let (one, two) = tokio::join!(
        first.ask_to_pair(&offer, ios),
        second.ask_to_pair(&offer, ios)
    );
    let (in_, out, winner) = match one {
        Ok(one) => (one, two, &first),
        Err(_) => (two.unwrap(), one, &second),
    };
    assert_eq!(code(out), ErrorCode::Unauthorized);
    assert_eq!(devices(dir).len(), 1);
    // It asks again when it did not hear the answer.
    let again = winner.ask_to_pair(&offer, ios).await.unwrap();
    assert_eq!(again["device_id"], in_["device_id"]);
    assert_eq!(devices(dir).len(), 1);

    let (third, offer) = Phone::new(&invite(dir, json!({})).await, false).await;
    let wrong = Offer {
        token: "0".repeat(64),
        ..offer.clone()
    };
    for offer in [&wrong, &wrong, &wrong, &wrong, &wrong, &offer] {
        let refused = third.ask_to_pair(offer, ios).await;
        assert_eq!(code(refused), ErrorCode::Unauthorized);
    }
    // One for a Worker is for nothing else.
    let link = invite(dir, json!({ "worker": true })).await;
    let (phone, offer) = Phone::new(&link, false).await;
    let refused = phone.ask_to_pair(&offer, ios).await;
    assert_eq!(code(refused), ErrorCode::Unauthorized);
    assert_eq!(devices(dir).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn those_that_hold_all_places_keep_nobody_out() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    configure(dir, None);
    let _daemon = resident(dir, &dir.join("turns.log"));
    let (mut paired, _) = Phone::paired(dir, false).await;
    let (phone, offer) = Phone::new(&invite(dir, json!({})).await, false).await;
    let (stranger, _) = Phone::new(&invite(dir, json!({})).await, false).await;
    let mut waiting = Vec::new();
    for _ in 0..256 {
        waiting.push(stranger.dial(Protocol::Pair).await.unwrap());
    }
    paired.come().await.unwrap();
    assert!(!waiting.iter().any(Connection::is_closed));
    phone.ask_to_pair(&offer, DeviceKind::Ios).await.unwrap();
    // The one that was there for longest made room.
    ended(&waiting[0]).await;
    assert!(!waiting[255].is_closed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_device_is_out_within_a_second_and_the_others_stay() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(dir, None);
    let log = dir.join("turns.log");
    let _daemon = resident(dir, &log);
    let session = busy(dir, &project, "fake:hang first", &log);
    let (mut lost, lost_id) = Phone::paired(dir, false).await;
    let (mut kept, _) = Phone::paired(dir, false).await;
    let (one, two) = (lost.come().await.unwrap(), kept.come().await.unwrap());
    let watch = async |over: &Connection| {
        let params = json!({ "target": session, "follow": true });
        call(over, "session.attach", params).await
    };
    let revoke = async {
        sleep(Duration::from_millis(500)).await;
        let params = json!({ "device_id": lost_id });
        here(dir, "device.revoke", params).await.unwrap();
        At::now()
    };
    let both = async { tokio::join!(watch(&one), revoke) };
    let (watched, revoked) = timeout(LONG, both).await.expect("it goes on watching");
    assert!(revoked.elapsed() < SOON, "it went on watching");
    assert_eq!(code(watched), ErrorCode::DeviceRevoked);
    assert_eq!(
        code(Err::<(), _>(ended(&one).await)),
        ErrorCode::DeviceRevoked
    );
    let again = lost.dial(Protocol::Client).await;
    let again = match again {
        Ok(over) => ended(&over).await,
        Err(e) => e,
    };
    assert_eq!(code(Err::<(), _>(again)), ErrorCode::DeviceRevoked);
    // Nor is it paired once more under that key.
    let (_, offer) = Phone::new(&invite(dir, json!({})).await, false).await;
    assert!(lost.ask_to_pair(&offer, DeviceKind::Ios).await.is_err());
    call(&two, "session.list", json!({})).await.unwrap();

    // Also in the middle of a handshake.
    for wait in [0, 1, 2, 4, 8] {
        let (late, id) = Phone::paired(dir, false).await;
        let revoke = async {
            sleep(Duration::from_millis(wait)).await;
            here(dir, "device.revoke", json!({ "device_id": id }))
                .await
                .unwrap();
        };
        let (made, ()) = tokio::join!(late.dial(Protocol::Client), revoke);
        if let Ok(made) = made {
            ended(&made).await;
        }
    }
    assert!(!two.is_closed());
    // The daemon stops although somebody watches.
    let watching = tokio::spawn(async move {
        let params = json!({ "target": session, "follow": true });
        let _ = call(&two, "session.attach", params).await;
        two
    });
    sleep(Duration::from_millis(300)).await;
    let start = At::now();
    let stopped = run(dir, &["daemon", "stop"]);
    assert_eq!(stopped.0, 0, "{}", stopped.2);
    until("the daemon to stop", async || daemon_gone(dir)).await;
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(timeout(LONG, watching).await.unwrap().unwrap().is_closed());
}

fn grant(known: &Known) -> Verified {
    let (key, _) = known.endpoint_keys().unwrap();
    let own = sei_relay_grant::SigningKey::from_bytes(&key).verifying_key();
    let shown = known.relay_grant().expect("no grant");
    verify(shown, own.as_bytes(), now(), &[]).unwrap()
}

/// Follow the link that the Space in `dir` gives for its present address.
pub(super) async fn follow_link(phone: &mut Phone, dir: &Path) {
    let made = here(dir, "space.address", json!({})).await.unwrap();
    let link = made["link"].as_str().unwrap();
    let notice: notice::Notice = notice::decode(notice::LINK, link).unwrap();
    let known = phone.known.follow(&notice).unwrap();
    assert_eq!(notice.grant.is_some(), known.paths.relay_url.is_some());
    phone.keep(known).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_come_through_the_relay_that_the_space_names_and_follow_it_to_another() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let (first, seen) = relay(None, None);
    let (second, seen_later) = relay(None, None);
    configure(dir, Some(&first));
    let _daemon = resident(dir, &dir.join("turns.log"));
    let (mut far, offer) = Phone::new(&invite(dir, json!({})).await, true).await;
    let (_, space) = far.known.endpoint_keys().unwrap();
    assert_eq!(offer.paths.relay_url.as_deref(), Some(&*first));
    assert!(matches!(grant(&far.known), Verified::Provisional { space: of, .. } if of == space));
    far.pair(&offer, DeviceKind::Ios).await;
    assert_eq!(grant(&far.known), Verified::Device { space });
    let (mut near, _) = Phone::paired(dir, false).await;
    let (over, near_over) = (far.come().await.unwrap(), near.come().await.unwrap());
    let list = call(&over, "device.list", json!({})).await.unwrap();
    assert_eq!(list["devices"][0]["way"], "relay");
    {
        let seen = seen.lock().unwrap();
        let of = |who| {
            seen.iter().filter_map(move |event| match event {
                Seen::Came(key, shown) if *key == who => Some(*shown),
                _ => None,
            })
        };
        assert!(of(space).all(|shown| shown.is_none()));
        let (key, _) = far.known.endpoint_keys().unwrap();
        let key = *sei_relay_grant::SigningKey::from_bytes(&key)
            .verifying_key()
            .as_bytes();
        let shown: Vec<_> = of(key).flatten().collect();
        assert!(matches!(shown[0], Verified::Provisional { .. }));
        assert_eq!(shown.last(), Some(&Verified::Device { space }));
    }

    // One that does not answer leads nobody away.
    let nowhere = json!({ "url": "http://127.0.0.1:1" });
    let refused = here(dir, "space.set_relay", nowhere).await;
    assert_eq!(code(refused), ErrorCode::HostUnreachable);
    assert!(!over.is_closed() && !near_over.is_closed());
    let set = here(dir, "space.set_relay", json!({ "url": second })).await;
    assert_eq!(set.unwrap()["relay"], *second);
    // Both hear that they should come again. The Space still answers at the first one, and says there
    // where it is now.
    for over in [&over, &near_over] {
        assert!(!matches!(ended(over).await, LinkError::Refused(_)));
    }
    for phone in [&mut near, &mut far] {
        phone.come().await.unwrap();
        assert_eq!(phone.known.paths.relay_url.as_deref(), Some(&*second));
    }
    let over = far.come().await.unwrap();
    assert_eq!(grant(&far.known), Verified::Device { space });
    assert_eq!(devices(dir).len(), 2);
    let came = |event: &&Seen| matches!(event, Seen::Came(..));
    assert!(seen_later.lock().unwrap().iter().filter(came).count() > 1);

    // Offline it leaves the relay, and goes on where `listen` says.
    let (code, _, said) = run(dir, &["daemon", "start", "--offline"]);
    assert_eq!(code, 0, "{said}");
    timeout(Duration::from_secs(5), over.closed())
        .await
        .unwrap();
    assert!(far.dial(Protocol::Client).await.is_err());
    until("the Space to be open again", async || {
        near.come().await.is_ok()
    })
    .await;
    assert_eq!(near.known.paths.relay_url, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_that_was_kept_does_not_lead_a_device_back() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let (first, second) = (relay(None, None).0, relay(None, None).0);
    configure(dir, Some(&first));
    let _daemon = resident(dir, &dir.join("turns.log"));
    let (mut phone, _) = Phone::paired(dir, false).await;
    let link = async || {
        let made = here(dir, "space.address", json!({})).await.unwrap();
        notice::decode::<notice::Notice>(notice::LINK, made["link"].as_str().unwrap()).unwrap()
    };
    let to = async |url: &str| {
        let set = here(dir, "space.set_relay", json!({ "url": url })).await;
        assert_eq!(set.unwrap()["relay"], *url);
    };
    let at_first = link().await;
    to(&second).await;
    let at_second = link().await;
    phone.come().await.unwrap();
    assert_eq!(phone.known.paths.relay_url.as_deref(), Some(&*second));
    assert!(phone.known.follow(&at_first).is_err());

    // Back at the first one, which the device heard of before.
    to(&first).await;
    phone.come().await.unwrap();
    assert!(phone.known.follow(&at_second).is_err());
    // It learns nothing new by coming again, so there is nothing to write down.
    let known = phone.known.clone();
    phone.come().await.unwrap();
    assert!(phone.known == known);

    // While it is away, a link still leads it on.
    to(&second).await;
    follow_link(&mut phone, dir).await;
    assert_eq!(phone.known.paths.relay_url.as_deref(), Some(&*second));
}

/// A daemon whose clock was a year ahead left the time of an address behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn addresses_stay_in_order_after_the_clock_was_put_back() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let (first, second) = (relay(None, None).0, relay(None, None).0);
    configure(dir, Some(&first));
    let ahead = (now() + 365 * 24 * 60 * 60) * 1000;
    sei_link::identity::write_private(&dir.join("space/addressed-at"), &ahead, false).unwrap();
    let log = dir.join("turns.log");
    let daemon = resident(dir, &log);
    let (mut phone, _) = Phone::paired(dir, false).await;
    let link = async || {
        let made = here(dir, "space.address", json!({})).await.unwrap();
        notice::decode::<notice::Notice>(notice::LINK, made["link"].as_str().unwrap()).unwrap()
    };
    let old = link().await;
    phone.come().await.unwrap();
    let away = phone.known.clone();
    drop(daemon);

    let _daemon = resident(dir, &log);
    let set = here(dir, "space.set_relay", json!({ "url": second })).await;
    assert_eq!(set.unwrap()["relay"], *second);
    let new = link().await;
    // One that heard nothing since then takes the new link at once.
    let led = away.follow(&new).unwrap();
    assert_eq!(led.paths.relay_url.as_deref(), Some(&*second));
    // One that heard of the new address is not led back.
    phone.known = led;
    phone.come().await.unwrap();
    assert_eq!(phone.known.paths.relay_url.as_deref(), Some(&*second));
    assert!(phone.known.follow(&old).is_err());
    assert!(json!(phone.known)["addressed_at"].as_u64() > Some(ahead));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_new_address_is_given_out_while_its_time_cannot_be_written_down() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let log = dir.join("turns.log");
    let (first, second) = (relay(None, None).0, relay(None, None).0);
    configure(dir, Some(&first));
    let daemon = resident(dir, &log);
    let (mut phone, _) = Phone::paired(dir, false).await;
    let over = phone.come().await.unwrap();
    let link = async || {
        let made = here(dir, "space.address", json!({})).await?;
        let link = made["link"].as_str().unwrap();
        Ok::<_, LinkError>(notice::decode::<notice::Notice>(notice::LINK, link).unwrap())
    };
    let old = link().await.unwrap();
    let file = dir.join("space/addressed-at");
    let last = std::fs::read(&file).unwrap();
    let relay_of = |phone: &Phone| phone.known.paths.relay_url.clone().unwrap();

    std::fs::remove_file(&file).unwrap();
    // Nothing can be put in its place.
    std::fs::create_dir_all(file.join("full")).unwrap();
    let set = here(dir, "space.set_relay", json!({ "url": second })).await;
    assert!(set.is_err());
    // So nobody has to look for it anywhere else.
    assert!(call(&over, "device.list", json!({})).await.is_ok());

    // It is somewhere else all the same.
    drop(daemon);
    let config = dir.join("space/config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace(&first, &second)).unwrap();
    let _daemon = resident(dir, &log);
    for _ in 0..2 {
        assert!(link().await.is_err());
        assert!(here(dir, "device.pair_create", json!({})).await.is_err());
        // It gets in, and is not told what an old link would undo.
        let over = phone.come().await.unwrap();
        assert!(call(&over, "device.list", json!({})).await.is_ok());
        assert_eq!(relay_of(&phone), first);
        // Then for another reason: no time is after this one.
        let _ = std::fs::remove_dir_all(&file);
        sei_link::identity::write_private(&file, &i64::MAX, true).unwrap();
    }

    std::fs::write(&file, last).unwrap();
    phone.come().await.unwrap();
    assert_eq!(relay_of(&phone), second);
    assert!(phone.known.follow(&old).is_err());
    assert!(phone.known.follow(&link().await.unwrap()).is_ok());
}

/// Whoever knows only the relay before hears of the new one, or it is not used at all: that its time
/// was written down must be enough, whatever happens to the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_is_told_with_the_time_that_was_written_down_for_it() {
    for paired in [true, false] {
        let (dir, _repo, _project) = space();
        let dir = dir.path();
        let (first, second) = (relay(None, None).0, relay(None, None).0);
        configure(dir, Some(&first));
        let _daemon = resident(dir, &dir.join("turns.log"));
        let before = match paired {
            true => Some(Phone::paired(dir, true).await.0),
            false => None,
        };
        // There is one more time, and none after it.
        let file = dir.join("space/addressed-at");
        sei_link::identity::write_private(&file, &(i64::MAX - 1), true).unwrap();
        let set = here(dir, "space.set_relay", json!({ "url": second })).await;
        assert_eq!(set.unwrap()["relay"], *second);
        let mut phone = match before {
            Some(phone) => phone,
            // Only now does the Space open a port, so it has other addresses than it had then.
            None => Phone::paired(dir, true).await.0,
        };
        phone.come().await.unwrap();
        assert_eq!(phone.known.paths.relay_url.as_deref(), Some(&*second));
        assert_eq!(json!(phone.known)["addressed_at"], i64::MAX);

        // There is no time for another one, so this one stays.
        let set = here(dir, "space.set_relay", json!({ "url": first })).await;
        assert!(set.is_err());
        phone.come().await.unwrap();
        assert_eq!(phone.known.paths.relay_url.as_deref(), Some(&*second));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_keeps_a_link_that_came_while_the_space_was_greeting_it() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    let (first, second) = (relay(None, None).0, relay(None, None).0);
    configure(dir, Some(&first));
    let _daemon = resident(dir, &dir.join("turns.log"));
    let machine = tempfile::tempdir().unwrap();
    let machine = machine.path();
    let offer = Offer::parse(&invite(dir, json!({ "worker": true })).await).unwrap();
    spaces::pair(machine, &offer, "work", "box", DeviceKind::Worker)
        .await
        .unwrap();
    let (over, before) = spaces::work(machine, "work", &mut None).await.unwrap();
    let (_opener, mut asked) = streams::of(over);
    let mut look = timeout(LONG, asked.recv()).await.unwrap().unwrap();
    let look: Value = streams::hear(&mut look).await.unwrap();
    assert_eq!(look["space"]["paths"]["relay_url"], *first);

    let set = here(dir, "space.set_relay", json!({ "url": second })).await;
    assert_eq!(set.unwrap()["relay"], *second);
    let made = here(dir, "space.address", json!({})).await.unwrap();
    let link = notice::decode(notice::LINK, made["link"].as_str().unwrap()).unwrap();
    spaces::follow(machine, &link).unwrap();
    spaces::learn(machine, &before, &look["space"]).unwrap();
    let kept = spaces::list(machine).unwrap().remove(0);
    assert_eq!(kept.paths.relay_url.as_deref(), Some(&*second));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_from_before_the_upgrade_goes_on_as_itself() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    configure(dir, None);
    let log = dir.join("turns.log");
    let daemon = resident(dir, &log);
    // It may invite others, and still replace none.
    let link = invite(dir, json!({ "allow": ["all"] })).await;
    let (mut old, offer) = Phone::new(&link, false).await;
    let id = old.pair(&offer, DeviceKind::Ios).await;
    let before = devices(dir).remove(0);
    drop(daemon);
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    db.execute(
        "UPDATE paired_devices SET endpoint_id='x25519:'||endpoint_id",
        [],
    )
    .unwrap();
    drop(db);
    let _daemon = resident(dir, &log);
    assert_eq!(devices(dir)[0]["needs_pairing"], true);
    assert!(run(dir, &["device", "list"]).1.contains("paired again"));
    // It cannot come any more, so nothing is open for it.
    assert_eq!(daemon_status(dir)["remote"], false);

    let replace = async |more: Value| {
        let mut params = json!({ "replace": id });
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        here(dir, "device.pair_create", params).await
    };
    for more in [json!({ "allow": ["all"] }), json!({ "worker": true })] {
        assert_eq!(code(replace(more).await), ErrorCode::InvalidParams);
    }
    let made = replace(json!({})).await.unwrap();
    let (mut new, offer) = Phone::new(made["link"].as_str().unwrap(), false).await;
    let refused = new.ask_to_pair(&offer, DeviceKind::Android).await;
    assert_eq!(code(refused), ErrorCode::Unauthorized);
    assert_eq!(new.pair(&offer, DeviceKind::Ios).await, id);
    let after = devices(dir);
    assert_eq!(after.len(), 1);
    for same in ["id", "label", "scopes_json", "created_at"] {
        assert_eq!(after[0][same], before[same]);
    }
    assert_eq!(after[0]["needs_pairing"], false);
    let over = new.come().await.unwrap();
    let from_afar = call(&over, "device.pair_create", json!({ "replace": id })).await;
    assert_eq!(code(from_afar), ErrorCode::ScopeForbidden);
    assert_eq!(code(replace(json!({})).await), ErrorCode::Conflict);
    let stranger = old.dial(Protocol::Client).await.unwrap();
    assert!(matches!(ended(&stranger).await, LinkError::Refused(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_is_asked_for_work_and_asks_for_nothing_itself() {
    let (dir, _repo, _project) = space();
    let dir = dir.path();
    configure(dir, Some(&relay(None, None).0));
    let _daemon = resident(dir, &dir.join("turns.log"));
    let link = invite(dir, json!({ "worker": true, "label": "box" })).await;
    let (mut machine, offer) = Phone::new(&link, false).await;
    machine.pair(&offer, DeviceKind::Worker).await;
    let (phone, _) = Phone::paired(dir, false).await;
    for (who, wrong) in [(&machine, Protocol::Client), (&phone, Protocol::Worker)] {
        let refused = match who.dial(wrong).await {
            Ok(over) => ended(&over).await,
            Err(e) => e,
        };
        assert_eq!(code(Err::<(), _>(refused)), ErrorCode::ScopeForbidden);
    }
    let over = machine.dial(Protocol::Worker).await.unwrap();
    let (opener, mut asked) = streams::of(over);
    let mut first = timeout(LONG, asked.recv()).await.unwrap().unwrap();
    let said: Value = streams::hear(&mut first).await.unwrap();
    assert_eq!(said["op"], "look");
    // That is what the Space says of itself, so a Worker learns it like a device.
    machine.learn(&said["space"]).await;
    let list = json!({ "op": "agent.list" });
    let mut own = opener.open(&list, Class::Control).await.unwrap();
    let nothing = timeout(LONG, streams::hear::<Value>(&mut own)).await;
    assert!(nothing.unwrap().is_err());

    // What it has passed on may hang for ever, and still holds up nothing once it is gone.
    let hangs = dir.join("space/proxy.sock");
    let _ = fs::remove_file(&hangs);
    let hangs = tokio::net::UnixListener::bind(&hangs).unwrap();
    let proxy = json!({ "op": "proxy" });
    let mut asks = opener.open(&proxy, Class::Terminal).await.unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut asks, b"GET /llm HTTP/1.1\r\n")
        .await
        .unwrap();
    tokio::io::AsyncWriteExt::shutdown(&mut asks).await.unwrap();
    let _hangs = timeout(LONG, hangs.accept()).await.unwrap().unwrap();
    let url = relay(None, None).0;
    (here(dir, "space.set_relay", json!({ "url": url })).await).unwrap();
    until("the relay to be used", async || {
        super::relay::status(dir).await["state"] == "connected"
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_follow_a_move_and_a_recovery_lets_none_of_them_in() {
    let (from, _project, _session) = used();
    let from = from.path();
    let (relay, _) = relay(None, None);
    configure(from, Some(&relay));
    let _from = Resident(from.to_owned());
    let start = |dir: &Path| done(run(dir, &["daemon", "start"]));
    start(from);
    let (mut near, _) = Phone::paired(from, false).await;
    let (mut away, _) = Phone::paired(from, true).await;
    for phone in [&mut near, &mut away] {
        phone.come().await.unwrap().close();
    }
    let (_, space) = near.known.endpoint_keys().unwrap();
    stop(from);

    // Where it will answer is asked before the Space gets there.
    let to = tempfile::tempdir().unwrap();
    let to = to.path();
    use std::os::unix::fs::DirBuilderExt;
    let mut private = fs::DirBuilder::new();
    private.mode(0o700).create(to.join("space")).unwrap();
    configure(to, Some(&relay));
    let request = done(run(to, &["space", "receive"]));
    let file = from.join("space.package");
    let file = file.to_str().unwrap();
    let send = ["space", "export", file, "--move-to", &request];
    done(secret(from, &send, PASS));
    let receipt = done(secret(to, &["space", "import", file], PASS));
    done(run(from, &["space", "complete", &receipt]));
    let _to = Resident(to.to_owned());
    start(to);
    start(from);

    // The old machine sends one on, and the other gets the link.
    near.come().await.unwrap();
    follow_link(&mut away, to).await;
    assert!(matches!(grant(&away.known), Verified::Provisional { .. }));
    away.come().await.unwrap();
    for phone in [&near, &away] {
        let (_, now) = phone.known.endpoint_keys().unwrap();
        assert_ne!(now, space);
        assert_eq!(grant(&phone.known), Verified::Device { space: now });
    }
    assert_eq!(devices(to).len(), 2);

    // A copy is another Space, with keys of its own.
    let (copy, request) = receive();
    stop(to);
    let file = to.join("copy.package");
    let file = file.to_str().unwrap();
    done(secret(
        to,
        &["space", "export", file, "--clone-to", &request],
        PASS,
    ));
    done(secret(copy.path(), &["space", "import", file], PASS));
    let keys = |dir: &Path| {
        sei_link::identity::Host::open(&dir.join("space"))
            .unwrap()
            .keys()
    };
    assert_ne!(keys(copy.path()), keys(to));

    let recovery = done(run(to, &["space", "recovery-code"]));
    stop(to);
    let before = keys(to);
    let certificate = to.join("space/relay-certificate.json");
    sei_link::identity::write_private(&certificate, &"of the lost keys", false).unwrap();
    done(secret(
        to,
        &["space", "recover", "--old-host-is-off"],
        &recovery,
    ));
    assert!(!certificate.exists());
    start(to);
    let (mut new, _) = Phone::paired(to, false).await;
    assert_ne!(keys(to).endpoint, before.endpoint);
    new.come().await.unwrap();
    assert!(near.dial(Protocol::Client).await.is_err());
}
