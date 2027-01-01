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
 * Source: https://github.com/apache/maka/blob/aefb39758f375844f7e1596a45becc546d7fd380/platform/remote-transport/src/peer.rs
 * Modified by Sei.
 */

//! This machine's end of the encrypted connections between a Space and its devices. A peer is known
//! by its public key alone. It is reached directly where that works, and else through a relay, which
//! passes on what it cannot read.
use crate::{
    local::LinkError,
    outside::{self, Known, Next},
};
use futures_util::StreamExt;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayProtocolVersion,
    RelayUrl, SecretKey, TransportAddr, Watcher,
    dns::DnsResolver,
    endpoint::{
        self, BindOpts, ConnectError, ConnectingError, ConnectionError, NetReportConfig,
        PortmapperConfig, QuicTransportConfig, ReadError, RecvStream, SendStream,
        TransportErrorCode, VarInt, WeakConnectionHandle, WriteError, presets,
    },
    tls::CaTlsConfig,
};
use sei_client_core::wire::{
    self, DIAL, HEAD_START, LISTEN, PATH_BEAT, PATH_IDLE, REFUSED, STRANGER, STREAM_WINDOW, WINDOW,
    may_go_elsewhere,
};
use sei_crypto::PublicKey;
use sei_types::error::{ErrorCode, SeiError};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock, Weak},
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Join, join},
    net::UdpSocket,
    sync::{Notify, watch},
    time::timeout,
};

/// Above what a device opens at once. How many may last is decided where they are served.
const MAX_STREAMS: u32 = 1024;
/// For how much of [`DIAL`] to go on looking after the relay said no.
const AFTER_REFUSAL: Duration = Duration::from_secs(3);
/// How long a relay that failed may take to do better, before it counts as one that does not answer.
const AFTER_FAILURE: Duration = Duration::from_secs(3);
/// How long to leave one alone that could not take a connection just then.
pub(crate) const PAUSE: Duration = Duration::from_millis(200);
/// How long to look who answers at one address.
const LOOK: Duration = Duration::from_millis(1_500);
/// How long to wait until the other side heard that this one leaves.
const GOODBYE: Duration = Duration::from_millis(500);
/// How long one piece may wait for a side that does not read.
const STALLED: Duration = Duration::from_secs(5);
/// How long the other side has for the last piece, and this side for what arrived before the end.
const LAST: Duration = Duration::from_secs(5);
const LEFT: Duration = Duration::from_millis(500);

/// How long the events of one change of the network take to end.
const SETTLE: Duration = Duration::from_secs(1);
/// How long those who come in wait at most for a Space that looks at its network.
const UNSURE: Duration = Duration::from_secs(2);
/// How long a peer that closes lets those finish who are just being let in.
const FINISH: Duration = Duration::from_millis(500);
/// Who tells a public address where the official relay cannot.
const STUN: &str = "stun.cloudflare.com:3478";
/// How often to look at the clocks.
const TICK: Duration = Duration::from_secs(2);
/// How long to leave a relay alone that blocked this side.
const BLOCKED: Duration = Duration::from_secs(60 * 60);

/// Why a connection was closed by whoever offers it, if not for good: for nothing that lasts.
const AGAIN: u32 = 0;
/// Why a stream was cut off.
const SLOW: u32 = 1;

/// What a connection is for. It is agreed on before anything else is said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// Nothing but using an invitation.
    Pair,
    /// An application or a command of a paired device.
    Client,
    /// A machine that runs Sessions for the Space.
    Worker,
}

impl Protocol {
    pub(crate) const ALL: [Self; 3] = [Self::Pair, Self::Client, Self::Worker];

    pub(crate) fn name(self) -> &'static [u8] {
        match self {
            Self::Pair => wire::PAIR,
            Self::Client => wire::CLIENT,
            Self::Worker => wire::WORKER,
        }
    }
}

/// What a stream is for, which decides who goes first when there is more to send than fits. It is
/// the first byte of the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Control = 0,
    Terminal = 1,
    /// Files, and watching.
    Bulk = 2,
}

impl Class {
    fn priority(self) -> i32 {
        -(self as i32)
    }
}

/// How the other side is reached now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    Lan,
    Tailscale,
    /// Directly, over the internet.
    Direct,
    Relay,
}

/// Whether an address belongs to this machine alone or to a private network.
pub fn private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || tailscale(v4.into())
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Whether an address is in the private network that Tailscale makes.
fn tailscale(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// What a direct connection to `ip` is called.
pub(crate) fn way(ip: IpAddr) -> Way {
    match ip {
        _ if tailscale(ip) => Way::Tailscale,
        _ if private(ip) => Way::Lan,
        _ => Way::Direct,
    }
}

/// A relay, and what lets this side in there.
#[derive(Clone, PartialEq, Eq)]
pub struct Relay {
    /// Its whole address, `https://` or `http://`.
    pub url: String,
    pub grant: Option<String>,
    /// The STUN server to ask for this side's public address, if the relay cannot tell it.
    pub stun: Option<String>,
}

impl Relay {
    /// Only for the official relay is somebody else asked.
    pub fn new(url: String, grant: Option<String>) -> Self {
        let stun = (url == crate::spaces::OFFICIAL).then(|| STUN.into());
        Self { url, grant, stun }
    }

    fn asks(&self) -> Option<(String, String)> {
        Some((self.stun.clone()?, self.url.clone()))
    }
}

/// How it goes with the relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayState {
    /// None is used.
    Off,
    Connecting,
    Connected,
    /// It does not let this side in, and says why. That can change without anything done here.
    Refused(String),
    /// It cannot be reached, or is no relay for this version, for this reason. It is tried again.
    Failed(String),
}

/// Where this side can be reached under one key, and from where it reaches others.
pub struct Peer {
    /// Replaced only by [`Peer::begin_anew`].
    endpoint: Mutex<Endpoint>,
    anew: tokio::sync::Mutex<()>,
    listen: Option<Vec<SocketAddr>>,
    /// For a device's key: the relay that was asked for, and the file that says who uses it.
    wanted: Option<Relay>,
    place: Option<PathBuf>,
    held: Mutex<Option<Arc<fs::File>>>,
    /// Those that [`Peer::connection`] made, for as long as anybody uses them.
    made: Mutex<Vec<(EndpointId, Protocol, Afar)>>,
    care: Arc<Care>,
}

/// What is looked after while an endpoint is open.
#[derive(Default)]
struct Care {
    /// The relay in use.
    relay: Mutex<Option<RelayConfig>>,
    /// Whether the endpoint was opened without it, or gave it up, until it may be asked again.
    away: watch::Sender<bool>,
    /// What the relay decided about this device without an end to it. This peer does not ask it again:
    /// another grant or another relay comes with another peer, and so does whoever tries anew.
    decided: OnceLock<String>,
    /// Where to ask for the public address, and the relay that this is for.
    stun: Mutex<Option<(String, String)>>,
    known: Mutex<Option<Known>>,
    /// The network may be another one.
    look: Notify,
    /// Told when a connection that was dialed has no direct way any more. Behind a router, as in a
    /// virtual machine, nothing else says at once that the network is another one.
    fell_back: watch::Sender<()>,
    /// Whether only a new endpoint finds out its address. One that others connect to is replaced by
    /// its owner, and any other one closes, which has the next call open another.
    outdated: watch::Sender<bool>,
    accepts: bool,
    guests: Arc<Guests>,
}

/// Those that a Space has let in at one relay.
#[derive(Default)]
pub(crate) struct Guests {
    here: Mutex<Here>,
    /// Told when one of them has no direct way any more.
    lost: watch::Sender<()>,
    /// Told when the last one left, if the Space waited for that to be opened anew.
    left: Notify,
    /// Whether it is being found out if it is to be opened anew.
    unsure: watch::Sender<bool>,
    /// How many are in a handshake.
    shaking: watch::Sender<usize>,
}

#[derive(Default)]
struct Here {
    /// How many there are, with those who are only coming in.
    count: usize,
    all: Vec<Arc<Afar>>,
    /// It is to be opened anew: whoever comes then finds the next one.
    shut: bool,
    waits: bool,
}

/// Who was here at a time, and how often each had answered by then.
struct Heard(Instant, Vec<(Arc<Afar>, Option<u64>)>);

impl Guests {
    /// Let one more in, which counts until the result is dropped.
    pub(crate) fn enter(self: &Arc<Self>) -> Option<Guest> {
        let mut here = self.here.lock().unwrap();
        if here.shut {
            return None;
        }
        here.count += 1;
        Some(Guest(self.clone(), None))
    }

    /// Wait until it is known whether it is opened anew. Whoever came in before that would keep it from
    /// that, and then nobody reaches it directly. Returns whether it is.
    pub(crate) async fn sure(&self) -> bool {
        let mut unsure = self.unsure.subscribe();
        let _ = timeout(UNSURE, unsure.wait_for(|unsure| !unsure)).await;
        self.here.lock().unwrap().shut
    }

    /// Note a handshake until the result is dropped.
    pub(crate) fn shakes(self: Arc<Self>) -> Shaking {
        self.shaking.send_modify(|all| *all += 1);
        Shaking(self)
    }

    /// Wait for the handshakes that have begun, but not for long. The library holds a port for 3 s
    /// more if one is broken off before the other side ever answered.
    pub(crate) async fn finish(&self) {
        let mut shaking = self.shaking.subscribe();
        let _ = timeout(FINISH, shaking.wait_for(|all| *all == 0)).await;
    }

    fn idle(&self) -> bool {
        self.here.lock().unwrap().count == 0
    }

    fn heard(&self) -> Heard {
        let here = self.here.lock().unwrap();
        let all = here.all.iter().map(|one| (one.clone(), one.answers()));
        Heard(Instant::now(), all.collect())
    }

