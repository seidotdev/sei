/*
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * "License"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 *
 * Source: https://github.com/apache/maka/blob/aefb39758f375844f7e1596a45becc546d7fd380/platform/remote-transport/tests/quic_transport_behaviors.rs
 * Modified by Sei.
 */

//! A Space and its devices on real sockets, with a relay in this process.
use iroh_relay::server::{
    Access, AccessControl, CertConfig, ClientRequest, RelayConfig, RelayUrls, Server, ServerConfig,
    TlsConfig,
};
use sei_crypto::PublicKey;
use sei_link::{
    frame,
    host::{self, Answer, Host, Limits},
    identity,
    local::{self, LinkError},
    peer::{Class, Connection, Peer, Protocol, Relay, RelayState, Stream, Way},
    rpc, spaces,
};
use sei_types::{
    envelope::Envelope,
    error::{ErrorCode, SeiError},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, hash_map::Entry},
    net::{Ipv4Addr, SocketAddr},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Notify, watch},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

const SOON: Duration = Duration::from_secs(1);
const LONG: Duration = Duration::from_secs(20);
const GRANT: &str = "granted";
const TOKEN: &[u8; 5] = b"token";
/// No socket at all, so that only the relay is left.
const NONE: Option<&[SocketAddr]> = Some(&[]);

fn key() -> [u8; 32] {
    sei_crypto::random().unwrap()
}

fn here() -> Vec<SocketAddr> {
    vec!["127.0.0.1:0".parse().unwrap()]
}

/// Lets in whoever shows the grant, and with `open` everybody.
#[derive(Debug)]
struct Door {
    open: bool,
}

impl AccessControl for Door {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        match self.open || request.auth_token().as_deref() == Some(GRANT) {
            true => Access::Allow,
            false => Access::Deny {
                reason: Some("no\x1b[31m such grant".into()),
            },
        }
    }
}

/// A relay that knows itself by both names of this machine, and one of them.
async fn relay(open: bool) -> (Server, Relay) {
    relay_at(std::net::TcpListener::bind("127.0.0.1:0").unwrap(), open).await
}

async fn relay_at(listener: std::net::TcpListener, open: bool) -> (Server, Relay) {
    relay_with(listener, Door { open }).await
}

async fn relay_with(
    listener: std::net::TcpListener,
    access: impl AccessControl,
) -> (Server, Relay) {
    let port = listener.local_addr().unwrap().port();
    relay_as(listener, access, port).await
}

/// One that everybody comes to by another port than its own.
async fn relay_as(
    listener: std::net::TcpListener,
    access: impl AccessControl,
    port: u16,
) -> (Server, Relay) {
    let names = ["127.0.0.1", "localhost"].map(|name| format!("http://{name}:{port}"));
    let mut config = RelayConfig::from_http_listener(listener).unwrap();
    config.access = Arc::new(access);
    config.relay_urls =
        Some(RelayUrls::new(names.clone().map(|url| url.parse().unwrap())).unwrap());
    let mut all = ServerConfig::default();
    all.relay = Some(config);
    let server = Server::spawn(all).await.unwrap();
    let [url, _] = names;
    (server, Relay::new(url, Some(GRANT.into())))
}

/// Stops the first answer about a device on its way: it says when it was found, and when to go on.
#[derive(Default)]
struct Held {
    found: Notify,
    go: Notify,
}

#[derive(Default)]
struct Space {
    /// What each device may do, or `None` once it is revoked.
    devices: Mutex<HashMap<PublicKey, Option<u8>>>,
    held: Mutex<Option<Arc<Held>>>,
    changed: watch::Sender<()>,
    closing: watch::Sender<bool>,
    asked: AtomicUsize,
    streams: AtomicUsize,
}

impl Space {
    fn set(&self, device: PublicKey, to: Option<u8>) {
        self.devices.lock().unwrap().insert(device, to);
        self.changed.send_replace(());
    }
}

fn revoked() -> SeiError {
    let (code, message) = (ErrorCode::DeviceRevoked, "this device was revoked".into());
    SeiError {
        code,
        message,
        retryable: false,
        details: None,
    }
}

impl Host for Space {
    type Access = u8;

    async fn access(&self, who: &Connection) -> Answer<u8> {
        self.asked.fetch_add(1, Relaxed);
        let answer = match self.devices.lock().unwrap().get(&who.peer()) {
            Some(Some(access)) => Answer::Paired(*access),
            Some(None) => Answer::Refused(revoked()),
            None => Answer::Unknown,
        };
        let held = self.held.lock().unwrap().take();
        if let Some(held) = held {
            held.found.notify_one();
            held.go.notified().await;
        }
        answer
    }

    async fn pair(&self, who: &Connection) {
        let Some(mut stream) = first(who).await else {
            return;
        };
        let mut token = [0; 5];
        if stream.read_exact(&mut token).await.is_ok() && token == *TOKEN {
            self.devices.lock().unwrap().insert(who.peer(), Some(1));
            stream.write_all(b"paired").await.unwrap();
            stream.shutdown().await.unwrap();
        }
    }

    /// The first byte says what to do: `e`cho, `f`lood, `h`old without reading, or answer `l`ate.
    async fn stream(&self, from: &Connection, _: Class, mut stream: Stream) {
        self.streams.fetch_add(1, Relaxed);
        let mut what = [0];
        if stream.read_exact(&mut what).await.is_err() {
            return;
        }
        let (mut ours, theirs) = tokio::io::duplex(1024);
        let work = async move {
            match what[0] {
                b'e' => {
                    let (mut read, mut write) = tokio::io::split(ours);
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                }
                b'f' => while ours.write_all(&[7; 1024]).await.is_ok() {},
                b'l' => {
                    sleep(Duration::from_millis(300)).await;
                    ours.write_all(b"late").await.unwrap();
                }
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = from.carry(stream, theirs) => {}
            () = async { work.await; std::future::pending().await } => {}
        }
    }
}

/// The stream that a device pairs over.
async fn first(who: &Connection) -> Option<Stream> {
    who.accept(Duration::from_secs(5))
        .await
        .map(|(_, stream)| stream)
}

struct Running {
    space: Arc<Space>,
    peer: Arc<Peer>,
    key: PublicKey,
    at: Vec<SocketAddr>,
    serving: JoinHandle<()>,
}

async fn run(listen: Option<&[SocketAddr]>, relay: Option<&Relay>, limits: Limits) -> Running {
    let peer = Arc::new(Peer::bind(&key(), listen, relay, true).await.unwrap());
    if relay.is_some() {
        peer.relay_answer().await;
    }
    let space = Arc::new(Space::default());
    let serving = tokio::spawn({
        let (peer, space) = (peer.clone(), space.clone());
        let (changed, closing) = (space.changed.subscribe(), space.closing.subscribe());
        async move { host::serve(&peer, space, changed, closing, limits).await }
    });
    let at = match listen {
        Some([]) => Vec::new(),
        _ => peer.addresses().await,
    };
    Running {
        space,
        key: peer.key(),
        at,
        peer,
        serving,
    }
}

impl Running {
    async fn stop(self) {
        self.space.closing.send_replace(true);
        timeout(LONG, self.serving).await.unwrap().unwrap();
        self.peer.close().await;
    }