    /// Let nobody in any more, unless somebody is here who came after `before` or answered since. Then
    /// `left` is told when nobody is here any more.
    async fn shut(&self, before: &Heard) -> bool {
        loop {
            {
                let mut here = self.here.lock().unwrap();
                let answers = |one: &Arc<Afar>| {
                    let known = before.1.iter().find(|(old, _)| Arc::ptr_eq(old, one));
                    one.answers() > known.and_then(|(_, answers)| *answers)
                };
                if here.count > here.all.len() || here.all.iter().any(answers) {
                    here.waits = true;
                    return false;
                }
                // Whoever is there speaks every [`PATH_BEAT`].
                if here.count == 0 || before.0.elapsed() >= LISTEN {
                    here.shut = true;
                    return true;
                }
            }
            tokio::time::sleep(PAUSE).await;
        }
    }
}

pub(crate) struct Shaking(Arc<Guests>);

impl Drop for Shaking {
    fn drop(&mut self) {
        self.0.shaking.send_modify(|all| *all -= 1);
    }
}

pub(crate) struct Guest(Arc<Guests>, Option<Arc<Afar>>);

impl Guest {
    /// Tell when this one has no direct way any more, and see whether it is still there.
    pub(crate) fn mind(&mut self, over: &Connection) {
        let seen = Arc::new(over.seen_from_afar());
        self.0.here.lock().unwrap().all.push(seen.clone());
        self.1 = Some(seen);
        let all = self.0.clone();
        when_it_falls_back(&over.inner, move || {
            all.lost.send_replace(());
        });
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        let mut here = self.0.here.lock().unwrap();
        here.count -= 1;
        if let Some(seen) = &self.1 {
            here.all.retain(|one| !Arc::ptr_eq(one, seen));
        }
        if here.count == 0 && std::mem::take(&mut here.waits) {
            self.0.left.notify_one();
        }
    }
}

impl Care {
    /// Whether `relay` is left alone now by the endpoint `id`.
    fn rests(&self, id: EndpointId, relay: &RelayConfig) -> bool {
        self.decided.get().is_some() || rests(id, relay).is_some()
    }

    /// Have the public address looked at when this connection falls back to the relay.
    fn mind(self: &Arc<Self>, over: &endpoint::Connection) {
        let care = self.clone();
        when_it_falls_back(over, move || {
            care.fell_back.send_replace(());
        });
    }
}

/// Tell each time that a connection has no direct way any more, only the relay.
fn when_it_falls_back(over: &endpoint::Connection, tell: impl Fn() + Send + 'static) {
    let mut events = over.path_events();
    let mut before = reported(over).is_some_and(|at| at.is_ip());
    let over = over.weak_handle();
    tokio::spawn(async move {
        while events.next().await.is_some() {
            let Some(over) = over.upgrade().filter(|over| over.close_reason().is_none()) else {
                return;
            };
            let direct = reported(&over).is_some_and(|at| at.is_ip());
            if before && !direct {
                tell();
            }
            before = direct;
        }
    });
}

/// What outlasts an endpoint: a device opens a new one each time that it tries again.
#[derive(Default)]
struct Past {
    /// Relays that are left alone, each with one grant. A Space can try another one under its key.
    rests: Vec<Rest>,
    /// For each relay, as a Space can have an endpoint at another one too: on which network, by the
    /// address there and the public one, an endpoint was opened anew last, and whether the one that
    /// follows from that is still to come.
    anew: HashMap<String, ((IpAddr, IpAddr), bool)>,
    /// Whether a public address was ever told.
    seen: bool,
}

struct Rest {
    relay: RelayConfig,
    why: String,
    until: SystemTime,
}

static PAST: LazyLock<Mutex<HashMap<EndpointId, Past>>> = LazyLock::new(Mutex::default);

/// Why `relay` is left alone now, if it is. Another grant can change its answer.
fn rests(key: EndpointId, relay: &RelayConfig) -> Option<String> {
    let past = PAST.lock().unwrap();
    let mut rests = past.get(&key)?.rests.iter();
    let rest = rests.find(|rest| rest.relay == *relay && SystemTime::now() < rest.until)?;
    Some(rest.why.clone())
}

/// What `relay` decided about this device a while ago, if that still counts.
pub(crate) fn decided_before(key: &[u8; 32], relay: &Relay) -> Option<String> {
    let relay = config(relay).ok()?;
    rests(SecretKey::from_bytes(key).public(), &relay).filter(|why| !may_go_elsewhere(why))
}

/// How it goes with `relay`. A refusal that lasts is remembered at once: a device that hears of it can
/// be gone in a moment, and open another endpoint.
fn answer(key: EndpointId, relay: &RelayConfig, told: &[endpoint::RelayStatus]) -> RelayState {
    if let Some(why) = rests(key, relay) {
        return RelayState::Refused(why);
    }
    let state = state(&relay.url, told);
    let now = SystemTime::now();
    if let RelayState::Refused(why) = &state
        && let Some(until) = until(why, now)
    {
        let rest = Rest {
            relay: relay.clone(),
            why: why.clone(),
            until,
        };
        let mut past = PAST.lock().unwrap();
        let rests = &mut past.entry(key).or_default().rests;
        rests.retain(|old| old.until > now && old.relay != *relay);
        rests.push(rest);
    }
    state
}

/// Until when a relay that refuses with `why` says the same again. For any other reason, such as a
/// Space that is not there, that can change at any time.
fn until(why: &str, now: SystemTime) -> Option<SystemTime> {
    let (word, more) = why.split_once(':').unwrap_or((why, ""));
    match word {
        "blocked" => Some(now + BLOCKED),
        "month-used-up" | "relay-used-up" | "share-used-up" => {
            let day = more.trim().strip_prefix("open again on ")?;
            let form = time::macros::format_description!("[year]-[month]-[day]");
            let day = time::Date::parse(day, form).ok()?;
            let day = SystemTime::from(day.midnight().assume_utc());
            // Whatever it says, it is asked again some time.
            let most = Duration::from_secs(32 * 24 * 60 * 60);
            (day > now).then(|| day.min(now + most))
        }
        _ => None,
    }
}

/// The peers of this process for a key of a device, one for each relay of its Space, and their hold on
/// the relays. One that is still saying goodbye leaves that to the next.
type Slot = Arc<tokio::sync::Mutex<(Vec<Weak<Peer>>, Weak<fs::File>)>>;
static PEERS: LazyLock<Mutex<HashMap<PublicKey, Slot>>> = LazyLock::new(Mutex::default);

type Turns = HashMap<(PublicKey, String), Weak<tokio::sync::Mutex<()>>>;
static TURNS: LazyLock<Mutex<Turns>> = LazyLock::new(Mutex::default);

pub(crate) fn public(key: &[u8; 32]) -> PublicKey {
    *SecretKey::from_bytes(key).public().as_bytes()
}

/// Wait until nobody else in this process does the same with this key of a device.
pub(crate) async fn turn(key: &[u8; 32], what: String) -> tokio::sync::OwnedMutexGuard<()> {
    let public = public(key);
    let turn = {
        let mut turns = TURNS.lock().unwrap();
        turns.retain(|_, turn| turn.strong_count() > 0);
        let known = turns.entry((public, what)).or_default();
        let turn = known.upgrade().unwrap_or_default();
        *known = Arc::downgrade(&turn);
        turn
    };
    turn.lock_owned().await
}

/// Say that this machine changed networks or woke up, to every peer that a device uses here. On a
/// phone nothing else notices.
pub async fn network_change() {
    let slots: Vec<Slot> = PEERS.lock().unwrap().values().cloned().collect();
    for slot in slots {
        let peers: Vec<_> = (slot.lock().await.0.iter().filter_map(Weak::upgrade)).collect();
        for peer in peers {
            peer.endpoint().network_change().await;
            peer.care.look.notify_one();
        }
    }
}

/// Whether the peer with the public key `host` answers at `at`.
pub(crate) async fn answers(host: &PublicKey, at: SocketAddr) -> bool {
    // By a key of nobody's: a stranger learns nothing, and the Space need not know it.
    let look = open(SecretKey::generate(), None, None, &Arc::default()).await;
    let (Ok(look), Ok(host)) = (look, EndpointId::from_bytes(host)) else {
        return false;
    };
    let to = EndpointAddr::new(host).with_ip_addr(at);
    let made = timeout(LOOK, look.connect(to, Protocol::Pair.name())).await;
    look.close().await;
    matches!(made, Ok(Ok(_)))
}

impl Peer {
    /// Open the peer that holds the private key `key`, with sockets at the addresses in `listen`, at
    /// most one of each family: none for a free port on every interface, an empty list for none at
    /// all, which leaves the relay only. Only a peer that `accepts` can be reached by others.
    ///
    /// A relay serves only the newest peer with a key, and tells the others nothing. So a device
    /// uses [`Peer::shared`], and a Space has one peer for each relay.
    pub async fn bind(
        key: &[u8; 32],
        listen: Option<&[SocketAddr]>,
        relay: Option<&Relay>,
        accepts: bool,
    ) -> Result<Self, LinkError> {
        let stun = relay.and_then(Relay::asks);
        Self::begin(key, listen, relay, stun, accepts).await
    }

    async fn begin(
        key: &[u8; 32],
        listen: Option<&[SocketAddr]>,
        relay: Option<&Relay>,
        stun: Option<(String, String)>,
        accepts: bool,
    ) -> Result<Self, LinkError> {
        let relay = relay.map(config).transpose()?;
        let care = Arc::new(Care {
            relay: Mutex::new(relay.clone()),
            stun: Mutex::new(stun),
            accepts,
            ..Care::default()
        });
        let endpoint = open(SecretKey::from_bytes(key), listen, relay, &care).await?;
        Ok(Self {
            care,
            endpoint: Mutex::new(endpoint),
            anew: tokio::sync::Mutex::default(),
            listen: listen.map(<[_]>::to_vec),
            wanted: None,
            place: None,
            held: Mutex::default(),
            made: Mutex::default(),
        })
    }

    pub(crate) fn endpoint(&self) -> Endpoint {
        self.endpoint.lock().unwrap().clone()
    }

    /// The one peer of this process for a device's key, opened if there is none. Asking for another
    /// relay, or for the same one with another grant, closes the one there was: a grant is only read
    /// when a connection to a relay begins.
    ///
    /// `folder` is where processes that hold the same key agree on which of them uses the relay. The
    /// others reach the Space on the local network and over Tailscale only.
    // shortcut: one process at a time through a relay, until one of them dials for the others.
    pub async fn shared(
        key: &[u8; 32],
        folder: Option<&Path>,
        relay: Option<Relay>,
    ) -> Result<Arc<Self>, LinkError> {
        Self::shared_among(key, folder, relay, &[]).await
    }

    /// The same for a Space that waits at all the relays in `among`. A peer at one of the others stays.
    pub(crate) async fn shared_among(
        key: &[u8; 32],
        folder: Option<&Path>,
        relay: Option<Relay>,
        among: &[Relay],
    ) -> Result<Arc<Self>, LinkError> {
        let public = public(key);
        // To open one can take seconds, and those at other relays do not wait for that.
        let at = relay.as_ref().map_or_else(String::new, |at| at.url.clone());
        let _turn = turn(key, format!("open {at}")).await;
        let slot = (PEERS.lock().unwrap().entry(public).or_default()).clone();
        {
            let mut slot = slot.lock().await;
            let (all, held) = &mut *slot;
            let (mut found, mut old) = (None, Vec::new());
            all.retain(|peer| {
                let Some(peer) = peer.upgrade().filter(|peer| !peer.endpoint().is_closed()) else {
                    return false;
                };
                let its = peer.wanted == relay;
                let stays = match its {
                    true => !peer.is_outdated(),
                    false => peer.wanted.as_ref().is_some_and(|at| among.contains(at)),
                };
                match stays {
                    true if its => found = Some(peer),
                    true => {}
                    false => old.push(peer),
                }
                stays
            });
            for peer in old {
                peer.close().await;
            }
            if let Some(peer) = found {
                peer.take_relay(held).await?;
                return Ok(peer);
            }
        }
        // The relay comes a little later, but only before there is a socket can its port be asked for.
        let stun = relay.as_ref().and_then(Relay::asks);
        let mut peer = Self::begin(key, None, None, stun, false).await?;
        peer.wanted = relay;
        peer.place = folder.map(|folder| {
            let name = data_encoding::HEXLOWER.encode(&public);
            folder.join(format!("relay-{name}.lock"))
        });
        let mut slot = slot.lock().await;
        let (all, held) = &mut *slot;
        peer.take_relay(held).await?;
        let peer = Arc::new(peer);
        all.push(Arc::downgrade(&peer));
        Ok(peer)
    }

    /// The connection to `host` that this process has already, through whichever of these relays.
    pub(crate) async fn standing(
        key: &[u8; 32],
        among: &[Relay],
        host: &PublicKey,
        protocol: Protocol,
    ) -> Option<Connection> {
        let public = public(key);
        let slot = PEERS.lock().unwrap().get(&public).cloned()?;
        let slot = slot.lock().await;
        let mut all = slot.0.iter().filter_map(Weak::upgrade);
        all.find_map(|peer| {
            let fits = (peer.wanted.as_ref()).map_or(among.is_empty(), |at| among.contains(at));
            peer.found(host, protocol).filter(|_| fits)
        })
    }

    /// Use the relay that was asked for, unless another process does. `before` is this one's hold on it.
    async fn take_relay(&self, before: &mut Weak<fs::File>) -> Result<(), LinkError> {
        let Some(wanted) = &self.wanted else {
            return Ok(());
        };
        if self.care.relay.lock().unwrap().is_some() {
            return Ok(());
        }
        if let Some(place) = &self.place {
            let file = match before.upgrade() {
                Some(file) => file,
                None => {
                    let mut options = fs::OpenOptions::new();
                    let options = sei_os::fs::private(options.create(true).write(true));
                    let file = options.open(place)?;
                    match file.try_lock() {
                        Ok(()) => Arc::new(file),
                        Err(fs::TryLockError::WouldBlock) => return Ok(()),
                        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
                    }
                }
            };
            *before = Arc::downgrade(&file);
            *self.held.lock().unwrap() = Some(file);
        }
        self.add_relay(wanted).await
    }

    /// The relay that this peer is for.
    pub(crate) fn wanted(&self) -> Option<&Relay> {
        self.wanted.as_ref()
    }

    /// Whether another process uses the relay that this peer should.
    pub(crate) fn relay_taken(&self) -> bool {
        self.wanted.is_some() && self.care.relay.lock().unwrap().is_none()
    }