    async fn dial(&self, from: &Arc<Peer>, protocol: Protocol) -> Result<Connection, LinkError> {
        timeout(LONG, from.dial(&self.key, &self.at, protocol))
            .await
            .unwrap()
    }
}

async fn device(listen: Option<&[SocketAddr]>, relay: Option<&Relay>) -> Arc<Peer> {
    Arc::new(Peer::bind(&key(), listen, relay, false).await.unwrap())
}

async fn echo(over: &Connection, text: &[u8]) -> Result<(), LinkError> {
    let mut stream = over.open(Class::Bulk).await?;
    stream.write_all(b"e").await?;
    echoed(&mut stream, text).await
}

async fn echoed(stream: &mut Stream, text: &[u8]) -> Result<(), LinkError> {
    stream.write_all(text).await?;
    let mut back = vec![0; text.len()];
    stream.read_exact(&mut back).await?;
    assert_eq!(back, text);
    Ok(())
}

#[track_caller]
fn code(e: LinkError) -> ErrorCode {
    match e {
        LinkError::Refused(e) => e.code,
        e => panic!("not refused: {e}"),
    }
}

async fn ended(over: &Connection) -> LinkError {
    timeout(SOON, over.closed()).await.expect("it goes on")
}

#[tokio::test]
async fn a_device_pairs_works_comes_back_and_is_revoked_through_a_relay() {
    let (server, relay) = relay(false).await;
    let here = run(NONE, Some(&relay), Limits::default()).await;
    let phone_key = key();
    let phone = Arc::new(
        Peer::bind(&phone_key, NONE, Some(&relay), false)
            .await
            .unwrap(),
    );

    let stranger = here.dial(&phone, Protocol::Client).await.unwrap();
    assert_eq!(code(ended(&stranger).await), ErrorCode::Unauthorized);

    let pairing = here.dial(&phone, Protocol::Pair).await.unwrap();
    // Work on a connection that is there to pair is nobody's.
    let mut stream = pairing.open(Class::Control).await.unwrap();
    let mut work = pairing.open(Class::Bulk).await.unwrap();
    work.write_all(b"ehello").await.unwrap();
    stream.write_all(TOKEN).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert_eq!(answer, "paired");
    pairing.close();
    assert_eq!(here.space.streams.load(Relaxed), 0);

    let first = here.dial(&phone, Protocol::Client).await.unwrap();
    assert_eq!(first.way(), Some(Way::Relay));
    let texts: Vec<_> = (0..50u8).map(|n| vec![n; 20_000]).collect();
    futures_util::future::try_join_all(texts.iter().map(|text| echo(&first, text)))
        .await
        .unwrap();
    phone.close().await;

    let phone = Arc::new(
        Peer::bind(&phone_key, NONE, Some(&relay), false)
            .await
            .unwrap(),
    );
    let tablet = device(NONE, Some(&relay)).await;
    here.space.set(tablet.key(), Some(1));
    let (one, two) = (
        here.dial(&phone, Protocol::Client).await.unwrap(),
        here.dial(&phone, Protocol::Client).await.unwrap(),
    );
    let other = here.dial(&tablet, Protocol::Client).await.unwrap();
    for over in [&one, &two, &other] {
        echo(over, b"hello").await.unwrap();
    }
    here.space.set(phone.key(), None);
    for over in [&one, &two] {
        assert_eq!(code(ended(over).await), ErrorCode::DeviceRevoked);
        assert!(over.open(Class::Control).await.is_err());
    }
    echo(&other, b"still here").await.unwrap();
    let again = here.dial(&phone, Protocol::Client).await.unwrap();
    assert_eq!(code(ended(&again).await), ErrorCode::DeviceRevoked);

    // What it may do changed: it comes again, and finds out.
    here.space.set(tablet.key(), Some(2));
    assert!(matches!(ended(&other).await, LinkError::Unreachable(_)));
    echo(
        &here.dial(&tablet, Protocol::Client).await.unwrap(),
        b"again",
    )
    .await
    .unwrap();

    phone.close().await;
    tablet.close().await;
    here.stop().await;
    server.shutdown().await.unwrap();
}

/// The answer that lets a device in was given before the device was revoked, and arrives after.
#[tokio::test]
async fn a_device_that_is_revoked_while_it_connects_does_not_stay() {
    let here = run(Some(&here()), None, Limits::default()).await;
    let phone = device(None, None).await;
    here.space.set(phone.key(), Some(1));
    let held = Arc::new(Held::default());
    *here.space.held.lock().unwrap() = Some(held.clone());
    let over = here.dial(&phone, Protocol::Client).await.unwrap();
    timeout(SOON, held.found.notified()).await.unwrap();
    here.space.set(phone.key(), None);
    held.go.notify_one();
    assert_eq!(code(ended(&over).await), ErrorCode::DeviceRevoked);
    assert_eq!(here.space.streams.load(Relaxed), 0);
    here.stop().await;
}

/// The Space may begin work with a device before that is told so.
#[tokio::test]
async fn a_space_is_not_opened_anew_while_a_device_comes_in() {
    let here = run(Some(&here()), None, Limits::default()).await;
    let phone = device(None, None).await;
    here.space.set(phone.key(), Some(1));
    let held = Arc::new(Held::default());
    *here.space.held.lock().unwrap() = Some(held.clone());
    let over = here.dial(&phone, Protocol::Client).await.unwrap();
    timeout(SOON, held.found.notified()).await.unwrap();
    here.peer.renew_if_idle();
    assert!(!here.peer.is_outdated());
    held.go.notify_one();
    echo(&over, b"hello").await.unwrap();

    over.close();
    let idle = async {
        while !here.peer.is_outdated() {
            here.peer.renew_if_idle();
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(LONG, idle).await.expect("it is not opened anew");
    // Whoever comes now is not begun with.
    let asked = here.space.asked.load(Relaxed);
    if let Ok(late) = here.dial(&phone, Protocol::Client).await {
        assert!(matches!(ended(&late).await, LinkError::Unreachable(_)));
    }
    assert_eq!(here.space.asked.load(Relaxed), asked);
    here.stop().await;
}

/// The notice of this one's revocation is told together with a hundred later ones.
#[tokio::test]
async fn no_revocation_is_missed_when_many_come_at_once() {
    let here = run(Some(&here()), None, Limits::default()).await;
    let (phone, tablet) = (device(None, None).await, device(None, None).await);
    here.space.set(phone.key(), Some(1));
    here.space.set(tablet.key(), Some(1));
    let (over, other) = (
        here.dial(&phone, Protocol::Client).await.unwrap(),
        here.dial(&tablet, Protocol::Client).await.unwrap(),
    );
    echo(&over, b"hello").await.unwrap();
    echo(&other, b"hello").await.unwrap();
    // Nothing else of this test runs meanwhile: it has one thread.
    here.space.set(phone.key(), None);
    for _ in 0..100 {
        here.space.set(key(), None);
    }
    assert_eq!(code(ended(&over).await), ErrorCode::DeviceRevoked);
    echo(&other, b"still here").await.unwrap();
    here.stop().await;
}

#[tokio::test]
async fn those_nobody_knows_take_few_places_and_not_for_long() {
    for expires in [false, true] {
        let patience = if expires { SOON } else { LONG };
        let here = run(
            Some(&here()),
            None,
            Limits {
                unknown: 1,
                patience,
            },
        )
        .await;
        let known = device(None, None).await;
        here.space.set(known.key(), Some(1));
        // One that is known takes none of them.
        let inside = here.dial(&known, Protocol::Client).await.unwrap();
        echo(&inside, b"hello").await.unwrap();

        let (first, second) = (device(None, None).await, device(None, None).await);
        let waiting = here.dial(&first, Protocol::Pair).await.unwrap();
        while here.space.asked.load(Relaxed) < 2 {
            sleep(Duration::from_millis(5)).await;
        }
        if expires {
            let end = timeout(SOON * 2, waiting.closed())
                .await
                .expect("it keeps its place");
            assert!(matches!(end, LinkError::Unreachable(_)));
        }
        let _new = here.dial(&second, Protocol::Pair).await.unwrap();
        // It goes to whoever comes, or a stranger could keep it for as long as it may.
        assert!(matches!(ended(&waiting).await, LinkError::Unreachable(_)));
        echo(&inside, b"still here").await.unwrap();
        second.close().await;
        here.stop().await;
    }
}

#[tokio::test]
async fn a_relay_that_says_no_is_told_from_a_slow_one_and_leaves_the_other_ways() {
    let (server, relay) = relay(false).await;
    let bad = Relay {
        grant: Some("another".into()),
        ..relay.clone()
    };
    let here = run(Some(&here()), Some(&relay), Limits::default()).await;
    let away = device(NONE, Some(&bad)).await;
    here.space.set(away.key(), Some(1));

    let since = Instant::now();
    let refused = away.dial(&here.key, &[], Protocol::Client).await.map(drop);
    // Its words come without the colour they were to have.
    assert!(
        matches!(refused, Err(LinkError::TurnedAway(why)) if why.contains("no[31m such grant"))
    );
    assert_eq!(
        away.relay(),
        RelayState::Refused("no[31m such grant".into())
    );
    assert!(
        since.elapsed() < Duration::from_secs(3),
        "{:?}",
        since.elapsed()
    );

    let near = device(None, Some(&bad)).await;
    here.space.set(near.key(), Some(1));
    // An address where nobody answers, as of a network this device is not on.
    let nobody = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let nowhere = [nobody.local_addr().unwrap()];
    let since = Instant::now();
    let refused = near
        .dial(&here.key, &nowhere, Protocol::Client)
        .await
        .map(drop);
    assert!(matches!(refused, Err(LinkError::TurnedAway(why)) if why.contains("such grant")));
    assert!(
        since.elapsed() < Duration::from_secs(6),
        "{:?}",
        since.elapsed()
    );

    let over = here.dial(&near, Protocol::Client).await.unwrap();
    assert_eq!(over.way(), Some(Way::Lan));
    echo(&over, b"hello").await.unwrap();
    here.stop().await;
    server.shutdown().await.unwrap();
}

/// A relay that was not told its own address offers only versions in which it could pass a
/// signature on to another relay.
#[tokio::test]
async fn a_relay_of_an_older_version_is_not_used() {
    let mut all = ServerConfig::default();
    all.relay = Some(RelayConfig::new(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
    ));
    let server = Server::spawn(all).await.unwrap();
    let url = format!("http://{}", server.http_addr().unwrap());
    let peer = device(None, Some(&Relay::new(url, None))).await;
    let said = peer.relay_answer().await;
    assert!(matches!(said, RelayState::Failed { .. }), "{said:?}");
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_relay_that_fails_at_first_is_not_given_up() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let early = listener.try_clone().unwrap();
    // Each by itself: on Windows a copy does not take this over.
    listener.set_nonblocking(true).unwrap();
    early.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let grant = Some(GRANT.into());
    let peer = device(NONE, Some(&Relay::new(url, grant))).await;
    let serves = async {
        let early = tokio::net::TcpListener::from_std(early).unwrap();
        while !matches!(peer.relay(), RelayState::Failed { .. }) {
            let Ok(came) = timeout(Duration::from_millis(20), early.accept()).await else {
                continue;
            };
            let (mut from, mut asks) = (came.unwrap().0, [0; 9]);
            // It looks whether a relay is there, and then is cut off when it wants to use it.
            if from.read_exact(&mut asks).await.is_ok() && &asks == b"GET /ping" {
                let there = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                from.write_all(there).await.unwrap();
                let _ = from.read_to_end(&mut Vec::new()).await;
            }
        }
        relay_at(listener, false).await.0
    };
    let (said, server) = tokio::join!(peer.relay_answer(), serves);
    assert_eq!(said, RelayState::Connected);
    peer.close().await;
    server.shutdown().await.unwrap();
}

/// Says where a packet came from, or what it is told to: this address, with that port or the one it
/// was sent from. It keeps from where it was asked.
struct Stun {
    at: String,
    says: Mutex<Option<(Ipv4Addr, Option<u16>)>>,
    asked: Mutex<Vec<u16>>,
}

impl Stun {
    async fn new() -> Arc<Self> {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stun = Arc::new(Self {
            at: socket.local_addr().unwrap().to_string(),
            says: Mutex::default(),
            asked: Mutex::default(),
        });
        tokio::spawn({
            let stun = stun.clone();
            async move {
                let mut ask = [0; 64];
                loop {
                    let Ok((20, from)) = socket.recv_from(&mut ask).await else {
                        continue;
                    };
                    stun.asked.lock().unwrap().push(from.port());
                    let says = *stun.says.lock().unwrap();
                    let Some((ip, port)) = says else { continue };
                    let port = port.unwrap_or(from.port()) ^ 0x2112;
                    let ip = u32::from(ip) ^ 0x2112_a442;
                    let mut answer = [&[1, 1, 0, 12], &ask[4..20], &[0, 0x20, 0, 8, 0, 1]].concat();
                    answer.extend(port.to_be_bytes());
                    answer.extend(ip.to_be_bytes());
                    socket.send_to(&answer, from).await.unwrap();
                }
            }
        });
        stun
    }

    fn say(&self, ip: [u8; 4], port: Option<u16>) {
        *self.says.lock().unwrap() = Some((ip.into(), port));
    }

    /// Wait until it was asked once more than `before`, and what follows from that was done.
    async fn asked_after(&self, before: usize) {
        let asked = async {
            while self.asked.lock().unwrap().len() <= before {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(LONG, asked).await.expect("nobody asked");
        sleep(Duration::from_millis(300)).await;
    }

    fn count(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

async fn is_at(peer: &Peer, at: &str) -> bool {
    peer.addresses().await.contains(&at.parse().unwrap())
}

#[tokio::test]
async fn a_public_address_is_asked_for_and_only_another_network_changes_it() {
    let stun = Stun::new().await;
    stun.say([203, 0, 113, 8], Some(61_000));
    let (server, mut relay) = relay(false).await;
    relay.stun = Some(stun.at.clone());
    let peer = Peer::bind(&key(), Some(&here()), Some(&relay), true)
        .await
        .unwrap();
    assert_eq!(peer.relay_answer().await, RelayState::Connected);
    assert!(is_at(&peer, "203.0.113.8:61000").await);
    // Only the port that others are to reach can say how it is reached.
    let own = stun.asked.lock().unwrap()[0];
    let local = peer.addresses().await;
    assert!(local.iter().any(|at| at.port() == own), "{own} {local:?}");

    let mut server = Some(server);
    let mut again = async || {
        sleep(SETTLED).await;
        let before = stun.count();
        server = Some(restarted(server.take().unwrap(), &peer).await);
        stun.asked_after(before).await;
    };
    // Only the relay was away. What another socket sees says nothing about this one.
    stun.say([203, 0, 113, 8], Some(62_000));
    again().await;
    assert!(is_at(&peer, "203.0.113.8:61000").await && !peer.is_outdated());
    // Another address, where ports stay as they are.
    stun.say([203, 0, 113, 9], None);
    again().await;
    assert!(is_at(&peer, &format!("203.0.113.9:{own}")).await && !peer.is_outdated());
    assert!(!is_at(&peer, "203.0.113.8:61000").await);
    // No answer.
    *stun.says.lock().unwrap() = None;
    again().await;
    assert!(is_at(&peer, &format!("203.0.113.9:{own}")).await && !peer.is_outdated());
    // Another one, where they do not.
    stun.say([203, 0, 113, 7], Some(63_000));
    again().await;
    timeout(LONG, peer.outdated()).await.unwrap();
    peer.close().await;
}

/// Who has just come in after a change of the network is not cut off once more. Who is gone without a
/// word does not count.
#[tokio::test]
async fn a_space_is_opened_anew_only_when_nobody_there_answers_any_more() {
    let one = async |vanishes: bool| {
        let stun = Stun::new().await;
        stun.say([203, 0, 113, 8], Some(61_000));
        let (server, plain) = relay(false).await;
        let mut asks = plain.clone();
        asks.stun = Some(stun.at.clone());
        let here = run(Some(&here()), Some(&asks), Limits::default()).await;
        // In a runtime of its own it can be gone at once.
        let gone = tokio::runtime::Builder::new_multi_thread();
        let gone = { gone }.worker_threads(1).enable_all().build().unwrap();
        let (to, at) = (here.key, here.at.clone());
        let phone = (gone
            .spawn(async move { device(None, Some(&plain)).await })
            .await)
            .unwrap();
        here.space.set(phone.key(), Some(1));
        let dial = async move { phone.dial(&to, &at, Protocol::Client).await.unwrap() };
        let over = gone.spawn(dial).await.unwrap();
        echo(&over, b"hello").await.unwrap();
        sleep(SETTLED).await;

        let before = stun.count();
        stun.say([203, 0, 113, 7], Some(63_000));
        let mut gone = Some(gone);
        if vanishes {
            gone.take().unwrap().shutdown_background();
        }
        let _server = restarted(server, &here.peer).await;
        stun.asked_after(before).await;
        if !vanishes {
            sleep(SOON * 4).await;
            assert!(!here.peer.is_outdated(), "a device that answers is cut off");
            echo(&over, b"still the same").await.unwrap();
            let before = stun.count();
            over.close();
            stun.asked_after(before).await;
        }
        // A connection that says nothing ends by itself only after half a minute.
        let anew = timeout(SOON * 6, here.peer.outdated()).await;
        anew.expect("it is not opened anew");
        here.stop().await;
        if let Some(gone) = gone {
            gone.shutdown_background();
        }
    };
    tokio::join!(one(false), one(true));
}

/// Behind the router of a virtual machine only the lost direct way tells of another network: its own
/// address stays, and the relay seems to be there for long.
#[tokio::test]
async fn a_lost_direct_way_tells_of_another_network_that_nothing_else_shows() {
    let one = async |space_asks: bool, moved: bool| {
        let stun = Stun::new().await;
        stun.say([203, 0, 113, 8], None);
        let (server, plain) = relay(false).await;
        let mut asks = plain.clone();
        asks.stun = Some(stun.at.clone());
        // Neither can send to the other, except through what is between them.
        let v6 = vec!["[::1]:0".parse().unwrap()];
        let (space_at, device_at, to_space, to_device) = if space_asks {
            (here(), v6, "127.0.0.1:0", "[::1]:0")
        } else {
            (v6, here(), "[::1]:0", "127.0.0.1:0")
        };
        let (at_space, at_device) = if space_asks {
            (&asks, &plain)
        } else {
            (&plain, &asks)
        };
        let mut running = run(Some(&space_at), Some(at_space), Limits::default()).await;
        let device = device(Some(&device_at), Some(at_device)).await;
        assert_eq!(device.relay_answer().await, RelayState::Connected);
        running.space.set(device.key(), Some(1));
        let to = *running.at.iter().find(|at| at.ip().is_loopback()).unwrap();
        let far = tokio::net::UdpSocket::bind(to_space).await.unwrap();
        far.connect(to).await.unwrap();
        let near = tokio::net::UdpSocket::bind(to_device).await.unwrap();
        running.at = vec![near.local_addr().unwrap()];
        let between = tokio::spawn(async move {
            let (mut from, mut one, mut other) = (None, [0; 2048], [0; 2048]);
            loop {
                tokio::select! {
                    Ok((n, at)) = near.recv_from(&mut one) => {
                        from = Some(at);
                        let _ = far.send(&one[..n]).await;
                    }
                    Ok(n) = far.recv(&mut other) => if let Some(from) = from {
                        let _ = near.send_to(&other[..n], from).await;
                    },
                }
            }
        });
        let over = running.dial(&device, Protocol::Client).await.unwrap();
        let becomes = async |direct: bool| {
            // For a moment there may be no way at all.
            while over.way().is_none_or(|way| (way != Way::Relay) != direct) {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(LONG, becomes(true)).await.expect("no direct way");
        sleep(SETTLED).await;

        let before = stun.count();
        if moved {
            stun.say([203, 0, 113, 9], None);
        }
        let mut lost_ways = running.peer.lost_ways();
        between.abort();
        timeout(LONG, becomes(false)).await.expect("no way back");
        // The Space hears of it, for what it has at other relays. Whoever serves somebody stays.
        let told = timeout(LONG, lost_ways.changed()).await;
        told.expect("the Space was not told").unwrap();
        running.peer.renew_if_idle();
        stun.asked_after(before).await;
        let who = if space_asks { &running.peer } else { &device };
        // Its link to the relay went through the old address as well. A Space sees that the device
        // still answers there.
        assert_eq!(who.is_outdated(), moved && !space_asks);
        if !who.is_outdated() {
            echo(&over, b"still the same").await.unwrap();
        }
        // One loss is one question. To say another address is a change as well, and is looked at once.
        sleep(SETTLED).await;
        let says = usize::from(space_asks && moved);
        assert_eq!(stun.count(), before + 1 + says);
        device.close().await;
        let idle = async {
            while !running.peer.is_outdated() {
                running.peer.renew_if_idle();
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(LONG, idle).await.expect("it is not opened anew");
        running.stop().await;
        server.shutdown().await.unwrap();
    };
    tokio::join!(one(true, true), one(false, true), one(false, false),);
}

/// The relay goes away and comes back at the same address.
async fn restarted(server: Server, peer: &Peer) -> Server {
    let at = server.http_addr().unwrap();
    server.shutdown().await.unwrap();
    while peer.relay() == RelayState::Connected {
        sleep(Duration::from_millis(20)).await;
    }
    relay_at(std::net::TcpListener::bind(at).unwrap(), false)
        .await
        .0
}

/// How long a peer may look at a change of its network, with what it does then.
const SETTLED: Duration = Duration::from_secs(5);

#[tokio::test]
async fn a_peer_that_nobody_tells_its_address_opens_anew_once_and_works_without() {
    let stun = Stun::new().await;
    let (server, mut relay) = relay(false).await;
    relay.stun = Some(stun.at.clone());
    let key = key();
    let since = Instant::now();
    let first = Peer::shared(&key, None, Some(relay.clone())).await.unwrap();
    assert!(since.elapsed() < Duration::from_millis(1_500));
    assert_eq!(first.relay_answer().await, RelayState::Connected);
    // Later there is an answer, but only for another port.
    stun.say([203, 0, 113, 8], Some(61_000));
    timeout(LONG, first.outdated()).await.unwrap();
    // It is not told either when it opens anew.
    *stun.says.lock().unwrap() = None;
    let second = Peer::shared(&key, None, Some(relay)).await.unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(second.relay_answer().await, RelayState::Connected);
    // It does not go on asking for ever: once for its interfaces, and once for the relay.
    sleep(2 * SETTLED).await;
    let before = stun.count();
    sleep(SETTLED).await;
    assert_eq!(stun.count(), before);
    stun.say([203, 0, 113, 8], Some(61_000));
    let server = restarted(server, &second).await;
    stun.asked_after(before).await;
    assert!(!second.is_outdated());
    assert_eq!(second.relay(), RelayState::Connected);
    // Another network. In a virtual machine its own address stays.
    sleep(SETTLED).await;
    stun.say([203, 0, 113, 9], Some(62_000));
    let server = restarted(server, &second).await;
    timeout(LONG, second.outdated()).await.unwrap();
    second.close().await;
    server.shutdown().await.unwrap();
}

/// A network that has just come up can be slow to answer, and another one is opened only once.
#[tokio::test]
async fn a_peer_that_opens_anew_waits_longer_for_its_address() {
    let stun = Stun::new().await;
    let (server, mut relay) = relay(false).await;
    relay.stun = Some(stun.at.clone());
    let key = key();
    let first = Peer::shared(&key, None, Some(relay.clone())).await.unwrap();
    assert_eq!(first.relay_answer().await, RelayState::Connected);
    stun.say([203, 0, 113, 8], Some(61_000));
    timeout(LONG, first.outdated()).await.unwrap();
    *stun.says.lock().unwrap() = None;
    let slow = async {
        sleep(Duration::from_millis(800)).await;
        stun.say([203, 0, 113, 8], Some(61_000));
    };
    let (second, ()) = tokio::join!(Peer::shared(&key, None, Some(relay.clone())), slow);
    let second = second.unwrap();
    assert!(is_at(&second, "203.0.113.8:61000").await);
    second.close().await;
    // Whatever opens later is not held up for that long.
    *stun.says.lock().unwrap() = None;
    let since = Instant::now();
    let third = Peer::shared(&key, None, Some(relay.clone())).await.unwrap();
    assert!(since.elapsed() < Duration::from_millis(1_500));
    third.close().await;
    // There was an answer before, so it waits a little.
    let slow = async {
        sleep(Duration::from_millis(500)).await;
        stun.say([203, 0, 113, 8], Some(61_000));
    };
    let (fourth, ()) = tokio::join!(Peer::shared(&key, None, Some(relay)), slow);
    let fourth = fourth.unwrap();
    assert!(is_at(&fourth, "203.0.113.8:61000").await);
    fourth.close().await;
    server.shutdown().await.unwrap();
}

/// Behind a router that changes ports only a new endpoint has the right address, and whoever is let in
/// before that is known would keep the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_that_comes_right_after_a_change_does_not_keep_the_old_address() {
    let stun = Stun::new().await;
    stun.say([203, 0, 113, 8], Some(61_000));
    let (server, plain) = relay(false).await;
    let mut asks = plain.clone();
    asks.stun = Some(stun.at.clone());
    let here = run(Some(&self::here()), Some(&asks), Limits::default()).await;
    let phone = device(NONE, Some(&plain)).await;
    here.space.set(phone.key(), Some(1));
    sleep(SETTLED).await;
    stun.say([203, 0, 113, 7], Some(63_000));
    let comes = async {
        // Nothing of it is there while the relay is away.
        while here.peer.relay() == RelayState::Connected {
            sleep(Duration::from_millis(20)).await;
        }
        loop {
            if let Ok(over) = phone.dial(&here.key, &[], Protocol::Client).await {
                let _ = echo(&over, b"hello").await;
                over.closed().await;
            }
            sleep(Duration::from_millis(50)).await;
        }
    };
    let anew = async {
        let _server = restarted(server, &here.peer).await;
        let anew = timeout(SOON * 12, here.peer.outdated()).await;
        anew.expect("it keeps the old address");
    };
    tokio::select! {
        () = comes => {}
        () = anew => {}
    }
    phone.close().await;
    here.stop().await;
}

/// As in a network that lets no question to such a server through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_never_tells_an_address_holds_nobody_up() {
    let stun = Stun::new().await;
    let (server, plain) = relay(false).await;
    let mut asks = plain.clone();
    asks.stun = Some(stun.at.clone());
    let phone = device(NONE, Some(&plain)).await;
    assert_eq!(phone.relay_answer().await, RelayState::Connected);
    let here = run(Some(&self::here()), Some(&asks), Limits::default()).await;
    here.space.set(phone.key(), Some(1));
    let served = async || {
        let since = Instant::now();
        let over = phone.dial(&here.key, &[], Protocol::Client).await.unwrap();
        echo(&over, b"hello").await.unwrap();
        since.elapsed()
    };
    let first = served().await;
    sleep(SETTLED).await;
    let _server = restarted(server, &here.peer).await;
    for peer in [&here.peer, &phone] {
        while peer.relay() != RelayState::Connected {
            sleep(Duration::from_millis(5)).await;
        }
    }
    let again = served().await;
    assert!(stun.count() > 1);
    assert!(first < SOON * 2 && again < SOON, "{first:?} {again:?}");
    here.stop().await;
}

/// While a Space looks at its network, whoever comes waits. That holds no more of them than there are
/// places, and nobody longer than they may take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn those_who_wait_for_a_change_to_be_looked_at_hold_nothing_up() {
    let one = async |unknown: usize, patience: Duration| {
        let stun = Stun::new().await;
        stun.say([203, 0, 113, 8], Some(61_000));
        let (server, plain) = relay(false).await;
        let mut asks = plain.clone();
        asks.stun = Some(stun.at.clone());
        let limits = Limits { unknown, patience };
        let near = self::here();
        let phones = (0..6).map(|_| device(Some(&near), None));
        let phones = futures_util::future::join_all(phones).await;
        let here = run(Some(&self::here()), Some(&asks), limits).await;
        sleep(SETTLED).await;
        let held = || Arc::strong_count(&here.space);
        let before = held();
        *stun.says.lock().unwrap() = None;
        let _server = restarted(server, &here.peer).await;
        while here.peer.relay() != RelayState::Connected {
            sleep(Duration::from_millis(5)).await;
        }
        let mut most = 0;
        let watch = async {
            loop {
                most = most.max(held() - before);
                sleep(Duration::from_millis(10)).await;
            }
        };
        let come = phones
            .iter()
            .map(|phone| phone.dial(&here.key, &here.at, Protocol::Client));
        let come = futures_util::future::join_all(come);
        let _ = timeout(Duration::from_millis(700), async {
            tokio::select! {
                () = watch => {}
                _ = async { come.await; std::future::pending::<()>().await } => {}
            }
        })
        .await;
        let (left, since) = (held() - before, Instant::now());
        here.stop().await;
        (most, left, since.elapsed())
    };
    let (few, short, stops) = tokio::join!(
        one(1, LONG),
        one(256, Duration::from_millis(200)),
        one(256, LONG),
    );
    // One that has just lost its place may still be on its way out.
    assert!((1..=2).contains(&few.0), "{few:?}");
    assert!(short.0 > 0 && short.1 == 0, "{short:?}");
    assert!(stops.1 > 0 && stops.2 < SOON, "{stops:?}");
}

/// What else happens under the key of a Space before its endpoint is opened anew leaves it that time:
/// it is asked only once, so everybody would reach the Space through the relay from then on.
#[tokio::test]
async fn nothing_before_a_peer_opens_anew_uses_up_its_time_for_that() {
    let one = async |before: &str| {
        let stun = Stun::new().await;
        let (server, mut relay) = relay(false).await;
        relay.stun = Some(stun.at.clone());
        let key = key();
        let first = Peer::bind(&key, None, Some(&relay), true).await.unwrap();
        assert_eq!(first.relay_answer().await, RelayState::Connected);
        stun.say([203, 0, 113, 8], Some(61_000));
        timeout(LONG, first.outdated()).await.unwrap();
        first.close().await;
        *stun.says.lock().unwrap() = None;
        match before {
            "another relay is tried" => {
                let mut other = Relay::new("http://127.0.0.1:9".into(), None);
                other.stun = Some(stun.at.clone());
                let trial = Peer::bind(&key, None, Some(&other), false).await.unwrap();
                trial.close().await;
            }
            "the port is taken" => {
                let taken = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let at = [taken.local_addr().unwrap()];
                let made = Peer::bind(&key, Some(&at), Some(&relay), true).await;
                assert!(made.is_err());
            }
            "it is given up" => {
                let made = Peer::bind(&key, None, Some(&relay), true);
                assert!(timeout(Duration::from_millis(150), made).await.is_err());
            }
            _ => {
                // As the daemon tries its own relay again, with no port.
                let trial = Peer::bind(&key, Some(&[]), Some(&relay), false)
                    .await
                    .unwrap();
                trial.close().await;
            }
        }
        let slow = async {
            sleep(Duration::from_millis(800)).await;
            stun.say([203, 0, 113, 8], Some(61_000));
        };
        let (second, ()) = tokio::join!(Peer::bind(&key, None, Some(&relay), true), slow);
        let second = second.unwrap();
        assert!(is_at(&second, "203.0.113.8:61000").await, "{before}");
        second.close().await;
        server.shutdown().await.unwrap();
    };
    tokio::join!(
        one("another relay is tried"),
        one("the port is taken"),
        one("it is given up"),
        one("a trial without a port"),
    );
}

/// Counts who asks, and says no to all.
#[derive(Debug)]
struct Shut(&'static str, Arc<AtomicUsize>);

impl AccessControl for Shut {
    async fn on_connect(&self, _: &ClientRequest) -> Access {
        self.1.fetch_add(1, Relaxed);
        Access::Deny {
            reason: Some(self.0.into()),
        }
    }
}

#[tokio::test]
async fn a_relay_that_blocks_is_left_alone_and_one_without_the_space_is_not() {
    for (why, rests) in [("blocked", true), ("space-offline", false)] {
        let asked = Arc::new(AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (server, relay) = relay_with(listener, Shut(why, asked.clone())).await;
        let key = key();
        let here = run(Some(&here()), None, Limits::default()).await;
        let refused = RelayState::Refused(why.into());

        let peer = Peer::shared(&key, None, Some(relay.clone())).await.unwrap();
        here.space.set(peer.key(), Some(1));
        assert_eq!(peer.relay_answer().await, refused);
        // A device opens a new one each time that it tries again.
        peer.close().await;
        let before = asked.load(Relaxed);
        let peer = Peer::shared(&key, None, Some(relay)).await.unwrap();
        assert_eq!(peer.relay_answer().await, refused);
        let none = peer.dial(&here.key, &[], Protocol::Client).await.map(drop);
        let none = none.unwrap_err();
        assert!(none.to_string().contains(why), "{none}");
        // Only a decision is final.
        assert_eq!(matches!(none, LinkError::TurnedAway(_)), rests, "{none}");
        assert_eq!(asked.load(Relaxed) == before, rests, "{why}");
        // The other ways are as they were.
        let over = here.dial(&peer, Protocol::Client).await.unwrap();
        echo(&over, b"hello").await.unwrap();
        peer.close().await;
        here.stop().await;
        server.shutdown().await.unwrap();
    }
}

/// Lets all in until it is told why not, and counts who asks. The one with the key in the last field
/// is always let in and does not count.
#[derive(Clone, Debug, Default)]
struct Shuts(
    Arc<Mutex<Option<String>>>,
    Arc<AtomicUsize>,
    Arc<Mutex<Option<PublicKey>>>,
);

impl AccessControl for Shuts {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        if *self.2.lock().unwrap() == Some(*request.endpoint_id().as_bytes()) {
            return Access::Allow;
        }
        self.1.fetch_add(1, Relaxed);
        match self.0.lock().unwrap().clone() {
            Some(why) => Access::Deny { reason: Some(why) },
            None => Access::Allow,
        }
    }
}

#[tokio::test]
async fn a_relay_that_stops_until_a_day_takes_no_direct_connection_with_it() {
    let door = Shuts::default();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let (server, mut relay) = relay_with(listener, door.clone()).await;
    // As the official one has a name.
    relay.url = relay.url.replace("127.0.0.1", "localhost");
    let here = run(Some(&here()), Some(&relay), Limits::default()).await;
    let phone = device(None, Some(&relay)).await;
    here.space.set(phone.key(), Some(1));
    assert_eq!(phone.relay_answer().await, RelayState::Connected);
    let over = here.dial(&phone, Protocol::Client).await.unwrap();
    assert_ne!(over.way(), Some(Way::Relay));

    let tomorrow = time::OffsetDateTime::now_utc().date().next_day().unwrap();
    let why = format!("month-used-up: open again on {tomorrow}");
    *door.0.lock().unwrap() = Some(why.clone());
    server.shutdown().await.unwrap();
    let listener = std::net::TcpListener::bind(at).unwrap();
    let (server, _) = relay_with(listener, door.clone()).await;
    let refused = RelayState::Refused(why);
    timeout(LONG, async {
        while here.peer.relay() != refused || phone.relay() != refused {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both are told");
    // Only what was on its way to the relay then still comes there.
    let most = door.1.load(Relaxed) + 2;
    // Longer than a way may be silent.
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(20) {
        echo(&over, b"the same connection").await.unwrap();
        sleep(Duration::from_millis(500)).await;
    }
    let asked = door.1.load(Relaxed);
    assert!(asked <= most, "{asked} of {most}");
    over.close();
    let over = here.dial(&phone, Protocol::Client).await.unwrap();
    echo(&over, b"a new one").await.unwrap();
    phone.close().await;
    here.stop().await;
    server.shutdown().await.unwrap();
}

/// The test starts itself again, since what a process trusts is told to it from outside.
#[tokio::test]
#[expect(deprecated)] // `ring` has no post-quantum key exchange, which is all it says.
async fn a_relay_is_used_over_tls_only_if_its_name_is_vouched_for() {
    const AT: &str = "SEI_TEST_RELAY";
    if let Ok(url) = std::env::var(AT) {
        let peer = device(NONE, Some(&Relay::new(url, None))).await;
        println!("\nsaid: {:?}", peer.relay_answer().await);
        return;
    }
    let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let key = made.signing_key.serialize_der().try_into().unwrap();
    let with = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(with)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key)
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let mut config = RelayConfig::new("127.0.0.1:0".parse::<SocketAddr>().unwrap());
    let cert = CertConfig::Manual { server_config: tls };
    config.tls = Some(TlsConfig::from_https_listener(listener, cert).unwrap());
    config.relay_urls = Some(RelayUrls::new([url.parse().unwrap()]).unwrap());
    let mut all = ServerConfig::default();
    all.relay = Some(config);
    let server = Server::spawn(all).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let vouched = dir.path().join("ca.pem");
    std::fs::write(&vouched, made.cert.pem()).unwrap();
    for (file, expected) in [
        (Some(&vouched), "said: Connected"),
        (None, "said: Failed"),
        // As on a phone: no file says what it trusts. The usual authorities are left.
        (Some(&dir.path().join("none")), "said: Failed"),
    ] {
        let mut again = tokio::process::Command::new(std::env::current_exe().unwrap());
        again.args([
            "--exact",
            "--nocapture",
            "a_relay_is_used_over_tls_only_if_its_name_is_vouched_for",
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
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_space_starts_to_use_a_relay_while_devices_are_connected() {
    let (server, relay) = relay(false).await;
    let here = run(Some(&here()), None, Limits::default()).await;
    assert_eq!(here.peer.relay(), RelayState::Off);
    let near = device(None, None).await;
    here.space.set(near.key(), Some(1));
    let over = here.dial(&near, Protocol::Client).await.unwrap();
    echo(&over, b"hello").await.unwrap();

    here.peer.add_relay(&relay).await.unwrap();
    assert_eq!(here.peer.relay_answer().await, RelayState::Connected);
    let away = device(NONE, Some(&relay)).await;
    here.space.set(away.key(), Some(1));
    let far = away.dial(&here.key, &[], Protocol::Client).await.unwrap();
    echo(&far, b"hello").await.unwrap();
    echo(&over, b"the same connection").await.unwrap();
    // Else its last word can be lost with the relay, and the Space waits for it.
    away.close().await;

    server.shutdown().await.unwrap();
    timeout(LONG, async {
        while here.peer.relay() == RelayState::Connected {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a relay that is gone still counts as connected");
    echo(&over, b"without a relay").await.unwrap();
    here.stop().await;
}

/// A Space next to its relay uses another address of it than devices do.
#[tokio::test]
async fn both_sides_meet_at_a_relay_that_each_knows_by_another_address() {
    let (server, inside) = relay(false).await;
    let outside = Relay {
        url: inside.url.replace("127.0.0.1", "localhost"),
        ..inside.clone()
    };
    let here = run(NONE, Some(&inside), Limits::default()).await;
    let away = device(NONE, Some(&outside)).await;
    here.space.set(away.key(), Some(1));
    echo(&here.dial(&away, Protocol::Client).await.unwrap(), b"hello")
        .await
        .unwrap();
    away.close().await;
    here.stop().await;
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_control_stream_answers_while_eight_others_are_full() {
    let here = run(Some(&here()), None, Limits::default()).await;
    let phone = device(None, None).await;
    here.space.set(phone.key(), Some(1));
    let over = here.dial(&phone, Protocol::Client).await.unwrap();
    let mut control = over.open(Class::Control).await.unwrap();
    control.write_all(b"e").await.unwrap();
    echoed(&mut control, b"hello").await.unwrap();

    let mut full = Vec::new();
    for _ in 0..8 {
        // Nobody reads on this side what the Space sends.
        let mut stream = over.open(Class::Bulk).await.unwrap();
        stream.write_all(b"f").await.unwrap();
        full.push(stream);
        // Nor on the other side what this one sends.
        let mut stream = over.open(Class::Bulk).await.unwrap();
        stream.write_all(b"h").await.unwrap();
        let stuck = async { while stream.write_all(&[7; 1 << 16]).await.is_ok() {} };
        assert!(timeout(Duration::from_millis(150), stuck).await.is_err());
        full.push(stream);
    }
    for _ in 0..20 {
        timeout(SOON, echoed(&mut control, b"stop"))
            .await
            .expect("it waits for the others")
            .unwrap();
    }
    drop(full);
    // A stream that nobody in the Space reads does not outlive the connection.
    phone.close().await;
    here.stop().await;
}

#[tokio::test]
async fn a_side_that_does_not_read_loses_the_stream_and_keeps_the_connection() {
    let here = run(Some(&here()), None, Limits::default()).await;
    let phone = device(None, None).await;
    here.space.set(phone.key(), Some(1));
    let over = here.dial(&phone, Protocol::Client).await.unwrap();
    let mut stream = over.open(Class::Bulk).await.unwrap();
    stream.write_all(b"f").await.unwrap();
    sleep(Duration::from_secs(7)).await;
    let (mut ours, theirs) = tokio::io::duplex(1024);
    let drained = async { tokio::io::copy(&mut ours, &mut tokio::io::sink()).await };
    let (end, _) = tokio::join!(over.carry(stream, theirs), drained);
    assert_eq!(code(end.unwrap_err()), ErrorCode::SlowConsumer);
    echo(&over, b"still here").await.unwrap();
    here.stop().await;
}

#[tokio::test]
async fn a_space_that_closes_first_finishes_what_it_was_asked() {
    let here = run(Some(&here()), None, Limits::default()).await;
    let phone = device(None, None).await;
    here.space.set(phone.key(), Some(1));
    let over = here.dial(&phone, Protocol::Client).await.unwrap();
    let mut stream = over.open(Class::Control).await.unwrap();
    stream.write_all(b"l").await.unwrap();
    while here.space.streams.load(Relaxed) == 0 {
        sleep(Duration::from_millis(5)).await;
    }
    let answer = async {
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    };
    let (answer, ()) = tokio::join!(answer, here.stop());
    assert_eq!(answer, "late");
    assert!(matches!(ended(&over).await, LinkError::Unreachable(_)));
}

#[tokio::test]
async fn another_space_at_a_known_address_is_told_nothing() {
    let (there, here) = (
        run(Some(&here()), None, Limits::default()).await,
        run(Some(&here()), None, Limits::default()).await,
    );
    let phone = device(None, None).await;
    let wrong = phone
        .dial(&here.key, &there.at, Protocol::Pair)
        .await
        .map(drop);
    assert_eq!(code(wrong.unwrap_err()), ErrorCode::FingerprintMismatch);
    assert_eq!(there.space.asked.load(Relaxed), 0);

    // It has one address of the Space, and the Space another.
    here.space.set(phone.key(), Some(1));
    let both = [there.at.clone(), here.at.clone()].concat();
    let over = phone
        .dial(&here.key, &both, Protocol::Client)
        .await
        .unwrap();
    echo(&over, b"hello").await.unwrap();

    // The right one is behind the relay only.
    let (server, relay) = relay(false).await;
    let far = run(NONE, Some(&relay), Limits::default()).await;
    let phone = device(None, Some(&relay)).await;
    far.space.set(phone.key(), Some(1));
    let over = phone
        .dial(&far.key, &there.at, Protocol::Client)
        .await
        .unwrap();
    echo(&over, b"hello").await.unwrap();
    assert_eq!(there.space.asked.load(Relaxed), 0);
    far.stop().await;
    there.stop().await;
    here.stop().await;
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn one_process_has_one_peer_for_a_key_and_a_new_grant_replaces_it() {
    let (server, relay) = relay(false).await;
    let key = key();
    let old = Relay {
        grant: Some("another".into()),
        ..relay.clone()
    };
    let first = Peer::shared(&key, None, Some(old.clone())).await.unwrap();
    assert!(Arc::ptr_eq(
        &first,
        &Peer::shared(&key, None, Some(old)).await.unwrap()
    ));
    assert!(matches!(first.relay_answer().await, RelayState::Refused(_)));
    let second = Peer::shared(&key, None, Some(relay)).await.unwrap();
    assert_eq!(second.relay_answer().await, RelayState::Connected);
    assert!(matches!(
        first
            .dial(&self::key_of_nobody(), &[], Protocol::Client)
            .await
            .map(drop),
        Err(LinkError::TurnedAway(_))
    ));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn all_that_a_process_asks_shares_one_connection_until_that_ends() {
    let here = run(Some(&here()), None, Limits::default()).await;
    let device = device(None, None).await;
    here.space.set(device.key(), Some(1));
    let connect = async || {
        let made = device.connection(&here.key, &here.at, Protocol::Client);
        timeout(LONG, made).await.unwrap().unwrap()
    };
    let (first, second) = tokio::join!(connect(), connect());
    let third = connect().await;
    assert!(first.is(&second) && first.is(&third));
    // Whoever is done with it leaves it to the others.
    drop((first, second));
    echo(&third, b"still here").await.unwrap();
    third.close();
    let next = connect().await;
    assert!(!next.is(&third));
    echo(&next, b"again").await.unwrap();
    here.stop().await;
}

#[tokio::test]
async fn whoever_comes_at_a_bad_moment_is_let_in_a_little_later() {
    let limits = Limits {
        unknown: 1,
        patience: SOON,
    };
    let here = run(Some(&here()), None, limits).await;
    let (first, second) = (device(None, None).await, device(None, None).await);
    let comes = async |device: &Arc<Peer>| {
        here.space.set(device.key(), Some(1));
        loop {
            let made = device.connection(&here.key, &here.at, Protocol::Client);
            let over = made.await.unwrap();
            if echo(&over, b"hello").await.is_ok() {
                break;
            }
            // It lost its place when only its own side was done. Whoever uses it comes again then.
            sleep(Duration::from_millis(200)).await;
        }
    };
    // One of them takes the only place from the other, which comes again.
    let both = async { tokio::join!(comes(&first), comes(&second)) };
    timeout(LONG, both).await.unwrap();
    here.stop().await;
}

/// The next one waits for its port.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_that_closes_while_somebody_is_let_in_is_soon_gone() {
    let here = run(Some(&self::here()), None, Limits::default()).await;
    let (at, open) = leads_to(here.at[0], Duration::from_millis(30)).await;
    open.notify_one();
    let phone = device(Some(&self::here()), None).await;
    here.space.set(phone.key(), Some(1));
    let before = Arc::strong_count(&here.space);
    let (key, dials) = (here.key, phone.clone());
    tokio::spawn(async move { dials.dial(&key, &[at], Protocol::Client).await });
    while Arc::strong_count(&here.space) == before {
        sleep(Duration::from_millis(1)).await;
    }
    sleep(Duration::from_millis(10)).await;
    assert_eq!(here.space.asked.load(Relaxed), 0, "it is in already");
    let since = Instant::now();
    here.stop().await;
    assert!(since.elapsed() < SOON, "{:?}", since.elapsed());
    phone.close().await;
}

#[tokio::test]
async fn strangers_on_a_relay_keep_no_device_out() {
    let (server, relay) = relay(true).await;
    let limits = Limits {
        unknown: 4,
        patience: LONG,
    };
    let here = run(NONE, Some(&relay), limits).await;
    let (mut strangers, mut waiting) = (Vec::new(), Vec::new());
    for _ in 0..12 {
        let stranger = device(NONE, Some(&relay)).await;
        waiting.push(here.dial(&stranger, Protocol::Pair).await.unwrap());
        strangers.push(stranger);
    }
    let device = device(NONE, Some(&relay)).await;
    here.space.set(device.key(), Some(1));
    let over = here.dial(&device, Protocol::Client).await.unwrap();
    echo(&over, b"hello").await.unwrap();
    assert_eq!(waiting.iter().filter(|one| !one.is_closed()).count(), 4);
    here.stop().await;
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_peer_that_is_still_saying_goodbye_leaves_the_relay_to_the_next() {
    let (server, relay) = relay(false).await;
    let (folder, key) = (tempfile::tempdir().unwrap(), key());
    let shared = || Peer::shared(&key, Some(folder.path()), Some(relay.clone()));
    // Nobody ever answers there, so it takes a while to give that up.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = [silent.local_addr().unwrap()];
    let old = shared().await.unwrap();
    let to = key_of_nobody();
    let dial = timeout(SOON / 2, old.dial(&to, &at, Protocol::Client)).await;
    assert!(dial.is_err());
    drop(old);
    let next = shared().await.unwrap();
    assert_eq!(next.relay_answer().await, RelayState::Connected);
    server.shutdown().await.unwrap();
}

/// A Space that ends the first connection as soon as it is greeted there, and answers later ones.
#[derive(Default)]
struct Greeted {
    ready: Value,
    /// It answers the first one too.
    steady: bool,
    seen: Mutex<Vec<Connection>>,
    /// It lets nobody in for now who comes to work.
    shut: AtomicBool,
    /// What each connection that was let in was for.
    came: Mutex<Vec<Protocol>>,
    /// All of its runtime stands still when the last of so many came, until it is told to go on.
    stands: Mutex<Option<(usize, std::sync::mpsc::Receiver<()>)>>,
    /// It hears what it is asked for now, and says nothing.
    mute: AtomicBool,
    /// Done before it answers.
    before: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Host for Greeted {
    type Access = ();

    async fn access(&self, who: &Connection) -> Answer<()> {
        let came = {
            let mut came = self.came.lock().unwrap();
            came.push(who.protocol());
            came.len()
        };
        let stands = self.stands.lock().unwrap().take_if(|(at, _)| came >= *at);
        if let Some((_, goes_on)) = stands {
            let _ = goes_on.recv();
        }
        if who.protocol() != Protocol::Pair && self.shut.load(Relaxed) {
            // A slow access check can still turn the device away after the handshake.
            sleep(SOON * 3).await;
            return Answer::Later;
        }
        Answer::Paired(())
    }

    async fn pair(&self, _: &Connection) {}

    async fn stream(&self, from: &Connection, _: Class, mut stream: Stream) {
        let seen = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(from.clone());
            seen.len()
        };
        if seen == 1 && !self.steady {
            return from.close();
        }
        let Ok(Some(Envelope::Request { id, .. })) = frame::read(&mut stream).await else {
            return;
        };
        if let Some(before) = &self.before {
            before();
        }
        if self.mute.load(Relaxed) {
            from.closed().await;
            return;
        }
        let answer = json!({ "t": "res", "id": id, "ok": true, "result": self.ready });
        let answer = serde_json::to_vec(&answer).unwrap();
        frame::write_body(&mut stream, &answer).await.unwrap();
        let _ = frame::read(&mut stream).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_greets_again_takes_what_it_is_given_and_says_goodbye() {
    let (server, relay) = relay(true).await;
    let peer = Peer::bind(&key(), NONE, Some(&relay), true).await.unwrap();
    let peer = Arc::new(peer);
    assert_eq!(peer.relay_answer().await, RelayState::Connected);
    let ready = json!({ "protocol_version": rpc::PROTOCOL_VERSION, "grant": "for this device",
        "paths": { "relay_url": relay.url } });
    let space = Arc::new(Greeted {
        ready,
        ..Greeted::default()
    });
    let (changed, closing) = (watch::Sender::new(()), watch::Sender::new(false));
    let serving = tokio::spawn({
        let (peer, space) = (peer.clone(), space.clone());
        let (changed, closing) = (changed.subscribe(), closing.subscribe());
        async move { host::serve(&peer, space, changed, closing, Limits::default()).await }
    });
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path().join("home");
    let endpoint = data_encoding::BASE64.encode(&peer.key());
    let known = json!({ "spaces": [{ "name": "work", "key": endpoint, "endpoint": endpoint,
        "device_key": data_encoding::BASE64.encode(&key()), "relay_url": relay.url }] });
    local::prepare_home(&home).unwrap();
    identity::write_private(&home.join(spaces::FILE), &known, true).unwrap();

    let connection = spaces::connect(&*home, "work").await.unwrap();
    let gone = || -> Vec<_> {
        let seen = space.seen.lock().unwrap();
        seen.iter().map(Connection::is_closed).collect()
    };
    // Nothing was asked on the first one, and the second gave it something else for the relay.
    assert_eq!(gone(), [true, true, false]);
    drop(connection);
    #[cfg(unix)]
    assert_eq!(
        gone(),
        [true; 3],
        "a process that ends now leaves without a word"
    );
    closing.send_replace(true);
    timeout(LONG, serving).await.unwrap().unwrap();
    peer.close().await;
    server.shutdown().await.unwrap();
}

/// What is said to one Space must not reach another that took its name in the meantime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_does_not_go_to_a_space_that_was_paired_anew_under_the_name() {
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path().join("home");
    local::prepare_home(&home).unwrap();
    let (told, closing) = (watch::Sender::new(()), watch::Sender::new(false));
    let serve = |peer: &Arc<Peer>, space: &Arc<Greeted>| {
        let (peer, space) = (peer.clone(), space.clone());
        let (changed, closing) = (told.subscribe(), closing.subscribe());
        tokio::spawn(
            async move { host::serve(&peer, space, changed, closing, Limits::default()).await },
        )
    };
    let peer = async || Arc::new(Peer::bind(&key(), Some(&here()), None, true).await.unwrap());
    let known = async |peer: &Peer| {
        let endpoint = data_encoding::BASE64.encode(&peer.key());
        json!({ "spaces": [{ "name": "work", "key": endpoint, "endpoint": endpoint,
            "device_key": data_encoding::BASE64.encode(&key()),
            "addresses": peer.addresses().await }] })
    };
    let ready = json!({ "protocol_version": rpc::PROTOCOL_VERSION, "grant": "another" });
    let (first, second) = (peer().await, peer().await);
    let (old, new) = (known(&first).await, known(&second).await);
    let file = home.join(spaces::FILE);
    identity::write_private(&file, &old, true).unwrap();
    let there = Arc::new(Greeted {
        ready: ready.clone(),
        before: Some(Box::new(move || {
            identity::write_private(&file, &new, true).unwrap();
        })),
        ..Greeted::default()
    });
    let other = Arc::new(Greeted {
        ready,
        ..Greeted::default()
    });
    let serving = [serve(&first, &there), serve(&second, &other)];

    let said = timeout(LONG, spaces::connect(&*home, "work"))
        .await
        .unwrap();
    assert_eq!(there.seen.lock().unwrap().len(), 2);
    assert_eq!(other.seen.lock().unwrap().len(), 0);
    // Not a lost connection: then a request with a key would be asked again, by the name.
    assert_eq!(code(said.map(drop).unwrap_err()), ErrorCode::Conflict);
    spaces::connect(&*home, "work").await.unwrap();
    closing.send_replace(true);
    for serving in serving {
        timeout(LONG, serving).await.unwrap().unwrap();
    }
    first.close().await;
    second.close().await;
}

fn key_of_nobody() -> PublicKey {
    sei_crypto::Signer::generate().unwrap().public()
}

/// The other process of the next test: it takes the relay, says so, and leaves when told.
#[tokio::test]
async fn another_process() {
    let Ok(given) = std::env::var("SEI_TEST_OTHER_PROCESS") else {
        return;
    };
    let [folder, url, key, space] = given.split(' ').collect::<Vec<_>>()[..] else {
        panic!("{given}")
    };
    let key = data_encoding::HEXLOWER
        .decode(key.as_bytes())
        .unwrap()
        .try_into()
        .unwrap();
    let space = data_encoding::HEXLOWER
        .decode(space.as_bytes())
        .unwrap()
        .try_into()
        .unwrap();
    let relay = Relay::new(url.into(), Some(GRANT.into()));
    let peer = Peer::shared(&key, Some(folder.as_ref()), Some(relay))
        .await
        .unwrap();
    let over = peer.dial(&space, &[], Protocol::Client).await.unwrap();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        echo(&over, line.as_bytes()).await.unwrap();
        println!("\nover {:?}", over.way().unwrap());
    }
    peer.close().await;
}

#[tokio::test]
async fn a_second_process_with_the_same_key_leaves_the_relay_to_the_first() {
    let (server, relay) = relay(false).await;
    // Where the first process goes at once, so that it stays on the relay.
    let far = run(NONE, Some(&relay), Limits::default()).await;
    let folder = tempfile::tempdir().unwrap();
    let key = key();
    let hex = |bytes: &[u8]| data_encoding::HEXLOWER.encode(bytes);
    let device = sei_crypto::Signer::from_private(&key).public();
    far.space.set(device, Some(1));
    let given = [
        folder.path().to_str().unwrap(),
        &relay.url,
        &hex(&key),
        &hex(&far.key),
    ]
    .join(" ");
    let mut other = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "another_process", "--nocapture"])
        .env("SEI_TEST_OTHER_PROCESS", given)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut say = other.stdin.take().unwrap();
    let mut heard = BufReader::new(other.stdout.take().unwrap()).lines();
    let mut asked = async || {
        say.write_all(b"hello\n").await.unwrap();
        timeout(LONG, async {
            while heard.next_line().await.unwrap().expect("it ended") != "over Relay" {}
        })
        .await
        .expect("the first process lost its place");
    };
    asked().await;

    let second = Peer::shared(&key, Some(folder.path()), Some(relay.clone()))
        .await
        .unwrap();
    let away = second.dial(&far.key, &[], Protocol::Client).await.map(drop);
    assert!(matches!(away, Err(LinkError::Unreachable(why)) if why.contains("Another `sei`")));
    let near = run(Some(&here()), None, Limits::default()).await;
    near.space.set(device, Some(1));
    echo(
        &near.dial(&second, Protocol::Client).await.unwrap(),
        b"hello",
    )
    .await
    .unwrap();
    asked().await;

    drop(say);
    assert!(
        timeout(LONG, other.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    // The place is free, and the same peer takes it the next time it is asked for.
    let second = Peer::shared(&key, Some(folder.path()), Some(relay))
        .await
        .unwrap();
    let over = second.dial(&far.key, &[], Protocol::Client).await.unwrap();
    echo(&over, b"hello").await.unwrap();
    assert_eq!(over.way(), Some(Way::Relay));
    second.close().await;
    near.stop().await;
    far.stop().await;
    server.shutdown().await.unwrap();
}

/// A relay behind a wire that can fall silent, and what it says to all who come.
struct Meets {
    url: String,
    door: Shuts,
    silent: watch::Sender<bool>,
    /// Ends all that goes through it now.
    cut: watch::Sender<()>,
    _server: Server,
}

impl Meets {
    async fn new(says: Option<&str>) -> Self {
        let door = Shuts::default();
        *door.0.lock().unwrap() = says.map(str::to_owned);
        let inner = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = inner.local_addr().unwrap();
        let outer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = outer.local_addr().unwrap().port();
        let (_server, relay) = relay_as(inner, door.clone(), port).await;
        let silent = watch::Sender::new(false);
        let cut = watch::Sender::new(());
        let (hush, cuts) = (silent.clone(), cut.clone());
        tokio::spawn(async move {
            while let Ok((near, _)) = outer.accept().await {
                let Ok(far) = tokio::net::TcpStream::connect(to).await else {
                    return;
                };
                let ((nr, nw), (fr, fw)) = (near.into_split(), far.into_split());
                let (there, back) = (hush.subscribe(), hush.subscribe());
                let mut cut = cuts.subscribe();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = async { tokio::join!(pour(nr, fw, there), pour(fr, nw, back)) } => {}
                        _ = cut.changed() => {}
                    }
                });
            }
        });
        Self {
            url: relay.url,
            door,
            silent,
            cut,
            _server,
        }
    }

    fn asked(&self) -> usize {
        self.door.1.load(Relaxed)
    }
}

async fn pour(
    mut from: impl AsyncReadExt + Unpin,
    mut to: impl AsyncWriteExt + Unpin,
    mut silent: watch::Receiver<bool>,
) {
    let mut some = vec![0; 64 << 10];
    while let Ok(n @ 1..) = from.read(&mut some).await {
        let _ = silent.wait_for(|silent| !silent).await;
        if to.write_all(&some[..n]).await.is_err() {
            return;
        }
    }
}

/// A Space that waits at some of its two relays, and the folder of a device that knows both.
struct Split {
    home: std::path::PathBuf,
    key: PublicKey,
    /// What it sees at each relay where it waits.
    at: Vec<Arc<Greeted>>,
    _running: (tempfile::TempDir, watch::Sender<()>, watch::Sender<bool>),
}

impl Split {
    async fn new(relays: [&str; 2], waits_at: &[&Meets]) -> Self {
        Self::listening(NONE, relays, waits_at).await
    }

    async fn listening(
        listen: Option<&[SocketAddr]>,
        relays: [&str; 2],
        waits_at: &[&Meets],
    ) -> Self {
        let space = key();
        let folder = tempfile::tempdir().unwrap();
        let home = folder.path().join("home");
        let (told, closing) = (watch::Sender::new(()), watch::Sender::new(false));
        let paths = json!({ "relay_url": relays[0], "other_relays": [relays[1]] });
        let (mut at, mut public, mut addresses) = (Vec::new(), None, Vec::new());
        for relay in waits_at {
            let relay = Relay::new(relay.url.clone(), None);
            let peer = Peer::bind(&space, listen, Some(&relay), true)
                .await
                .unwrap();
            assert_eq!(peer.relay_answer().await, RelayState::Connected);
            public = Some(peer.key());
            if listen != NONE {
                addresses.extend(peer.addresses().await);
            }
            let ready = json!({ "protocol_version": rpc::PROTOCOL_VERSION, "paths": paths });
            let space = Arc::new(Greeted {
                ready,
                steady: true,
                ..Greeted::default()
            });
            at.push(space.clone());
            let (changed, closing) = (told.subscribe(), closing.subscribe());
            tokio::spawn(async move {
                host::serve(&peer, space, changed, closing, Limits::default()).await
            });
        }
        let key_of_space = public.unwrap_or_else(key_of_nobody);
        let endpoint = data_encoding::BASE64.encode(&key_of_space);
        let known = json!({ "spaces": [{ "name": "work", "key": endpoint, "endpoint": endpoint,
            "device_key": data_encoding::BASE64.encode(&key()),
            "addresses": addresses, "relay_url": relays[0], "other_relays": [relays[1]] }] });
        local::prepare_home(&home).unwrap();
        identity::write_private(&home.join(spaces::FILE), &known, true).unwrap();
        let _running = (folder, told, closing);
        Self {
            home,
            key: key_of_space,
            at,
            _running,
        }
    }

    async fn connect(&self) -> Result<local::Connection, LinkError> {
        timeout(LONG, spaces::connect(&*self.home, "work"))
            .await
            .unwrap()
    }

    /// Have the device know the Space at this address as well.
    fn know(&self, at: SocketAddr) {
        let file = self.home.join(spaces::FILE);
        let known = std::fs::read(&file).unwrap();
        let mut known: serde_json::Value = serde_json::from_slice(&known).unwrap();
        known["spaces"][0]["addresses"] = json!([at]);
        identity::write_private(&file, &known, true).unwrap();
    }

    /// Whether each connection that was made at the relay with this number ended.
    fn ended(&self, at: usize) -> Vec<bool> {
        let seen = self.at[at].seen.lock().unwrap();
        seen.iter().map(Connection::is_closed).collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_relay_decides_takes_no_direct_connection_with_it() {
    let one = async |why: &str| {
        let (first, other) = (Meets::new(None).await, Meets::new(None).await);
        // The library goes on for a minute with one that is given by its address.
        let urls = [&first, &other].map(|relay| relay.url.replace("127.0.0.1", "localhost"));
        let split = Split::listening(Some(&here()), [&urls[0], &urls[1]], &[&first]).await;
        let mut over = split.connect().await.unwrap();
        timeout(LONG, async {
            while over.way() == Some(Way::Relay) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("it goes directly");
        let (before, elsewhere) = (first.asked(), other.asked());
        // A Space goes on asking: nobody sits there to try again.
        *first.door.2.lock().unwrap() = Some(split.key);
        *first.door.0.lock().unwrap() = Some(why.into());
        first.cut.send_replace(());
        timeout(LONG, async {
            while first.asked() == before {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the relay says so");
        // What was on its way still arrives.
        sleep(SOON * 2).await;
        let asked = first.asked();
        // Longer than it takes to look elsewhere.
        assert!(
            timeout(Duration::from_secs(20), over.hear("nothing"))
                .await
                .is_err(),
            "it ended: {why}"
        );
        assert_eq!(first.asked(), asked, "it is left alone: {why}");
        assert_eq!((split.ended(0), other.asked()), (vec![false], elsewhere));
    };
    tokio::join!(one("blocked"), one("bad-grant"), one("something new"));
}

fn tomorrow(word: &str) -> String {
    let day = time::OffsetDateTime::now_utc().date().next_day().unwrap();
    format!("{word}: open again on {day}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_is_found_at_the_other_one_of_its_relays_and_there_first_from_then_on() {
    let one = async |what: &str| {
        let says = match what {
            "it is not there" => Some("space-offline".to_owned()),
            "the relay is used up" => Some(tomorrow("relay-used-up")),
            "the share is used up" => Some(tomorrow("share-used-up")),
            _ => None,
        };
        let first = Meets::new(says.as_deref()).await;
        let other = Meets::new(None).await;
        let mut url = first.url.clone();
        match what {
            // Nobody answers at this port.
            "the relay is gone" => url = "http://127.0.0.1:1".into(),
            "the relay is silent" => drop(first.silent.send_replace(true)),
            _ => {}
        }
        let split = Split::new([&url, &other.url], &[&other]).await;
        let since = Instant::now();
        let over = split
            .connect()
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        let most = match what {
            // Nothing tells the one from the other: the library does not say that it gave a relay up.
            "the relay is silent" | "the relay is gone" => 6,
            _ => 3,
        };
        assert!(
            since.elapsed() < SOON * most,
            "{what}: {:?}",
            since.elapsed()
        );
        drop(over);
        // The last use of it ends the connection. The next one goes where the Space was found.
        timeout(LONG, async {
            while !split.ended(0)[0] {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        // Whoever looked at the first one takes two seconds or so to leave it.
        sleep(SOON * 4).await;
        let before = first.asked();
        split.connect().await.unwrap();
        sleep(SOON).await;
        assert_eq!(first.asked(), before, "{what}");
    };
    tokio::join!(
        one("it is not there"),
        one("the relay is used up"),
        one("the share is used up"),
        one("the relay is gone"),
        one("the relay is silent"),
    );
}

/// A second one there would take the place of the first, also if it arrives late.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_relay_holds_nobody_up_and_one_connection_is_made_in_all() {
    for silent in [true, false] {
        let (first, other) = (Meets::new(None).await, Meets::new(None).await);
        let split = Split::new([&first.url, &other.url], &[&first, &other]).await;
        first.silent.send_replace(silent);
        let since = Instant::now();
        let all = futures_util::future::join_all((0..4).map(|_| split.connect())).await;
        let all: Vec<_> = all.into_iter().map(Result::unwrap).collect();
        assert!(since.elapsed() < SOON * 3, "{:?}", since.elapsed());
        first.silent.send_replace(false);
        sleep(SOON * 3).await;
        let came = |at: usize| {
            let came = split.at[at].came.lock().unwrap();
            came.iter()
                .filter(|what| **what == Protocol::Client)
                .count()
        };
        assert_eq!([came(0), came(1)], [usize::from(!silent), silent.into()]);
        drop(all);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_one_relay_decided_about_a_device_is_not_got_around_at_the_other() {
    let one = async |why: String| {
        let (first, other) = (Meets::new(Some(&why)).await, Meets::new(None).await);
        let split = Split::new([&first.url, &other.url], &[&other]).await;
        // A busy machine can hear of it so late that the other one is asked as well.
        other.silent.send_replace(true);
        for _ in 0..2 {
            let said = split.connect().await.map(drop);
            let Err(LinkError::TurnedAway(said)) = said else {
                panic!("{why}: {said:?}");
            };
            assert!(said.contains(&why), "{said}");
        }
    };
    let says = [
        "blocked".into(),
        "bad-grant".into(),
        "expired".into(),
        "sign-in-needed".into(),
        "something of a later version".into(),
        // It does not say whose month that was.
        tomorrow("month-used-up"),
    ];
    futures_util::future::join_all(says.map(one)).await;
}

/// The library looks for its relay when it starts, and then not for more than 20 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_that_does_not_answer_at_first_is_heard_soon_after_it_does() {
    let one = async |says, heard| {
        let relay = Meets::new(says).await;
        relay.silent.send_replace(true);
        let at = Relay::new(relay.url.clone(), None);
        let peer = Peer::bind(&key(), NONE, Some(&at), true).await.unwrap();
        // It gives up one that is silent for 3 s.
        sleep(SOON * 5).await;
        relay.silent.send_replace(false);
        let since = Instant::now();
        while peer.relay() != heard {
            assert!(since.elapsed() < SOON * 8, "{:?}", peer.relay());
            sleep(Duration::from_millis(100)).await;
        }
    };
    let refused = RelayState::Refused("blocked".into());
    tokio::join!(
        one(None, RelayState::Connected),
        one(Some("blocked"), refused)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_while_trying_an_address_leaves_only_the_direct_way() {
    let nobody = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let one = async |late: bool, direct: bool| {
        let (first, other) = (Meets::new(Some("blocked")).await, Meets::new(None).await);
        let urls = [&*first.url, &*other.url];
        let split = if direct {
            Split::listening(Some(&here()), urls, &[&other]).await
        } else {
            let split = Split::new(urls, &[&other]).await;
            split.know(nobody.local_addr().unwrap());
            split
        };
        let before = other.asked();
        let waiting = other.silent.receiver_count();
        first.silent.send_replace(late);
        other.silent.send_replace(true);
        let (key, _) = spaces::list(&split.home).unwrap()[0]
            .endpoint_keys()
            .unwrap();
        let relay = Relay::new(first.url.clone(), None);
        let device = Peer::shared(&key, None, Some(relay)).await.unwrap();
        let blocked = RelayState::Refused("blocked".into());
        if !late {
            assert_eq!(device.relay_answer().await, blocked);
        }
        let answers = async {
            if late {
                // Let the second dial start, but hold its reply until the device has heard the first.
                while other.silent.receiver_count() <= waiting {
                    sleep(Duration::from_millis(10)).await;
                }
                first.silent.send_replace(false);
                assert_eq!(device.relay_answer().await, blocked);
            }
            other.silent.send_replace(false);
        };
        let (made, answered) = tokio::join!(split.connect(), timeout(LONG, answers));
        answered.unwrap();
        if direct {
            assert_eq!(made.unwrap().way(), Some(Way::Lan));
        } else {
            let said = made.map(drop);
            assert!(
                matches!(&said, Err(LinkError::TurnedAway(why)) if why == "blocked"),
                "{said:?}"
            );
            assert!(!split.at[0].came.lock().unwrap().contains(&Protocol::Client));
        }
        if !late {
            assert_eq!(other.asked(), before);
        }
    };
    tokio::join!(one(false, false), one(true, false), one(false, true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_moves_to_the_other_relay_only_when_the_space_answers_there_and_not_here() {
    let both = async || {
        let (first, other) = (Meets::new(None).await, Meets::new(None).await);
        let split = Split::new([&first.url, &other.url], &[&first, &other]).await;
        // A busy machine can take so long that the other one leads there earlier.
        other.silent.send_replace(true);
        let over = split.connect().await.unwrap();
        other.silent.send_replace(false);
        // What it asked there meanwhile arrives now.
        sleep(SOON).await;
        (first, other, split, over)
    };
    let nothing_wrong = async {
        let (_first, other, split, _over) = both().await;
        let before = other.asked();
        // Nobody says anything all this time.
        sleep(Duration::from_secs(12)).await;
        assert_eq!((split.ended(0), other.asked()), (vec![false], before));
    };
    let first_falls_silent = async {
        let (first, _other, split, _over) = both().await;
        first.silent.send_replace(true);
        let since = Instant::now();
        let mut open = split.connect().await.map(drop);
        while split.at[1].seen.lock().unwrap().is_empty() {
            assert!(since.elapsed() < SOON * 12, "it stays: {open:?}");
            sleep(Duration::from_millis(100)).await;
            open = split.connect().await.map(drop);
        }
        open.unwrap();
    };
    let both_fall_silent = async {
        let (first, other, split, over) = both().await;
        for relay in [&first, &other] {
            relay.silent.send_replace(true);
        }
        sleep(Duration::from_secs(14)).await;
        // It is kept if its own relay does better first. If that is the other one, that one is used.
        first.silent.send_replace(false);
        sleep(Duration::from_secs(4)).await;
        other.silent.send_replace(false);
        // Nothing was better, so nothing was lost.
        assert_eq!(split.ended(0), [false]);
        assert!(split.at[1].seen.lock().unwrap().is_empty());
        drop(over);
    };
    // What the relay says to all who come again after it lost them.
    let first_says = async |why: String, moves: bool| {
        let (first, other, split, mut over) = both().await;
        let before = other.asked();
        *first.door.0.lock().unwrap() = Some(why.clone());
        first.cut.send_replace(());
        let since = Instant::now();
        if !moves {
            let said = timeout(SOON * 4, over.hear("nothing")).await.expect(&why);
            assert!(
                matches!(&said, Err(LinkError::TurnedAway(said)) if *said == why),
                "{:?}",
                said.map(drop)
            );
        }
        let moved = || !split.at[1].seen.lock().unwrap().is_empty();
        // Longer than it takes to move, and shorter than the library waits.
        while !moved() && since.elapsed() < Duration::from_secs(16) {
            sleep(Duration::from_millis(100)).await;
            // It waits for as long as the way it has is silent.
            let _ = timeout(SOON, spaces::connect(&*split.home, "work")).await;
        }
        assert_eq!(moved(), moves, "{why}");
        assert_eq!(other.asked() > before, moves, "{why}");
    };
    // The one that it uses says nothing, and the other one says no.
    let other_says = async {
        let (first, other, _split, mut over) = both().await;
        *other.door.0.lock().unwrap() = Some("blocked".into());
        first.silent.send_replace(true);
        let said = timeout(Duration::from_secs(16), over.hear("nothing"))
            .await
            .unwrap();
        assert!(matches!(&said, Err(LinkError::TurnedAway(said)) if said == "blocked"));
    };
    tokio::join!(
        nothing_wrong,
        other_says,
        first_falls_silent,
        both_fall_silent,
        first_says(tomorrow("share-used-up"), true),
        first_says("blocked".into(), false),
        first_says("something of a later version".into(), false),
    );
}

/// Leads to the UDP port `to` from another one, once it is told to. Each way takes as long as `far_off`.
async fn leads_to(to: SocketAddr, far_off: Duration) -> (SocketAddr, Arc<Notify>) {
    let near = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (at, open) = (near.local_addr().unwrap(), Arc::new(Notify::new()));
    let opened = open.clone();
    tokio::spawn(async move {
        opened.notified().await;
        let (near, mut each) = (
            Arc::new(near),
            HashMap::<_, Arc<tokio::net::UdpSocket>>::new(),
        );
        let mut some = [0; 2048];
        while let Ok((n, from)) = near.recv_from(&mut some).await {
            if let Entry::Vacant(new) = each.entry(from) {
                let far = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
                far.connect(to).await.unwrap();
                new.insert(far.clone());
                let near = near.clone();
                tokio::spawn(async move {
                    let mut some = [0; 2048];
                    while let Ok(n) = far.recv(&mut some).await {
                        sleep(far_off).await;
                        let _ = near.send_to(&some[..n], from).await;
                    }
                });
            }
            sleep(far_off).await;
            let _ = each[&from].send(&some[..n]).await;
        }
    });
    (at, open)
}

/// Nothing ends the old connection: the Space that it led to is gone without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_that_was_opened_anew_at_the_same_relay_is_soon_found_there_again() {
    let meets = Meets::new(None).await;
    let space = key();
    let paths = json!({ "relay_url": meets.url });
    let ready = json!({ "protocol_version": rpc::PROTOCOL_VERSION, "paths": paths });
    let (told, closing) = (watch::Sender::new(()), watch::Sender::new(false));
    let open = async || {
        let relay = Relay::new(meets.url.clone(), None);
        let runtime = tokio::runtime::Builder::new_multi_thread();
        let runtime = { runtime }.worker_threads(1).enable_all().build().unwrap();
        let bind = async move { Peer::bind(&space, NONE, Some(&relay), true).await.unwrap() };
        let peer = runtime.spawn(bind).await.unwrap();
        let public = peer.key();
        assert_eq!(peer.relay_answer().await, RelayState::Connected);
        let host = Arc::new(Greeted {
            ready: ready.clone(),
            steady: true,
            ..Greeted::default()
        });
        let (changed, closing) = (told.subscribe(), closing.subscribe());
        runtime.spawn(async move {
            host::serve(&peer, host, changed, closing, Limits::default()).await;
        });
        (runtime, data_encoding::BASE64.encode(&public))
    };
    let (gone, public) = open().await;
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path().join("home");
    let known = json!({ "spaces": [{ "name": "work", "key": public, "endpoint": public,
        "device_key": data_encoding::BASE64.encode(&key()), "relay_url": meets.url }] });
    local::prepare_home(&home).unwrap();
    identity::write_private(&home.join(spaces::FILE), &known, true).unwrap();

    let mut over = spaces::connect(&*home, "work").await.unwrap();
    gone.shutdown_background();
    // The device looks from 8 s on, and what it sent then is not sent again before it stops at 12 s.
    sleep(Duration::from_millis(11_300)).await;
    let (later, _) = open().await;
    // The library itself takes half a minute.
    let ended = timeout(SOON * 4, over.hear("nothing")).await;
    assert!(ended.expect("it stays").is_err());
    let next = timeout(SOON * 3, spaces::connect(&*home, "work")).await;
    next.expect("it takes long").unwrap();
    later.shutdown_background();
}

/// A Space keeps an endpoint with a wrong public address as long as somebody uses it, and by then the
/// one at its other relay can be reached directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_that_lost_its_direct_way_moves_to_where_there_is_one() {
    let after = [
        None,
        Some("blocked".to_owned()),
        Some(tomorrow("share-used-up")),
    ];
    futures_util::future::join_all(after.map(loses_its_direct_way)).await;
}

/// `says` is what the other relay answers this device after that, if it does not let it in.
async fn loses_its_direct_way(says: Option<String>) {
    let (first, other) = (Meets::new(None).await, Meets::new(None).await);
    let space = key();
    let paths = json!({ "relay_url": first.url, "other_relays": [other.url] });
    let ready = json!({ "protocol_version": rpc::PROTOCOL_VERSION, "paths": paths });
    let (told, closing) = (watch::Sender::new(()), watch::Sender::new(false));
    let open = async |meets: &Meets, listen: Vec<SocketAddr>| {
        let relay = Relay::new(meets.url.clone(), None);
        let runtime = tokio::runtime::Builder::new_multi_thread();
        let runtime = { runtime }.worker_threads(1).enable_all().build().unwrap();
        let bind = async move {
            let peer = Peer::bind(&space, Some(&listen), Some(&relay), true).await;
            peer.unwrap()
        };
        let peer = runtime.spawn(bind).await.unwrap();
        let public = data_encoding::BASE64.encode(&peer.key());
        assert_eq!(peer.relay_answer().await, RelayState::Connected);
        let host = Arc::new(Greeted {
            ready: ready.clone(),
            steady: true,
            ..Greeted::default()
        });
        let (seen, changed, closing) = (host.clone(), told.subscribe(), closing.subscribe());
        runtime.spawn(async move {
            host::serve(&peer, host, changed, closing, Limits::default()).await;
        });
        (runtime, seen, public)
    };
    let (gone, before, public) = open(&other, here()).await;
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path().join("home");
    let mut known = json!({ "name": "work", "key": public, "endpoint": public,
        "device_key": data_encoding::BASE64.encode(&key()) });
    let all = known.as_object_mut().unwrap();
    all.extend(paths.as_object().unwrap().clone());
    local::prepare_home(&home).unwrap();
    let file = home.join(spaces::FILE);
    identity::write_private(&file, &json!({ "spaces": [known] }), true).unwrap();
    let arrives = async |at: &Greeted, most: u32| {
        let arrived = async {
            let mut kept = None;
            while at.seen.lock().unwrap().is_empty() {
                // It uses the connection that there is, for as long as somebody has it.
                if let Ok(Ok(over)) = timeout(SOON * 5, spaces::connect(&*home, "work")).await {
                    kept = Some(over);
                }
                sleep(Duration::from_millis(100)).await;
            }
            kept
        };
        timeout(SOON * most, arrived).await.ok().flatten()
    };
    let _over = arrives(&before, 10).await.expect("no way");
    sleep(SOON * 5).await;
    let way = before.seen.lock().unwrap()[0].way();
    assert!(way.is_some_and(|way| way != Way::Relay), "{way:?}");

    let (at_relay, there, _) = open(&first, Vec::new()).await;
    gone.shutdown_background();
    let _over = arrives(&there, 20).await.expect("it does not come");
    let goes_on = || !there.seen.lock().unwrap()[0].is_closed();
    if let Some(says) = says {
        *other.door.2.lock().unwrap() = data_encoding::BASE64
            .decode(public.as_bytes())
            .unwrap()
            .try_into()
            .ok();
        *other.door.0.lock().unwrap() = Some(says.clone());
        other.cut.send_replace(());
        let (later, back, _) = open(&other, here()).await;
        sleep(SOON * 12).await;
        assert!(!back.came.lock().unwrap().contains(&Protocol::Client));
        assert_eq!(goes_on(), says != "blocked", "{says}");
        let again = spaces::connect(&*home, "work").await.map(drop);
        match &again {
            Ok(()) => assert_ne!(says, "blocked"),
            Err(LinkError::TurnedAway(why)) => assert_eq!((&*says, &**why), ("blocked", "blocked")),
            Err(e) => panic!("{says}: {e}"),
        }
        at_relay.shutdown_background();
        return later.shutdown_background();
    }
    let (later, back, _) = open(&other, here()).await;
    back.shut.store(true, Relaxed);
    let tried = async {
        while !back.came.lock().unwrap().contains(&Protocol::Client) {
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(LONG, tried).await.expect("it is not looked for");
    sleep(SOON * 2).await;
    assert!(goes_on(), "it ended before there was another one");
    back.shut.store(false, Relaxed);
    let moved = arrives(&back, 20).await;
    moved.expect("it stays at the relay");
    assert!(!goes_on());
    at_relay.shutdown_background();
    later.shutdown_background();
}

/// The Space stands still for a moment, so whoever comes asks the other relay, and that one refuses.
/// The connection that there is goes on directly all the time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_heard_during_a_direct_connection_still_counts_once_that_is_gone() {
    let one = async |says: &str| {
        let (first, other) = (Meets::new(None).await, Meets::new(None).await);
        let split = Alone::new(&first, &other).await;
        let home = &split.home;
        let (_, gone) = split.open(&first, here()).await;
        *other.door.0.lock().unwrap() = Some(says.into());
        // A busy machine can be so late that the other one is asked at once.
        other.silent.send_replace(true);
        let (over, _) = spaces::work(&**home, "work", &mut None).await.unwrap();
        let direct = async {
            while over.way() == Some(Way::Relay) {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(LONG, direct).await.expect("it goes directly");
        sleep(SOON).await;

        let (goes_on, waits) = std::sync::mpsc::channel::<()>();
        gone.spawn(async move { waits.recv() });
        let before = other.asked();
        other.silent.send_replace(false);
        let client = timeout(LONG, spaces::connect(&**home, "work"));
        let client = client.await.unwrap().map(drop);
        assert!(
            matches!(&client, Err(LinkError::TurnedAway(why)) if why == says),
            "{client:?}"
        );
        assert!(other.asked() > before);
        goes_on.send(()).unwrap();
        sleep(SOON * 3).await;
        assert!(!over.is_closed(), "{says}: {}", over.closed().await);
        assert_ne!(over.way(), Some(Way::Relay));

        gone.shutdown_background();
        let (there, later) = split.open(&first, Vec::new()).await;
        let mut said = Vec::new();
        let since = Instant::now();
        while since.elapsed() < SOON * 10 {
            let work = timeout(LONG, spaces::work(&**home, "work", &mut None)).await;
            said.push(work.unwrap().map(drop));
            let client = timeout(LONG, spaces::connect(&**home, "work")).await;
            said.push(client.unwrap().map(drop));
            sleep(Duration::from_millis(200)).await;
        }
        let came = there.came.lock().unwrap().clone();
        assert!(
            came.iter().all(|what| *what == Protocol::Pair),
            "{says}: {came:?}"
        );
        let last = said.pop().unwrap();
        assert!(
            matches!(&last, Err(LinkError::TurnedAway(why)) if why == says),
            "{last:?}"
        );
        // For the other word it says so itself how long that counts.
        if says == "bad-grant" {
            *other.door.0.lock().unwrap() = None;
            let comes = async {
                while spaces::connect(&**home, "work").await.is_err() {
                    sleep(Duration::from_millis(200)).await;
                }
            };
            timeout(LONG, comes)
                .await
                .expect("it lets this device in again");
        }
        later.shutdown_background();
    };
    tokio::join!(one("bad-grant"), one("blocked"));
}

/// The Space stands still when it was found at the other relay, so the connection that is to be used
/// takes long. The relay that was asked first refuses in that time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_while_a_connection_is_made_at_the_other_relay_is_not_missed() {
    let (first, other) = (Meets::new(None).await, Meets::new(None).await);
    let split = Alone::new(&first, &other).await;
    let (space, runtime) = split.open(&other, Vec::new()).await;
    let (goes_on, waits) = std::sync::mpsc::channel();
    *space.stands.lock().unwrap() = Some((1, waits));
    let decks = || {
        let came = space.came.lock().unwrap();
        came.iter()
            .filter(|what| **what == Protocol::Client)
            .count()
    };
    let refuses = async {
        while space.came.lock().unwrap().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
        sleep(Duration::from_millis(200)).await;
        let asked = first.asked();
        *first.door.0.lock().unwrap() = Some("bad-grant".into());
        first.cut.send_replace(());
        while first.asked() == asked {
            sleep(Duration::from_millis(5)).await;
        }
        // The device hears it a little later.
        sleep(SOON * 2).await;
        goes_on.send(()).unwrap();
    };
    let both = async { tokio::join!(split.connect(), refuses) };
    let (said, ()) = timeout(LONG * 2, both).await.unwrap();
    let said = said.map(drop);
    assert!(
        matches!(&said, Err(LinkError::TurnedAway(why)) if why == "bad-grant"),
        "{said:?}"
    );
    let before = decks();
    let said = split.connect().await.map(drop);
    assert!(
        matches!(&said, Err(LinkError::TurnedAway(why)) if why == "bad-grant"),
        "{said:?}"
    );
    assert_eq!(decks(), before);
    runtime.shutdown_background();
}

/// The way through the other relay is ready, but somebody else is just dialling, and until that is
/// over the other relay refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_while_a_better_way_waits_for_another_dial_is_kept() {
    let (first, other) = (Meets::new(None).await, Meets::new(None).await);
    let split = Alone::new(&other, &first).await;
    let (before, gone) = split.open(&other, here()).await;
    let over = split.connect().await.unwrap();
    // The same connection all the time: one that has just begun can still be at the relay.
    let direct = async {
        while over.way().is_none_or(|way| way == Way::Relay) {
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(LONG, direct).await.expect("it goes directly");
    // It is noted as one that can be reached directly.
    sleep(SOON * 3).await;
    drop((over, before));
    gone.shutdown_background();
    let (there, at_relay) = split.open(&first, Vec::new()).await;
    let comes = async {
        loop {
            if let Ok(Ok(over)) = timeout(SOON * 5, spaces::connect(&*split.home, "work")).await
                && !there.seen.lock().unwrap().is_empty()
            {
                return over;
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    let mut over = timeout(LONG, comes).await.expect("it does not come");

    let (back, later) = split.open(&other, here()).await;
    let ((goes_on, waits), (hold, held)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
    // The look, and then the connection that is to be used.
    *back.stands.lock().unwrap() = Some((2, waits));
    let ready = async {
        while back.came.lock().unwrap().len() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(LONG, ready).await.expect("it is not looked for");
    let came = there.came.lock().unwrap().len();
    *there.stands.lock().unwrap() = Some((came + 1, held));
    let work = async {
        let made = split.work().await;
        drop(made);
    };
    let refuses = async {
        while there.came.lock().unwrap().len() == came {
            sleep(Duration::from_millis(10)).await;
        }
        sleep(Duration::from_millis(300)).await;
        goes_on.send(()).unwrap();
        sleep(Duration::from_millis(500)).await;
        let asked = other.asked();
        *other.door.2.lock().unwrap() = Some(split.key);
        *other.door.0.lock().unwrap() = Some("bad-grant".into());
        other.cut.send_replace(());
        while other.asked() == asked {
            sleep(Duration::from_millis(5)).await;
        }
        sleep(SOON).await;
        hold.send(()).unwrap();
    };
    timeout(LONG * 2, async { tokio::join!(work, refuses) })
        .await
        .unwrap();
    let said = timeout(LONG, over.hear("nothing")).await.unwrap().map(drop);
    assert!(
        matches!(&said, Err(LinkError::TurnedAway(why)) if why == "bad-grant"),
        "{said:?}"
    );
    // The Space can still be reached directly by its other endpoint, or not at all.
    later.shutdown_background();
    sleep(SOON).await;
    let came = there.came.lock().unwrap().len();
    for _ in 0..3 {
        let said = split.connect().await.map(drop);
        assert!(
            matches!(&said, Err(LinkError::TurnedAway(why)) if why == "bad-grant"),
            "{said:?}"
        );
    }
    let came = there.came.lock().unwrap()[came..].to_vec();
    assert!(came.is_empty(), "{came:?}");
    at_relay.shutdown_background();
}

/// A Space whose endpoints each have a runtime of their own, so that they can stand still or vanish,
/// and the folder of a device that knows it at two relays.
struct Alone {
    home: std::path::PathBuf,
    space: [u8; 32],
    key: PublicKey,
    ready: Value,
    told: watch::Sender<()>,
    closing: watch::Sender<bool>,
    _folder: tempfile::TempDir,
}

impl Alone {
    async fn new(first: &Meets, other: &Meets) -> Self {
        let space = key();
        let nobody = Peer::bind(&space, NONE, None, true).await.unwrap();
        let key_of_space = nobody.key();
        nobody.close().await;
        let folder = tempfile::tempdir().unwrap();
        let home = folder.path().join("home");
        let paths = json!({ "relay_url": first.url, "other_relays": [other.url] });
        let public = data_encoding::BASE64.encode(&key_of_space);
        let mut known = json!({ "name": "work", "key": public, "endpoint": public,
            "device_key": data_encoding::BASE64.encode(&key()) });
        let all = known.as_object_mut().unwrap();
        all.extend(paths.as_object().unwrap().clone());
        local::prepare_home(&home).unwrap();
        let file = home.join(spaces::FILE);
        identity::write_private(&file, &json!({ "spaces": [known] }), true).unwrap();
        Self {
            home,
            space,
            key: key_of_space,
            ready: json!({ "protocol_version": rpc::PROTOCOL_VERSION, "paths": paths }),
            told: watch::Sender::new(()),
            closing: watch::Sender::new(false),
            _folder: folder,
        }
    }

    async fn open(
        &self,
        at: &Meets,
        listen: Vec<SocketAddr>,
    ) -> (Arc<Greeted>, tokio::runtime::Runtime) {
        let (space, relay) = (self.space, Relay::new(at.url.clone(), None));
        let runtime = tokio::runtime::Builder::new_multi_thread();
        let runtime = { runtime }.worker_threads(1).enable_all().build().unwrap();
        let bind = async move {
            let peer = Peer::bind(&space, Some(&listen), Some(&relay), true).await;
            peer.unwrap()
        };
        let peer = runtime.spawn(bind).await.unwrap();
        assert_eq!(peer.relay_answer().await, RelayState::Connected);
        let host = Arc::new(Greeted {
            ready: self.ready.clone(),
            steady: true,
            ..Greeted::default()
        });
        let (changed, closing) = (self.told.subscribe(), self.closing.subscribe());
        let seen = host.clone();
        runtime.spawn(async move {
            host::serve(&peer, host, changed, closing, Limits::default()).await;
        });
        (seen, runtime)
    }

    async fn connect(&self) -> Result<local::Connection, LinkError> {
        timeout(LONG, spaces::connect(&*self.home, "work"))
            .await
            .unwrap()
    }

    async fn work(&self) -> Result<Connection, LinkError> {
        let mut turned = None;
        let work = timeout(LONG, spaces::work(&*self.home, "work", &mut turned));
        work.await.unwrap().map(|(over, _)| over)
    }
}

/// The relay lets the device in again right after that, so whoever comes again gets there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_while_a_space_is_greeted_reaches_whoever_greets_it() {
    let (first, other) = (Meets::new(None).await, Meets::new(None).await);
    let split = Split::new([&first.url, &other.url], &[&first]).await;
    *first.door.2.lock().unwrap() = Some(split.key);
    let kept = split.connect().await.unwrap();
    let space = split.at[0].clone();
    space.mute.store(true, Relaxed);
    let refuses = async {
        while space.seen.lock().unwrap().len() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
        drop(kept);
        // A busy machine can miss it.
        loop {
            let asked = first.asked();
            *first.door.0.lock().unwrap() = Some("bad-grant".into());
            first.cut.send_replace(());
            while first.asked() == asked {
                sleep(Duration::from_millis(5)).await;
            }
            sleep(Duration::from_millis(50)).await;
            *first.door.0.lock().unwrap() = None;
            space.mute.store(false, Relaxed);
            sleep(SOON * 3).await;
        }
    };
    let said = tokio::select! {
        said = split.connect() => said.map(drop),
        () = refuses => unreachable!(),
    };
    assert!(
        matches!(&said, Err(LinkError::TurnedAway(why)) if why == "bad-grant"),
        "{said:?}"
    );
    assert_eq!(
        space
            .came
            .lock()
            .unwrap()
            .iter()
            .filter(|what| **what == Protocol::Client)
            .count(),
        1
    );
}

/// As when the local network is gone and Tailscale is not, while the relays do not work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_connection_is_replaced_by_one_to_another_address_whatever_the_relays_do() {
    let one = async |what: &str| {
        let (first, other) = (Meets::new(None).await, Meets::new(None).await);
        for relay in [&first, &other] {
            relay.silent.send_replace(what == "silent");
        }
        let space = key();
        // On this machine a device finds each address by itself, so the way that is lost is one to a
        // Space that is gone without a word, and the other one leads to the same Space elsewhere.
        let gone = tokio::runtime::Builder::new_multi_thread();
        let gone = { gone }.worker_threads(1).enable_all().build().unwrap();
        let bind = || async move { Peer::bind(&space, Some(&here()), None, true).await.unwrap() };
        let before = gone.spawn(bind()).await.unwrap();
        let after = bind().await;
        let at = before.addresses().await[0];
        let (later, open) = leads_to(after.addresses().await[0], Duration::ZERO).await;
        let relays = match what {
            "none" => json!({}),
            _ => json!({ "relay_url": first.url, "other_relays": [other.url] }),
        };
        let mut paths = relays;
        paths["addresses"] = json!([at, later]);
        let ready = json!({ "protocol_version": rpc::PROTOCOL_VERSION, "paths": paths });
        let greeted = || {
            Arc::new(Greeted {
                ready: ready.clone(),
                steady: true,
                ..Greeted::default()
            })
        };
        let public = data_encoding::BASE64.encode(&after.key());
        let (told, closing) = (watch::Sender::new(()), watch::Sender::new(false));
        let serve = |peer: Peer| {
            let (space, changed, closing) = (greeted(), told.subscribe(), closing.subscribe());
            async move { host::serve(&peer, space, changed, closing, Limits::default()).await }
        };
        gone.spawn(serve(before));
        tokio::spawn(serve(after));
        let folder = tempfile::tempdir().unwrap();
        let home = folder.path().join("home");
        let mut known = json!({ "name": "work", "key": public, "endpoint": public,
            "device_key": data_encoding::BASE64.encode(&key()) });
        let all = known.as_object_mut().unwrap();
        all.extend(paths.as_object().unwrap().clone());
        local::prepare_home(&home).unwrap();
        identity::write_private(
            &home.join(spaces::FILE),
            &json!({ "spaces": [known] }),
            true,
        )
        .unwrap();

        let mut over = spaces::connect(&*home, "work").await.unwrap();
        if what == "one says no" {
            let asked = first.asked();
            *first.door.0.lock().unwrap() = Some("blocked".into());
            first.cut.send_replace(());
            while first.asked() == asked {
                sleep(Duration::from_millis(20)).await;
            }
            sleep(SOON).await;
        }
        gone.shutdown_background();
        open.notify_one();
        // The library itself takes half a minute.
        let ended = timeout(SOON * 15, over.hear("nothing")).await;
        let ended = ended
            .unwrap_or_else(|_| panic!("{what}: it stays"))
            .map(drop);
        assert!(
            !matches!(ended, Err(LinkError::TurnedAway(_))),
            "{what}: {ended:?}"
        );
        let next = timeout(SOON * 5, spaces::connect(&*home, "work")).await;
        next.unwrap_or_else(|_| panic!("{what}: it takes long"))
            .unwrap();
    };
    tokio::join!(one("silent"), one("one says no"), one("none"));
}