    /// Use a relay from now on, on a peer that has none. Its direct connections go on. Any other
    /// change of relay or grant needs a new peer.
    pub async fn add_relay(&self, relay: &Relay) -> Result<(), LinkError> {
        let config = config(relay)?;
        let endpoint = self.endpoint();
        {
            let mut used = self.care.relay.lock().unwrap();
            if used.is_some() {
                let why = "this peer has a relay already";
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, why).into());
            }
            *used = Some(config.clone());
        }
        *self.care.stun.lock().unwrap() = relay.asks();
        if rests(endpoint.id(), &config).is_none() {
            let url = config.url.clone();
            endpoint.insert_relay(url, Arc::new(config)).await;
        } else {
            self.care.away.send_replace(true);
        }
        Ok(())
    }

    /// Wait until its public address can only be found out with a new peer in its place.
    pub async fn outdated(&self) {
        let mut told = self.care.outdated.subscribe();
        let _ = told.wait_for(|outdated| *outdated).await;
    }

    /// Told from now on when a device that is served here has no direct way any more.
    pub fn lost_ways(&self) -> watch::Receiver<()> {
        self.care.guests.lost.subscribe()
    }

    /// Have the owner open this one anew, if nobody is here. From then on it lets nobody in. Otherwise
    /// it only looks for its public address again.
    pub fn renew_if_idle(&self) {
        let mut here = self.care.guests.here.lock().unwrap();
        if here.count == 0 {
            here.shut = true;
            self.care.outdated.send_replace(true);
        } else {
            self.care.fell_back.send_replace(());
        }
    }

    pub(crate) fn guests(&self) -> Arc<Guests> {
        self.care.guests.clone()
    }

    pub fn is_outdated(&self) -> bool {
        *self.care.outdated.borrow()
    }

    pub fn key(&self) -> PublicKey {
        *self.endpoint().id().as_bytes()
    }

    /// Where it can be reached directly, as far as that is known by now: at first only on the
    /// interfaces of this machine.
    pub async fn addresses(&self) -> Vec<SocketAddr> {
        let mut told = self.endpoint().watch_addr();
        let known = async {
            let mut now = told.get();
            while now.ip_addrs().next().is_none() {
                let Ok(next) = told.updated().await else {
                    break;
                };
                now = next;
            }
            now
        };
        let known = timeout(Duration::from_secs(1), known).await;
        known.map_or(Vec::new(), |at| at.ip_addrs().copied().collect())
    }

    /// How it goes with the relay now. Whether a Space is connected is for its connections to say:
    /// they go on for a while without a relay.
    pub fn relay(&self) -> RelayState {
        let relay = self.care.relay.lock().unwrap().clone();
        relay.map_or(RelayState::Off, |relay| {
            if let Some(why) = self.care.decided.get() {
                return RelayState::Refused(why.clone());
            }
            let endpoint = self.endpoint();
            answer(endpoint.id(), &relay, &endpoint.home_relay_status().get())
        })
    }

    /// Wait until the relay let this side in, or did not. One that fails has a little time to do
    /// better.
    pub async fn relay_answer(&self) -> RelayState {
        let mut told = self.endpoint().home_relay_status();
        // One that fails every probe is never tried further.
        let end = tokio::time::sleep(DIAL);
        tokio::pin!(end);
        let mut failed = None;
        loop {
            match self.relay() {
                RelayState::Connecting => {}
                RelayState::Failed(why) => {
                    if failed.replace(why).is_none() {
                        let soon = tokio::time::Instant::now() + AFTER_FAILURE;
                        let sooner = end.deadline().min(soon);
                        end.as_mut().reset(sooner);
                    }
                }
                settled => return settled,
            }
            let closed = tokio::select! {
                told = told.updated() => told.is_err(),
                () = &mut end => true,
            };
            if closed {
                return RelayState::Failed(failed.unwrap_or_else(|| "no answer in time".into()));
            }
        }
    }

    /// The connection to `host` that there is, or a new one as [`Peer::dial`] makes it. One that cannot
    /// take it just then is asked again for a while.
    pub async fn connection(
        self: &Arc<Self>,
        host: &PublicKey,
        direct: &[SocketAddr],
        protocol: Protocol,
    ) -> Result<Connection, LinkError> {
        if let Some(found) = self.found(host, protocol) {
            return Ok(found);
        }
        let new = self.find(host, direct, protocol, true).await?;
        // Nobody waited for a dial that may come to nothing. The first that arrived is used by all.
        if let Some(found) = self.found(host, protocol) {
            return Ok(found);
        }
        self.keep(&new);
        Ok(new)
    }

    /// Whoever wants a connection there from now on gets this one.
    pub(crate) fn keep(&self, new: &Connection) {
        let mut made = self.made.lock().unwrap();
        made.push((new.inner.remote_id(), new.protocol, new.seen_from_afar()));
    }

    /// A connection that does nothing by itself, to see whether it leads there. Nobody else uses it.
    pub(crate) async fn probe(
        self: &Arc<Self>,
        host: &PublicKey,
        direct: &[SocketAddr],
    ) -> Result<Connection, LinkError> {
        self.find(host, direct, Protocol::Pair, true).await
    }

    /// Only a candidate offers the Space a unidirectional stream. The Space finishes it once
    /// access is confirmed. Older Spaces never do, so the working connection stays in use.
    /// No Worker requests are answered until the caller takes this connection.
    pub(crate) async fn candidate(
        self: &Arc<Self>,
        host: &PublicKey,
        protocol: Protocol,
    ) -> Result<Connection, LinkError> {
        let new = self.find(host, &[], protocol, true).await?;
        new.becomes_direct().await;
        new.inner.set_max_concurrent_uni_streams(1u32.into());
        let mut admitted = new.inner.accept_uni().await.map_err(|e| new.lost(&e))?;
        admitted
            .read_to_end(0)
            .await
            .map_err(|_| LinkError::Unreachable("the Space did not confirm access".into()))?;
        Ok(new)
    }

    fn found(self: &Arc<Self>, host: &PublicKey, protocol: Protocol) -> Option<Connection> {
        let mut made = self.made.lock().unwrap();
        made.retain(|(.., one)| one.answers().is_some());
        let mut fits = made
            .iter()
            .filter(|(to, what, _)| to.as_bytes() == host && *what == protocol);
        let Afar(inner, decided) = &fits.next()?.2;
        Some(Connection {
            inner: inner.upgrade()?,
            protocol,
            peer: Some(self.clone()),
            decided: decided.clone(),
        })
    }

    /// Connect to the peer with the public key `host`, at the addresses it is known by and through
    /// this peer's relay, whichever works. The connection moves to a better way by itself.
    pub async fn dial(
        self: &Arc<Self>,
        host: &PublicKey,
        direct: &[SocketAddr],
        protocol: Protocol,
    ) -> Result<Connection, LinkError> {
        self.find(host, direct, protocol, false).await
    }

    pub(crate) async fn find(
        self: &Arc<Self>,
        host: &PublicKey,
        direct: &[SocketAddr],
        protocol: Protocol,
        patient: bool,
    ) -> Result<Connection, LinkError> {
        let host = EndpointId::from_bytes(host)
            .map_err(|e| LinkError::Io(io::Error::new(io::ErrorKind::InvalidData, e)))?;
        let used = self.endpoint();
        let mut made = self.reach(host, direct, protocol, patient).await;
        if let Err(LinkError::Refused(e)) = &made
            && e.code == ErrorCode::FingerprintMismatch
            && let Some(right) = self.begin_anew(&used, host, direct).await?
            // That a stranger answered tells more than that nobody did.
            && let Ok(found) = self.reach(host, &right, protocol, patient).await
        {
            made = Ok(found);
        }
        let inner = made.map_err(|e| match e {
            LinkError::Unreachable(why) if self.relay_taken() => LinkError::Unreachable(format!(
                "{why}. Another `sei` on this computer is using the relay for this Space, so this \
                 one looked on the local network and Tailscale only. Try again when that one ended"
            )),
            e => e,
        })?;
        self.care.mind(&inner);
        Ok(Connection {
            inner,
            protocol,
            peer: Some(self.clone()),
            decided: Arc::default(),
        })
    }

    /// An address can lead to somebody else by now: a local network gave it out again, or each
    /// machine has it for itself, like that of the bridge to its containers. The first answer from
    /// there ends the whole attempt, and the endpoint `used` would try it again for a minute. So see
    /// where the right one answers, and go on with a new endpoint. `None` if no other way is left.
    ///
    /// No connection is lost: while there is one to `host`, only its own way is used.
    async fn begin_anew(
        &self,
        used: &Endpoint,
        host: EndpointId,
        direct: &[SocketAddr],
    ) -> Result<Option<Vec<SocketAddr>>, LinkError> {
        let host = host.as_bytes();
        let looks = direct
            .iter()
            .map(|at| async move { answers(host, *at).await.then_some(*at) });
        let right = futures_util::future::join_all(looks).await;
        let right: Vec<_> = right.into_iter().flatten().collect();
        let relay = self.care.relay.lock().unwrap().clone();
        // Whoever serves others must not vanish under them.
        if self.care.accepts || (right.is_empty() && relay.is_none()) {
            return Ok(None);
        }
        let _one = self.anew.lock().await;
        // Unless another call did it, or the peer was closed.
        if !used.is_closed() {
            used.close().await;
            let key = used.secret_key().clone();
            let new = open(key, self.listen.as_deref(), relay, &self.care).await?;
            *self.endpoint.lock().unwrap() = new;
        }
        Ok(Some(right))
    }

    async fn reach(
        &self,
        host: EndpointId,
        direct: &[SocketAddr],
        protocol: Protocol,
        patient: bool,
    ) -> Result<endpoint::Connection, LinkError> {
        let relay = self.care.relay.lock().unwrap().clone();
        // To name one that is left alone would have it asked again.
        let relay = relay.filter(|relay| !self.care.rests(self.endpoint().id(), relay));
        let relay = relay.map(|relay| TransportAddr::Relay(relay.url));
        let direct_ways = direct.iter().copied().map(TransportAddr::Ip);
        let ways: Vec<_> = direct_ways.chain(relay).collect();
        if ways.is_empty() {
            if let RelayState::Refused(why) = self.relay() {
                return Err(turned_away(&why));
            }
            let none = "no address of the Space is known here";
            return Err(LinkError::Unreachable(none.into()));
        }
        let endpoint = self.endpoint();
        let mut told = endpoint.home_relay_status();
        let to = EndpointAddr::new(host).with_addrs(ways);
        let busy = Mutex::new(None);
        let dial = async {
            loop {
                match endpoint.connect(to.clone(), protocol.name()).await {
                    Err(e) if patient && not_now(&e) => {
                        *busy.lock().unwrap() = Some(e);
                        tokio::time::sleep(PAUSE).await;
                    }
                    made => return made,
                }
            }
        };
        tokio::pin!(dial);
        let end = tokio::time::sleep(DIAL);
        tokio::pin!(end);
        // It goes on trying in silence at a relay that said no.
        let mut refusal = None;
        loop {
            if refusal.is_none()
                && let RelayState::Refused(why) = self.relay()
            {
                if direct.is_empty() {
                    return Err(turned_away(&why));
                }
                refusal = Some(why);
                let soon = tokio::time::Instant::now() + AFTER_REFUSAL;
                let sooner = end.deadline().min(soon);
                end.as_mut().reset(sooner);
            }
            tokio::select! {
                biased;
                made = &mut dial => return made.map_err(|e| match (e, &refusal) {
                    (e, Some(why)) if timed_out(&e) => turned_away(why),
                    (e, _) => not_made(e),
                }),
                () = &mut end => return Err(match refusal {
                    Some(why) => turned_away(&why),
                    None => busy.lock().unwrap().take().map_or_else(late, not_made),
                }),
                Ok(_) = told.updated() => {}
            }
        }
    }

    pub(crate) async fn accept(&self) -> Option<endpoint::Incoming> {
        self.endpoint().accept().await
    }

    /// End all its connections, and give the others time to hear of it.
    pub async fn close(&self) {
        let _one = self.anew.lock().await;
        self.care.guests.finish().await;
        self.endpoint().close().await;
        self.held.lock().unwrap().take();
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let (endpoint, held) = (self.endpoint(), self.held.get_mut().unwrap().take());
        if let Ok(runtime) = tokio::runtime::Handle::try_current()
            && !endpoint.is_closed()
        {
            runtime.spawn(async move {
                endpoint.close().await;
                drop(held);
            });
        }
    }
}

async fn open(
    key: SecretKey,
    listen: Option<&[SocketAddr]>,
    relay: Option<RelayConfig>,
    care: &Arc<Care>,
) -> Result<Endpoint, LinkError> {
    let id = key.public();
    let asked = relay.is_some();
    let relay = relay.filter(|relay| !care.rests(id, relay));
    care.away.send_replace(asked && relay.is_none());
    let stun = care.stun.lock().unwrap().clone();
    let stun = stun.filter(|_| listen.is_none_or(|all| all.iter().any(SocketAddr::is_ipv4)));
    // One that is opened anew for its address is not opened for that again, and the network that it is
    // on can have just come up.
    let follows = stun.as_ref().is_some_and(|(_, relay)| {
        let past = PAST.lock().unwrap();
        let last = past.get(&id).and_then(|past| past.anew.get(relay));
        last.is_some_and(|(_, follows)| *follows)
    });
    let answered = PAST.lock().unwrap().get(&id).is_some_and(|past| past.seen);
    let patience = match (follows, answered) {
        (true, _) => outside::LATER,
        (_, true) => outside::AGAIN,
        _ => outside::AT_START,
    };
    let known = match &stun {
        Some((server, _)) => find_out(listen, server, patience).await?,
        None => None,
    };
    if known.is_some() {
        PAST.lock().unwrap().entry(id).or_default().seen = true;
    }
    let asked = known.map(|(_, at)| {
        // The port that was asked for, also where any would do.
        let mut listen =
            listen.map_or_else(|| vec![at, (Ipv6Addr::UNSPECIFIED, 0).into()], Vec::from);
        if let Some(first) = listen.iter_mut().find(|at| at.is_ipv4()) {
            *first = at;
        }
        listen
    });
    let listen = asked.as_deref().or(listen);
    let known = known.map(|(known, _)| known);
    *care.known.lock().unwrap() = known;
    let roots = tokio::task::spawn_blocking(trust).await;
    let transport = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_STREAMS))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .stream_receive_window(VarInt::from_u32(STREAM_WINDOW))
        .receive_window(VarInt::from_u32(WINDOW))
        .default_path_max_idle_timeout(PATH_IDLE)
        .default_path_keep_alive_interval(PATH_BEAT);
    let mut net_report = NetReportConfig::default();
    // It would ask port 80 of the relay's machine.
    net_report.captive_portal_check = false;
    // Empty, not disabled, without a relay: one can be added later only then.
    let map: RelayMap = relay.into_iter().collect();
    let its = care.clone();
    let shut = Arc::new(move |name: &str| {
        let relay = its.relay.lock().unwrap().clone();
        relay.is_some_and(|relay| relay.url.host_str() == Some(name) && its.rests(id, &relay))
    });
    let mut builder = Endpoint::builder(presets::Minimal)
        .transport_config(transport.build())
        .secret_key(key)
        .relay_mode(RelayMode::Custom(map))
        // An earlier one lets a relay pass this side's signature on to another relay.
        .min_relay_protocol_version(RelayProtocolVersion::V3)
        .portmapper_config(PortmapperConfig::Disabled)
        .net_report_config(net_report)
        .ca_tls_config(roots.map_err(io::Error::other)?)
        .dns_resolver(DnsResolver::custom(crate::dns::SystemResolver::new(shut)));
    if care.accepts {
        builder = builder.alpns(Protocol::ALL.map(|p| p.name().to_vec()).into());
    }
    if let Some(known) = known {
        builder = builder.external_addr(known.at);
    }
    if let Some(listen) = listen {
        builder = builder.clear_ip_transports();
        for at in listen {
            // Not every machine has IPv6.
            let needed = at.is_ipv4() || listen.iter().all(SocketAddr::is_ipv6);
            builder = builder
                .bind_addr_with_opts(*at, BindOpts::default().set_is_required(needed))
                .map_err(|e| LinkError::Unreachable(e.to_string()))?;
        }
    }
    let endpoint = (builder.bind().await).map_err(|e| LinkError::Io(io::Error::other(e)))?;
    // Only now: one that could not be opened leaves that to the next.
    if follows
        && let Some((_, relay)) = &stun
        && let Some(past) = PAST.lock().unwrap().get_mut(&id)
        && let Some((_, follows)) = past.anew.get_mut(relay)
    {
        *follows = false;
    }
    tokio::spawn(look_after(endpoint.clone(), care.clone()));
    Ok(endpoint)
}

/// The public address of the first of the sockets to come, and where that one is to be. A port that is
/// still in use is an error here too: a moment later it could be free, and nobody would have asked.
async fn find_out(
    listen: Option<&[SocketAddr]>,
    server: &str,
    patience: Duration,
) -> io::Result<Option<(Known, SocketAddr)>> {
    let any = [(Ipv4Addr::UNSPECIFIED, 0).into()];
    let mut all = listen.unwrap_or(&any).iter();
    let Some(at) = all.find(|at| at.is_ipv4()) else {
        return Ok(None);
    };
    let socket = UdpSocket::bind(at).await?;
    let at = SocketAddr::new(at.ip(), socket.local_addr()?.port());
    let seen = outside::ask(socket, server, patience).await;
    Ok(seen.map(|seen| {
        let from = seen.from.ip();
        (Known { from, at: seen.at }, at)
    }))
}

/// What this machine trusts, and the usual authorities: a phone does not tell a library which it
/// trusts.
fn trust() -> CaTlsConfig {
    CaTlsConfig::embedded().with_extra_roots(rustls_native_certs::load_native_certs().certs)
}

fn config(relay: &Relay) -> Result<RelayConfig, LinkError> {
    // Neither the address nor the parser's message: a grant could be in them.
    let wrong = || LinkError::Unreachable("the relay's address is not valid".into());
    let url: RelayUrl = relay.url.parse().map_err(|_| wrong())?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        return Err(wrong());
    }
    let secure = url.scheme() == "https";
    let mut config = RelayConfig::from(url);
    if !secure || relay.stun.is_some() {
        // A relay tells a peer its public address only with a certificate. Of one that cannot tell it
        // at all, the library waits 3 s for the answer before it connects.
        config.quic = None;
    }
    Ok(match &relay.grant {
        Some(grant) => config.with_auth_token(grant.clone()),
        None => config,
    })
}

/// What somebody else said, on its way to a terminal.
fn plain(said: &str) -> String {
    said.chars().filter(|c| !c.is_control()).take(200).collect()
}

fn state(relay: &RelayUrl, told: &[endpoint::RelayStatus]) -> RelayState {
    let Some(status) = told.iter().find(|status| status.url() == relay) else {
        return RelayState::Connecting;
    };
    if status.is_connected() {
        RelayState::Connected
    } else if let Some(why) = status.auth_denied_reason() {
        RelayState::Refused(plain(why))
    } else if let Some(why) = status.last_error() {
        RelayState::Failed(plain(&format!("{why:#}")))
    } else {
        RelayState::Connecting
    }
}

/// Whether the machine slept between two looks at its clocks, `tick` apart. Which of the two goes on
/// meanwhile is different on each system.
fn slept(wall: (SystemTime, SystemTime), mono: (Instant, Instant), tick: Duration) -> bool {
    let most = tick + Duration::from_secs(4);
    wall.1
        .duration_since(wall.0)
        .is_ok_and(|passed| passed > most)
        || mono.1.saturating_duration_since(mono.0) > most
}

/// Keep an endpoint reachable: its addresses and ways are old after a sleep or on another network,
/// and a relay that said until when it refuses is not asked before.
async fn look_after(endpoint: Endpoint, care: Arc<Care>) {
    let watch = async {
        let mut addresses = endpoint.watch_addr();
        let mut relays = endpoint.home_relay_status();
        let mut away = care.away.subscribe();
        let mut fell_back = care.fell_back.subscribe();
        let mut guests_lost = care.guests.lost.subscribe();
        let mut last = (SystemTime::now(), Instant::now());
        // Whether it is connected to the relay, and whether it ever was.
        let (mut has, mut had) = (false, false);
        loop {
            // On a phone the system tells the application, and each look at the clock costs power.
            let ticks =
                *away.borrow_and_update() || !cfg!(any(target_os = "android", target_os = "ios"));
            let (mut lost, mut left) = (false, false);
            let look = tokio::select! {
                () = care.look.notified() => true,
                () = care.guests.left.notified() => {
                    (lost, left) = (true, true);
                    true
                }
                Ok(()) = fell_back.changed() => {
                    lost = true;
                    true
                }
                Ok(()) = guests_lost.changed() => {
                    lost = true;
                    true
                }
                Ok(_) = addresses.updated() => true,
                Ok(_) = relays.updated() => false,
                Ok(()) = away.changed() => false,
                () = tokio::time::sleep(TICK), if ticks => {
                    let now = (SystemTime::now(), Instant::now());
                    let slept = slept((last.0, now.0), (last.1, now.1), TICK);
                    if slept {
                        endpoint.network_change().await;
                    }
                    slept
                }
            };
            last = (SystemTime::now(), Instant::now());
            let told = relays.get();
            leave_alone(&endpoint, &care, &told).await;
            let before = std::mem::replace(
                &mut has,
                told.iter().any(endpoint::RelayStatus::is_connected),
            );
            let arrived = has && !before;
            // The first time says nothing about an address that is known.
            let returned = arrived && had;
            had |= has;
            if look || returned || (arrived && care.known.lock().unwrap().is_none()) {
                let unasked = care.known.lock().unwrap().is_none();
                let asks = care.stun.lock().unwrap().is_some();
                // Where nobody ever told an address, nothing is to be waited for.
                let told = PAST
                    .lock()
                    .unwrap()
                    .get(&endpoint.id())
                    .is_some_and(|p| p.seen);
                let unsure = asks && told && (lost || returned || unasked);
                care.guests.unsure.send_replace(unsure);
                let heard = care.guests.heard();
                // A relay that answers again shows that the network is there, and nobody else has
                // anything to lose.
                if !arrived || !care.accepts || !care.guests.idle() {
                    tokio::time::sleep(SETTLE).await;
                }
                // All connections lose their ways to one change, and that is looked at once.
                lost |= fell_back.borrow_and_update().has_changed();
                lost |= guests_lost.borrow_and_update().has_changed();
                // The library would notice only at its next ping that this link is dead as well.
                let stuck = lost && has && !returned && !left;
                find_again(&endpoint, &care, returned || lost, stuck, &heard).await;
                care.guests.unsure.send_replace(false);
                last = (SystemTime::now(), Instant::now());
            }
        }
    };
    // At once, also while the other one waits for the network to settle.
    let hear = async {
        let mut relays = endpoint.home_relay_status();
        let mut wait = Duration::from_secs(1);
        loop {
            let relay = care.relay.lock().unwrap().clone();
            if let Some(relay) = relay {
                answer(endpoint.id(), &relay, &relays.get());
            }
            // The library says nothing about a relay, a refusal included, before its probe has found it.
            // It can lose what it found first, and probes again only after 20 s, or if it is told of one.
            let found = !relays.get().is_empty();
            tokio::select! {
                told = relays.updated() => if told.is_err() {
                    std::future::pending::<()>().await;
                },
                () = tokio::time::sleep(wait), if !found && wait < DIAL => {
                    wait *= 2;
                    let relay = care.relay.lock().unwrap().clone();
                    if let Some(relay) = relay.filter(|_| !*care.away.borrow()) {
                        endpoint.insert_relay(relay.url.clone(), Arc::new(relay)).await;
                    }
                }
            }
        }
    };
    tokio::select! {
        () = endpoint.closed() => {}
        () = watch => {}
        () = hear => {}
    }
}

/// Give the relay up if it said until when it refuses, and take it back then. A device gives it up for
/// good if it decided something else about it. The direct ways stay.
/// The library asks a relay that it lost for one more minute, so its name is not looked up either.
// shortcut: a relay that is given by its IP address is asked for that minute.
async fn leave_alone(endpoint: &Endpoint, care: &Care, told: &[endpoint::RelayStatus]) {
    let id = endpoint.id();
    let Some(relay) = care.relay.lock().unwrap().clone() else {
        return;
    };
    if *care.away.borrow() {
        if !care.rests(id, &relay) {
            let url = relay.url.clone();
            endpoint.insert_relay(url, Arc::new(relay)).await;
            care.away.send_replace(false);
        }
        return;
    }
    if let RelayState::Refused(why) = answer(id, &relay, told)
        && !care.accepts
        && !may_go_elsewhere(&why)
        && rests(id, &relay).is_none()
    {
        let _ = care.decided.set(why);
    }
    if care.rests(id, &relay) {
        care.away.send_replace(true);
        endpoint.remove_relay(&relay.url).await;
    }
}

/// See whether the endpoint has another public address by now. Without an answer all stays. `stuck` is
/// whether its link to the relay is still the one from before. A Space that has to be opened anew waits
/// for that until nobody is there who has answered since it `heard` them.
async fn find_again(endpoint: &Endpoint, care: &Care, lost: bool, stuck: bool, heard: &Heard) {
    let sockets = endpoint.bound_sockets();
    let stun = care.stun.lock().unwrap().clone();
    let relay = care.relay.lock().unwrap().clone();
    let left = *care.away.borrow();
    if let (true, false, None, Some(relay)) = (lost, left, &stun, relay) {
        // The library asks this relay, but only each 20 s or more, or at once if it is told of one.
        endpoint
            .insert_relay(relay.url.clone(), Arc::new(relay))
            .await;
        return;
    }
    let own = sockets.iter().find(|at| at.is_ipv4());
    let (Some(own), Some((server, relay))) = (own, stun) else {
        return;
    };
    let Ok(socket) = UdpSocket::bind((own.ip(), 0)).await else {
        return;
    };
    let Some(seen) = outside::ask(socket, &server, outside::LATER).await else {
        return;
    };
    let (known, from) = (*care.known.lock().unwrap(), seen.from.ip());
    let id = endpoint.id();
    PAST.lock().unwrap().entry(id).or_default().seen = true;
    // In a virtual machine its own address is the same on each network.
    let here = (from, seen.at.ip());
    let tried = {
        let past = PAST.lock().unwrap();
        let last = past.get(&id).and_then(|past| past.anew.get(&relay));
        last.is_some_and(|(network, _)| *network == here)
    };
    let mut next = outside::next(known, seen, own.port(), lost, tried);
    // No link outlasts the public address that it went through. If this machine's own address is
    // another one too, the library sees to that itself.
    let stuck = stuck && known.is_some_and(|known| known.from == from);
    match next {
        Next::Say(_) if stuck && care.guests.shut(heard).await => next = Next::Anew,
        Next::Anew if !care.guests.shut(heard).await => next = Next::Stay,
        _ => {}
    }
    match next {
        Next::Stay => {}
        Next::Say(at) => {
            if let Some(old) = known {
                endpoint.remove_external_addr(&old.at).await;
            }
            endpoint.add_external_addr(at).await;
            *care.known.lock().unwrap() = Some(Known { from, at });
        }
        Next::Anew => {
            {
                let mut past = PAST.lock().unwrap();
                let past = past.entry(id).or_default();
                past.anew.insert(relay, (here, true));
            }
            care.outdated.send_replace(true);
            if !care.accepts {
                // By itself, as whoever looks after it ends with it.
                let endpoint = endpoint.clone();
                tokio::spawn(async move { endpoint.close().await });
            }
        }
    }
}

/// Open paths can include backups. Only a selected path can justify using a connection
/// after a refusal, or replacing a working connection.
fn active_path(mut paths: impl Iterator<Item = (bool, TransportAddr)>) -> Option<TransportAddr> {
    paths.find_map(|(selected, at)| selected.then_some(at))
}

fn active(paths: &endpoint::PathList<'_>) -> Option<TransportAddr> {
    active_path(
        paths
            .iter()
            .map(|p| (p.is_selected(), p.remote_addr().clone())),
    )
}

/// A best estimate for reporting and network change hints, never for admission.
fn reported(over: &endpoint::Connection) -> Option<TransportAddr> {
    let paths = over.paths();
    let path = (paths.iter().find(|path| path.is_selected())).or_else(|| paths.iter().next())?;
    Some(path.remote_addr().clone())
}

/// A connection to a peer that has proved to hold its key.
#[derive(Clone)]
pub struct Connection {
    inner: endpoint::Connection,
    protocol: Protocol,
    /// Kept as long as what goes through it.
    peer: Option<Arc<Peer>>,
    decided: Decided,
}

/// What a relay said, if this side ended the connection for that.
type Decided = Arc<OnceLock<String>>;

/// Bytes in both directions, one of many on a connection.
pub type Stream = Join<RecvStream, SendStream>;

impl Connection {
    /// One that was let in.
    pub(crate) fn accepted(inner: endpoint::Connection) -> Option<Self> {
        let protocol = (Protocol::ALL.into_iter()).find(|p| p.name() == inner.alpn())?;
        Some(Self {
            inner,
            protocol,
            peer: None,
            decided: Arc::default(),
        })
    }

    /// The public key that the other side holds.
    pub fn peer(&self) -> PublicKey {
        *self.inner.remote_id().as_bytes()
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// How it goes now. It can change at any time.
    pub fn way(&self) -> Option<Way> {
        Some(match reported(&self.inner)? {
            TransportAddr::Ip(at) => way(at.ip()),
            _ => Way::Relay,
        })
    }

    /// Open a stream. The other side hears of it with the first bytes, which are sent at once.
    pub async fn open(&self, class: Class) -> Result<Stream, LinkError> {
        let opened = timeout(DIAL, self.inner.open_bi()).await;
        let (mut send, recv) = opened.map_err(|_| late())?.map_err(|e| self.lost(&e))?;
        let _ = send.set_priority(class.priority());
        (send.write_all(&[class as u8]).await).map_err(|e| self.not_written(e))?;
        Ok(join(recv, send))
    }

    /// The stream that the other side opens within `patience`, for an exchange on one alone.
    pub async fn accept(&self, patience: Duration) -> Option<(Class, Stream)> {
        classed(timeout(patience, self.next()).await.ok()??).await
    }

    /// The next stream that the other side opened, not yet with its class.
    pub(crate) async fn next(&self) -> Option<(SendStream, RecvStream)> {
        self.inner.accept_bi().await.ok()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.close_reason().is_some()
    }

    /// Whether both are handles to one connection.
    pub fn is(&self, other: &Self) -> bool {
        self.inner.stable_id() == other.inner.stable_id()
    }

    /// Wait until it ended, and say why.
    pub async fn closed(&self) -> LinkError {
        self.lost(&self.inner.closed().await)
    }

    /// This side of it, if this side made it.
    pub(crate) fn through(&self) -> Option<&Arc<Peer>> {
        self.peer.as_ref()
    }

    /// What the relay decided about this device, also if the connection ended for another reason.
    pub fn turned_away(&self) -> Option<LinkError> {
        let why = crate::route::decision(self.peer.as_ref()?)?;
        Some(turned_away(&why))
    }

    fn lost(&self, e: &ConnectionError) -> LinkError {
        match (e, self.decided.get()) {
            (ConnectionError::LocallyClosed, Some(why)) => turned_away(why),
            _ => lost(e),
        }
    }

    /// Acknowledge a candidate only after the Space has checked access.
    pub(crate) async fn confirm_access(&self) {
        if let Ok(mut stream) = self.inner.open_uni().await {
            let _ = stream.finish();
        }
    }

    /// A path that is merely available is not enough to replace a working connection.
    pub(crate) fn is_direct(&self) -> bool {
        active(&self.inner.paths()).is_some_and(|at| at.is_ip())
    }

    /// The first confirmed choice, if any. A new connection can take a moment to report it.
    pub(crate) async fn selected_path(&self) -> Option<TransportAddr> {
        let known = async {
            let mut paths = self.inner.paths_stream();
            while let Some(snapshot) = paths.next().await {
                if let Some(at) = active(&snapshot) {
                    return Some(at);
                }
            }
            None
        };
        timeout(PAUSE, known).await.ok().flatten()
    }

    /// Wait until it has a direct way.
    pub(crate) async fn becomes_direct(&self) {
        while !self.is_direct() {
            tokio::time::sleep(PAUSE).await;
        }
    }

    /// Whether the other side was heard through the relay at `url`, now or in a while. An endpoint also
    /// uses the direct addresses that it learned before.
    pub(crate) async fn comes_through(&self, url: &str) -> bool {
        let Ok(url) = url.parse::<RelayUrl>() else {
            return false;
        };
        let heard = async {
            loop {
                let paths = self.inner.paths();
                let mut at_it = (paths.iter()).filter(
                    |path| matches!(path.remote_addr(), TransportAddr::Relay(at) if *at == url),
                );
                if at_it.any(|path| path.stats().udp_rx.datagrams > 0) {
                    return;
                }
                tokio::time::sleep(PAUSE).await;
            }
        };
        timeout(HEAD_START, heard).await.is_ok()
    }

    /// To see how it goes without keeping it.
    pub(crate) fn seen_from_afar(&self) -> Afar {
        Afar(self.inner.weak_handle(), self.decided.clone())
    }

    /// End it for good. The other side is told why.
    pub(crate) fn refuse(&self, why: &SeiError) {
        // A long one is cut off on its way, and then says only that it was a refusal.
        let why = serde_json::to_vec(why).unwrap_or_default();
        self.inner.close(VarInt::from_u32(REFUSED), &why);
    }

    /// Let go of it. If nothing else in this process uses it or its peer, the other side has heard of
    /// that when this returns, or could not hear of it: the process may end right after.
    pub(crate) async fn leave(self) {
        let Self { inner, peer, .. } = self;
        drop(inner);
        let Some(peer) = peer else { return };
        let slot = PEERS.lock().unwrap().get(&peer.key()).cloned();
        let Some(slot) = slot else { return };
        // Nobody gets hold of it meanwhile.
        let _slot = slot.lock().await;
        if Arc::strong_count(&peer) == 1 {
            let _ = timeout(GOODBYE, peer.close()).await;
        }
    }

    /// End it. The other side can come back at once.
    pub fn close(&self) {
        self.inner.close(VarInt::from_u32(AGAIN), b"");
    }

    fn not_read(&self, e: ReadError) -> LinkError {
        match e {
            ReadError::Reset(code) if code == VarInt::from_u32(SLOW) => refused(
                ErrorCode::SlowConsumer,
                "this side did not read what it asked for",
            ),
            ReadError::ConnectionLost(e) => self.lost(&e),
            e => LinkError::Unreachable(e.to_string()),
        }
    }

    fn not_written(&self, e: WriteError) -> LinkError {
        match e {
            WriteError::ConnectionLost(e) => self.lost(&e),
            e => LinkError::Unreachable(e.to_string()),
        }
    }

    /// Carry what is said between `stream` and `local` until either ends. A side that does not read
    /// loses the stream, and keeps the connection.
    pub async fn carry(
        &self,
        stream: Stream,
        local: impl AsyncRead + AsyncWrite,
    ) -> Result<(), LinkError> {
        let (mut recv, mut send) = stream.into_inner();
        let (mut read, mut write) = tokio::io::split(local);
        let inward = async {
            let mut piece = vec![0; 64 << 10];
            while let Some(n) = recv.read(&mut piece).await.map_err(|e| self.not_read(e))? {
                write.write_all(&piece[..n]).await?;
            }
            // Whoever has `local` ends it: that may have to wait.
            write.flush().await?;
            Ok(())
        };
        let outward = async {
            let mut piece = vec![0; 64 << 10];
            loop {
                let n = read.read(&mut piece).await?;
                if n == 0 {
                    let _ = send.finish();
                    // Closing the connection would throw away what has not arrived.
                    let _ = timeout(LAST, send.stopped()).await;
                    return Ok(());
                }
                match timeout(STALLED, send.write_all(&piece[..n])).await {
                    Ok(Ok(())) => {}
                    Ok(Err(WriteError::Stopped(_))) => return Ok(()),
                    Ok(Err(e)) => return Err(self.not_written(e)),
                    Err(_) => {
                        let _ = send.reset(VarInt::from_u32(SLOW));
                        return Err(refused(
                            ErrorCode::SlowConsumer,
                            "the other side does not read what it asked for",
                        ));
                    }
                }
            }
        };
        let cut = async {
            let why = self.closed().await;
            tokio::time::sleep(LEFT).await;
            why
        };
        tokio::select! {
            ended = inward => ended,
            ended = outward => ended,
            // Also while `local` does not take what arrived.
            why = cut => Err(why),
        }
    }
}

/// A connection that somebody else keeps.
pub(crate) struct Afar(WeakConnectionHandle, Decided);

impl Afar {
    /// How many times the other side has answered until now. `None` once it ended.
    pub(crate) fn answers(&self) -> Option<u64> {
        let over = self.0.upgrade()?;
        let heard = over.stats().frame_rx;
        (over.close_reason().is_none()).then_some(heard.acks + heard.path_acks)
    }

    pub(crate) fn selected_path(&self) -> Option<TransportAddr> {
        active(&self.0.upgrade()?.paths())
    }

    pub(crate) fn close(&self) {
        if let Some(over) = self.0.upgrade() {
            over.close(VarInt::from_u32(AGAIN), b"");
        }
    }

    /// End it, and have whoever uses it hear what a relay decided.
    pub(crate) fn end(&self, why: String) {
        let _ = self.1.set(why);
        self.close();
    }
}

/// The class that a stream begins with. One of a newer version waits behind the others.
pub(crate) async fn classed((send, mut recv): (SendStream, RecvStream)) -> Option<(Class, Stream)> {
    let mut first = [0];
    (timeout(STALLED, recv.read_exact(&mut first)).await.ok()?).ok()?;
    let class = match first[0] {
        0 => Class::Control,
        1 => Class::Terminal,
        _ => Class::Bulk,
    };
    let _ = send.set_priority(class.priority());
    Some((class, join(recv, send)))
}

pub(crate) fn error(code: ErrorCode, message: &str) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

fn refused(code: ErrorCode, message: &str) -> LinkError {
    LinkError::Refused(error(code, message))
}

fn late() -> LinkError {
    LinkError::Unreachable("it did not answer in time".into())
}

pub(crate) fn turned_away(why: &str) -> LinkError {
    match may_go_elsewhere(why) {
        true => LinkError::Unreachable(format!("{TURNED_AWAY}: {why}")),
        false => LinkError::TurnedAway(why.to_owned()),
    }
}

pub(crate) const TURNED_AWAY: &str =
    "it is not on this network, and the relay does not let this device through to it now";

fn timed_out(e: &ConnectError) -> bool {
    matches!(connection(e), Some(ConnectionError::TimedOut))
}

/// Whether it was only a bad moment: too many wait there to be let in, or it opens itself again just
/// then, as after another relay or a change of its network.
fn not_now(e: &ConnectError) -> bool {
    let busy = [
        TransportErrorCode::CONNECTION_REFUSED,
        TransportErrorCode::APPLICATION_ERROR,
    ];
    match connection(e) {
        Some(ConnectionError::ConnectionClosed(close)) => busy.contains(&close.error_code),
        Some(ConnectionError::ApplicationClosed(close)) => {
            close.error_code == VarInt::from_u32(AGAIN)
        }
        _ => false,
    }
}

fn connection(e: &ConnectError) -> Option<&ConnectionError> {
    match e {
        ConnectError::Connection { source, .. }
        | ConnectError::Connecting {
            source: ConnectingError::ConnectionError { source, .. },
            ..
        } => Some(source),
        _ => None,
    }
}

fn not_made(e: ConnectError) -> LinkError {
    connection(&e).map_or_else(|| LinkError::Unreachable(e.to_string()), lost)
}

/// Why a connection ended, or was never there.
fn lost(e: &ConnectionError) -> LinkError {
    match e {
        ConnectionError::ApplicationClosed(close)
            if close.error_code == VarInt::from_u32(REFUSED) =>
        {
            LinkError::Refused(wire::refused(&close.reason))
        }
        ConnectionError::ApplicationClosed(_) => {
            LinkError::Unreachable("it closed the connection".into())
        }
        ConnectionError::ConnectionClosed(close)
            if close.error_code == TransportErrorCode::CONNECTION_REFUSED =>
        {
            LinkError::Unreachable("too many wait there to be let in; try again".into())
        }
        ConnectionError::TransportError(e) if e.code == TransportErrorCode::crypto(STRANGER) => {
            LinkError::Refused(wire::mismatch())
        }
        ConnectionError::TimedOut => late(),
        e => LinkError::Unreachable(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_relay::server::{self, Access, AccessControl, ClientRequest, Server, ServerConfig};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[test]
    fn an_open_ip_path_is_not_proof_of_a_direct_connection() {
        let ip = TransportAddr::Ip("127.0.0.1:1234".parse().unwrap());
        let relay = TransportAddr::Relay("https://relay.example".parse().unwrap());
        let open = [(false, ip.clone()), (false, relay.clone())];
        assert_eq!(active_path(open.into_iter()), None);
        let chosen = [(false, ip), (true, relay.clone())];
        assert_eq!(active_path(chosen.into_iter()), Some(relay));
    }

    #[tokio::test]
    async fn losing_a_place_cancels_the_wait_for_the_public_address() {
        use crate::host::{self, Answer, Host, Limits};

        struct Closed;
        impl Host for Closed {
            type Access = ();

            async fn access(&self, _: &Connection) -> Answer<()> {
                Answer::Unknown
            }

            async fn pair(&self, _: &Connection) {}

            async fn stream(&self, _: &Connection, _: Class, _: Stream) {}
        }

        let bind = async |accepts| {
            let key = sei_crypto::random().unwrap();
            let here = ["127.0.0.1:0".parse().unwrap()];
            Arc::new(Peer::bind(&key, Some(&here), None, accepts).await.unwrap())
        };
        let (space, first, second) = tokio::join!(bind(true), bind(false), bind(false));
        let (key, addresses) = (space.key(), space.addresses().await);
        let (changed, closing) = (watch::Sender::new(()), watch::Sender::new(false));
        let limits = Limits {
            unknown: 1,
            ..Limits::default()
        };
        let serving = host::serve(
            &space,
            Arc::new(Closed),
            changed.subscribe(),
            closing.subscribe(),
            limits,
        );
        let guests = space.guests();
        guests.unsure.send_replace(true);
        let next = async {
            while guests.unsure.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
            second.dial(&key, &addresses, Protocol::Client).await
        };
        let evicted = async {
            tokio::select! {
                made = first.dial(&key, &addresses, Protocol::Client) => assert!(made.is_err()),
                _ = next => panic!("the second dial ended first"),
                () = serving => panic!("the Space stopped"),
            }
        };
        timeout(UNSURE / 2, evicted)
            .await
            .expect("the old handshake kept waiting");
    }

    #[tokio::test]
    async fn a_connection_lock_lasts_until_the_last_waiter_leaves() {
        let key = sei_crypto::random().unwrap();
        let next = || turn(&key, "connect".into());
        let first = next().await;
        let lock = Arc::downgrade(tokio::sync::OwnedMutexGuard::mutex(&first));
        let mut waiting = std::pin::pin!(next());
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(first);
        assert!(futures_util::poll!(std::pin::pin!(next())).is_pending());
        drop(waiting.await);
        assert!(lock.upgrade().is_none());
    }

    #[test]
    fn only_a_refusal_that_lasts_is_waited_for() {
        let day = |n: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(n * 24 * 60 * 60);
        // 2027-01-01, and noon the day before.
        let (new_year, now) = (day(20_819), day(20_818) + Duration::from_secs(12 * 60 * 60));
        let month = "month-used-up: open again on ";
        assert_eq!(until(&format!("{month}2027-01-01"), now), Some(new_year));
        assert_eq!(until(&format!("{month}2026-12-31"), now), None);
        assert_eq!(
            until(&format!("{month}9999-12-31"), now),
            Some(now + Duration::from_secs(32 * 24 * 60 * 60))
        );
        assert_eq!(until(&format!("{month}soon"), now), None);
        assert_eq!(until("month-used-up", now), None);
        let share = "share-used-up: open again on 2027-01-01";
        assert_eq!(until(share, now), Some(new_year));
        assert_eq!(until("blocked", now), Some(now + BLOCKED));
        assert_eq!(until("space-offline", now), None);
        assert_eq!(until("expired", now), None);
    }

    /// Says why it lets nobody in, for as long as there is a reason, and counts who asks.
    #[derive(Clone, Debug, Default)]
    struct Gate(
        Arc<Mutex<Option<String>>>,
        Arc<AtomicUsize>,
        Option<watch::Receiver<bool>>,
    );

    impl AccessControl for Gate {
        async fn on_connect(&self, _: &ClientRequest) -> Access {
            self.1.fetch_add(1, Relaxed);
            if let Some(mut hold) = self.2.clone() {
                let _ = hold.wait_for(|hold| !hold).await;
            }
            match self.0.lock().unwrap().clone() {
                Some(why) => Access::Deny { reason: Some(why) },
                None => Access::Allow,
            }
        }
    }

    async fn relay(gate: &Gate) -> (Server, Relay) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://localhost:{}", listener.local_addr().unwrap().port());
        let mut config = server::RelayConfig::from_http_listener(listener).unwrap();
        config.access = Arc::new(gate.clone());
        config.relay_urls = Some(server::RelayUrls::new([url.parse().unwrap()]).unwrap());
        let mut all = ServerConfig::default();
        all.relay = Some(config);
        let grant = Some("granted".into());
        (Server::spawn(all).await.unwrap(), Relay::new(url, grant))
    }

    #[tokio::test]
    async fn a_refusal_during_the_business_handshake_prevents_delivery() {
        let (release, held) = watch::channel(true);
        let gate = Gate(
            Arc::new(Mutex::new(Some("bad-grant".into()))),
            Arc::default(),
            Some(held),
        );
        let (_one, first) = relay(&gate).await;
        let (_two, second) = relay(&Gate::default()).await;
        let own = sei_crypto::random().unwrap();
        let space = Peer::bind(&own, Some(&[]), Some(&second), true)
            .await
            .unwrap();
        assert_eq!(space.relay_answer().await, RelayState::Connected);
        let key = sei_crypto::random().unwrap();
        let route = || crate::route::Route {
            key,
            host: space.key(),
            direct: Vec::new(),
            folder: None,
            relays: vec![first.clone(), second.clone()],
        };
        // The first relay answers only after the second has delivered the probe and
        // the Space has received, but not yet accepted, the business handshake.
        let serve = async {
            let probe = space.accept().await.unwrap().await.unwrap();
            let pending = space.accept().await.unwrap();
            let device = Peer::shared_among(&key, None, Some(first.clone()), &route().relays)
                .await
                .unwrap();
            assert!(gate.1.load(Relaxed) > 0);
            release.send_replace(false);
            // Wait until the endpoint has actually processed the refusal.
            device
                .care
                .away
                .subscribe()
                .wait_for(|away| *away)
                .await
                .unwrap();
            assert_eq!(device.relay(), RelayState::Refused("bad-grant".into()));
            let over = pending.await.unwrap();
            (probe, over)
        };
        let dial = route().take(Protocol::Client);
        let (made, _held) = timeout(DIAL * 2, async { tokio::join!(dial, serve) })
            .await
            .unwrap();
        let said = made.map(drop);
        assert!(
            matches!(&said, Err(LinkError::TurnedAway(why)) if why == "bad-grant"),
            "{said:?}"
        );
    }

    /// A Space tries another relay under the key that it waits at this one with.
    #[tokio::test]
    async fn a_relay_is_used_again_on_its_day_whatever_another_one_said_meanwhile() {
        let tomorrow = time::OffsetDateTime::now_utc().date().next_day().unwrap();
        let why = format!("month-used-up: open again on {tomorrow}");
        let gates = [Gate::default(), Gate::default()];
        for gate in &gates {
            *gate.0.lock().unwrap() = Some(why.clone());
        }
        let (_one, first) = relay(&gates[0]).await;
        let (_two, second) = relay(&gates[1]).await;
        let (key, here) = (
            sei_crypto::random().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        );
        let peer = Peer::bind(&key, Some(&[here]), Some(&first), true)
            .await
            .unwrap();
        let refused = RelayState::Refused(why);
        assert_eq!(peer.relay_answer().await, refused);
        // The relay is given up by now.
        tokio::time::sleep(TICK).await;
        let trial = Peer::bind(&key, Some(&[]), Some(&second), false)
            .await
            .unwrap();
        assert_eq!(trial.relay_answer().await, refused);
        trial.close().await;

        let id = peer.endpoint().id();
        let other = Relay::new(first.url.clone(), Some("another".into()));
        assert_eq!(rests(id, &config(&other).unwrap()), None);
        // Its day comes.
        *gates[0].0.lock().unwrap() = None;
        let soon = Duration::from_secs(4);
        let its = config(&first).unwrap();
        for rest in &mut PAST.lock().unwrap().get_mut(&id).unwrap().rests {
            if rest.relay == its {
                rest.until = SystemTime::now() + soon;
            }
        }
        let asked = gates[0].1.load(Relaxed);
        tokio::time::sleep(soon - Duration::from_secs(1)).await;
        assert_eq!(gates[0].1.load(Relaxed), asked);
        let connected = async {
            while peer.relay() != RelayState::Connected {
                tokio::time::sleep(PAUSE).await;
            }
        };
        timeout(Duration::from_secs(20), connected)
            .await
            .expect("it is used again");
        // The other one is still left alone, which gives this one nothing to look at the clock for.
        assert!(rests(id, &config(&second).unwrap()).is_some());
        assert!(!*peer.care.away.borrow());
        peer.close().await;
    }

    /// What answers directly proves nothing about the relay that is asked.
    #[tokio::test]
    async fn an_answer_counts_for_a_relay_only_if_it_came_through_that() {
        let (_server, relay) = relay(&Gate::default()).await;
        let here = ["127.0.0.1:0".parse().unwrap()];
        for waits_there in [false, true] {
            let at = waits_there.then_some(&relay);
            let key = sei_crypto::random().unwrap();
            let host = Arc::new(Peer::bind(&key, Some(&here), at, true).await.unwrap());
            let key = sei_crypto::random().unwrap();
            let device = Peer::bind(&key, Some(&here), Some(&relay), false).await;
            let device = Arc::new(device.unwrap());
            for peer in [Some(&device), waits_there.then_some(&host)]
                .into_iter()
                .flatten()
            {
                assert_eq!(peer.relay_answer().await, RelayState::Connected);
            }
            let (known, addresses) = (host.key(), host.addresses().await);
            let waits = host.clone();
            let accepts = tokio::spawn(async move { waits.accept().await.unwrap().await.unwrap() });
            let over = device
                .dial(&known, &addresses, Protocol::Pair)
                .await
                .unwrap();
            let _held = accepts.await.unwrap();
            assert_eq!(over.comes_through(&relay.url).await, waits_there);
            assert_ne!(over.way(), Some(Way::Relay), "it goes directly");
            device.close().await;
            host.close().await;
        }
    }

    #[test]
    fn a_relay_that_cannot_tell_the_public_address_is_not_asked_for_it() {
        let mut relay = Relay::new("https://relay.example".into(), None);
        assert!(config(&relay).unwrap().quic.is_some());
        relay.stun = Some("stun.example:3478".into());
        assert!(config(&relay).unwrap().quic.is_none());
    }

    #[test]
    fn a_jump_of_either_clock_is_a_sleep_and_a_late_look_is_not() {
        let (wall, mono) = (SystemTime::now(), Instant::now());
        let after = |w: u64, m: u64| {
            slept(
                (wall, wall + Duration::from_secs(w)),
                (mono, mono + Duration::from_secs(m)),
                Duration::from_secs(2),
            )
        };
        assert!(!after(2, 2));
        assert!(!after(5, 5));
        assert!(after(600, 2));
        assert!(after(2, 600));
        // Somebody set the clock back.
        assert!(!slept(
            (wall, wall - Duration::from_secs(600)),
            (mono, mono + Duration::from_secs(2)),
            Duration::from_secs(2),
        ));
    }
}
