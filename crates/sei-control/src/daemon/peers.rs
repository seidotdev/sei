//! How devices reach this Space over encrypted connections of its own: where it can be reached, at
//! which relay it waits, and what becomes of a device that connects.
use super::{network::Network, *};
use crate::interaction::invalid;
use data_encoding::BASE64;
use sei_link::{
    frame,
    host::{self, Answer, Host, Limits},
    identity::{read_private, write_private},
    offer::Paths,
    peer::{Class, Connection, Peer, Protocol, Relay, RelayState, Stream, private},
    streams::Opener,
};
use sei_os::net::UnixStream;
use sei_relay_grant::SigningKey;
use sei_store::DeviceStore;
use sei_types::{
    id::DeviceId,
    schema::{DeviceGrant, DeviceKind, PairedDevice},
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
    time::Instant,
};

const PORT: u16 = 7345;
/// The certificate from the sign-in for the official relay, which names this Space's key.
pub(crate) const CERTIFICATE: &str = "relay-certificate.json";
/// How long the daemon before this one may still have the port.
const HANDOVER: Duration = Duration::from_secs(3);
/// How long the Space still answers at a relay that it left, for devices that are to hear where it
/// went. One that lost its connection tries again every half minute at least.
pub(super) const BEHIND: Duration = Duration::from_secs(60);
/// Within what time a dead link to a relay is noticed there: 15 s to the next ping and 5 s for its
/// answer.
const CHECKED: Duration = Duration::from_secs(20);
/// How long connections may take to end by themselves.
pub(super) const LEAVING: Duration = Duration::from_secs(2);
/// The longest text with which somebody nobody knows asks to be paired.
const MAX_ASK: u32 = 8 << 10;

/// The relay that this Space waits at.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Meeting {
    ours: Relay,
    /// Its address for devices, which may be another one.
    pub theirs: String,
}

/// What the Space can be reached by now.
#[derive(Clone)]
pub(super) struct Reached {
    pub peer: Arc<Peer>,
    /// Why nobody can connect directly.
    pub trouble: Option<String>,
}

/// Whether this is a relay's address of the earlier version, which knows no present connection.
pub(super) fn is_old(url: &str) -> bool {
    url.starts_with("wss://") || url.starts_with("ws://")
}

/// One chosen with `sei space set-relay` goes before the one in `config.toml`, and that before the
/// official ones. Of these the Space waits at all, and only they are shown the certificate. Without
/// it they are none, whoever names them.
fn choose(
    official: &[String],
    chosen: Option<&str>,
    config: Option<&crate::provider::Relay>,
    certificate: Option<String>,
) -> Vec<Meeting> {
    let bare = |url: &str| url.trim_end_matches('/').to_owned();
    let is_official = |url: &str| official.contains(&bare(url));
    let of_use = |url: &str| !is_old(url) && (certificate.is_some() || !is_official(url));
    let own = |url: &str, public: &str| {
        let ours = Relay::new(bare(url), None);
        let theirs = bare(public);
        vec![Meeting { ours, theirs }]
    };
    let all = || {
        let at = |url: &String| Meeting {
            ours: Relay::new(url.clone(), certificate.clone()),
            theirs: url.clone(),
        };
        official.iter().map(at).collect()
    };
    if let Some(url) = chosen.filter(|url| of_use(url)) {
        return if is_official(url) {
            all()
        } else {
            own(url, url)
        };
    }
    if let Some(relay) = config.filter(|relay| of_use(&relay.endpoint)) {
        let public = (relay.public_endpoint.as_deref()).filter(|url| !is_old(url));
        return match is_official(&relay.endpoint) {
            true => all(),
            false => own(&relay.endpoint, public.unwrap_or(&relay.endpoint)),
        };
    }
    match certificate {
        Some(_) => all(),
        None => Vec::new(),
    }
}

/// Where devices can connect directly: everywhere, unless `listen` says where. A Space that is to
/// stay off the public network opens nothing that was not named.
fn sockets(listen: Option<SocketAddr>, offline: bool) -> Vec<SocketAddr> {
    let every = |port| {
        let v4 = (Ipv4Addr::UNSPECIFIED, port).into();
        vec![v4, (Ipv6Addr::UNSPECIFIED, port).into()]
    };
    match listen {
        None if offline => Vec::new(),
        None => every(PORT),
        Some(at) if at.is_ipv6() && at.ip().is_unspecified() => every(at.port()),
        Some(at) => vec![at],
    }
}

/// This machine's addresses on its local networks and Tailscale.
pub(super) fn own_addresses() -> impl Iterator<Item = IpAddr> {
    #[cfg(unix)]
    let found = nix::ifaddrs::getifaddrs().into_iter().flatten();
    #[cfg(unix)]
    let found = found.filter_map(|found| {
        let address = found.address?;
        let v4 = address.as_sockaddr_in().map(|a| IpAddr::from(a.ip()));
        v4.or_else(|| address.as_sockaddr_in6().map(|a| a.ip().into()))
    });
    #[cfg(windows)]
    let found = ipconfig::get_adapters().into_iter().flatten();
    #[cfg(windows)]
    let found = (found.filter(|of| of.oper_status() == ipconfig::OperStatus::IfOperStatusUp))
        .flat_map(|of| of.ip_addresses().to_vec());
    // Without its zone, a link-local address leads nowhere.
    found.filter(|ip| {
        private(*ip)
            && !ip.is_loopback()
            && !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
    })
}

/// Where a Space with this `listen` will answer once it runs on this machine, for devices in the
/// same networks. It is only a hint: whoever answers has to prove its key.
pub(crate) fn will_answer(listen: Option<SocketAddr>) -> Vec<SocketAddr> {
    let at = listen.unwrap_or((Ipv4Addr::UNSPECIFIED, PORT).into());
    let ips: Vec<IpAddr> = match at.ip().is_unspecified() {
        true => own_addresses().collect(),
        false => vec![at.ip()],
    };
    let all = ips.into_iter().map(|ip| SocketAddr::new(ip, at.port()));
    all.filter(|at| at.port() != 0).collect()
}

impl Network {
    /// The relays that this Space waits at.
    pub(super) fn meetings(&self, shared: &Shared) -> Vec<Meeting> {
        if shared.providers.offline() {
            return Vec::new();
        }
        let chosen = self.chosen(shared);
        let certificate = self.certificate(shared);
        let config = self.relay.as_ref();
        let mut meetings = choose(&self.official, chosen.as_deref(), config, certificate);
        let first = meetings
            .first_mut()
            .filter(|at| at.ours.url == self.official[0]);
        if let Some(first) = first.filter(|_| self.stun.is_some()) {
            first.ours.stun.clone_from(&self.stun);
        }
        meetings
    }

    /// The same for devices, with these addresses.
    fn led(&self, shared: &Shared, addresses: Vec<SocketAddr>) -> Paths {
        let mut relays = self.meetings(shared).into_iter().map(|at| at.theirs);
        Paths {
            addresses,
            relay_url: relays.next(),
            other_relays: relays.collect(),
        }
    }

    /// Wait at the relay at `url` from now on, whatever `config.toml` says.
    pub(super) fn choose(&self, shared: &Shared, url: &str) -> io::Result<()> {
        let chosen = json!({ "url": url });
        write_private(&shared.path.join(network::RELAY_ON), &chosen, true)
    }

    /// What `sei relay login` got.
    pub(super) fn certificate(&self, shared: &Shared) -> Option<String> {
        match read_private(&shared.path.join(CERTIFICATE)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                crate::log!("sei: the sign-in for the official relay is not used: {e}");
                None
            }
            read => read.ok(),
        }
    }

    /// What the Space can be reached by, once that is settled.
    pub(super) async fn reached(&self) -> Option<Reached> {
        let mut reached = self.reached.subscribe();
        let settled = reached.wait_for(Option::is_some);
        let settled = tokio::time::timeout(HANDOVER + LEAVING, settled).await;
        settled.ok()?.ok()?.clone()
    }

    /// Where devices can find this Space now.
    pub(super) async fn paths(&self, shared: &Shared) -> io::Result<Paths> {
        Ok(self.placed(shared).await?.0)
    }

    /// The same, and since when they have been these, in milliseconds since 1970. After a start that
    /// is now. Without a time nobody may hear of them: an old link would lead back from there.
    pub(super) async fn placed(&self, shared: &Shared) -> io::Result<(Paths, i64)> {
        // Held while looking: whoever looked first must not be the one that has the later time.
        let mut placed = self.placed.lock().await;
        let addresses = match self.reached().await {
            Some(now) if now.trouble.is_none() => now.peer.addresses().await,
            _ => Vec::new(),
        };
        let paths = self.led(shared, addresses);
        match &*placed {
            Some(known) if known.0 == paths => Ok(known.clone()),
            known => match self.stamp(shared) {
                Ok(since) => Ok(placed.insert((paths, since)).clone()),
                // What was last said has a time of its own, and the relay in it still leads here.
                Err(e) => known
                    .clone()
                    .filter(|(old, _)| old.relay_url.is_some() && old.relays().eq(paths.relays()))
                    .ok_or(e),
            },
        }
    }

    /// Have `change` lead devices to another relay. Its address and the time for it are kept
    /// together before anybody hears of it: once the relay before is left, whoever knows only that
    /// one finds nobody who could tell. Without a time nothing is changed.
    pub(super) async fn lead(
        &self,
        shared: &Shared,
        change: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut placed = self.placed.lock().await;
        let reached = self.reached.borrow().clone();
        let addresses = match reached {
            Some(now) if now.trouble.is_none() => now.peer.addresses().await,
            _ => Vec::new(),
        };
        let since = self.stamp(shared)?;
        change()?;
        *placed = Some((self.led(shared, addresses), since));
        drop(placed);
        self.changed.send_replace(());
        Ok(())
    }

    /// Lets whoever has it use the relay in `paths` for a few minutes.
    pub(super) async fn provisional(
        &self,
        shared: &Shared,
        paths: &Paths,
    ) -> io::Result<Option<String>> {
        if paths.relay_url.is_none() {
            return Ok(None);
        }
        let key = SigningKey::from_bytes(&self.host(&shared.path).await?.transport.private());
        let grant = sei_relay_grant::provisional_grant(&key, super::relay::now());
        Ok(Some(grant))
    }

    /// Lets this device alone use a relay for this Space. It gets one whether there is a relay now
    /// or not, so that it can use one that comes later.
    pub(super) async fn device_grant(
        &self,
        shared: &Shared,
        device: &PairedDevice,
    ) -> io::Result<Option<String>> {
        let key = SigningKey::from_bytes(&self.host(&shared.path).await?.transport.private());
        let device = BASE64.decode(device.endpoint_id.as_bytes()).ok();
        let device = device.and_then(|device| <[u8; 32]>::try_from(device).ok());
        Ok(device.map(|device| sei_relay_grant::device_grant(&key, &device)))
    }

    /// How a device is connected now, if it is.
    pub(super) fn way(&self, id: DeviceId) -> Option<sei_link::peer::Way> {
        let here = self.here.lock().unwrap();
        let mut one = here.iter().filter(|(device, ..)| *device == id);
        one.find_map(|(_, over, _)| over.way().filter(|_| !over.is_closed()))
    }

    /// The small relay through which a page on this machine is connected, if `id` is one.
    pub(super) fn page_of(&self, id: DeviceId) -> Option<String> {
        let here = self.here.lock().unwrap();
        let mut its = (here.iter()).filter(|(device, over, _)| *device == id && !over.is_closed());
        its.find_map(|(.., page)| page.clone())
    }

    /// Note that `device` is connected over `over`, as a page on this machine at that small relay
    /// if there is one. Returns whether that is new.
    fn arrived(&self, device: DeviceId, over: &Connection, page: &Option<String>) -> bool {
        let mut here = self.here.lock().unwrap();
        here.retain(|(_, over, _)| !over.is_closed());
        let new = !here.iter().any(|(_, known, _)| known.is(over));
        if new {
            here.push((device, over.clone(), page.clone()));
        }
        new
    }

    fn device(&self, over: &Connection) -> Option<DeviceId> {
        let here = self.here.lock().unwrap();
        (here.iter().find(|(_, known, _)| known.is(over))).map(|(device, ..)| *device)
    }
}

/// Say once which settings of the earlier version do nothing any more. The file is the user's.
fn tell_outdated(shared: &Shared) {
    let network = &shared.network;
    let relay = network.relay.iter();
    let relay = relay.flat_map(|relay| [Some(&relay.endpoint), relay.public_endpoint.as_ref()]);
    let old: Vec<_> = [
        ("host_names", !network.names.is_empty()),
        ("web_origins", !network.origins.is_empty()),
        ("[relay]", relay.flatten().any(|url| is_old(url))),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect();
    let chosen = network.chosen(shared).is_some_and(|url| is_old(&url));
    if !old.is_empty() || chosen {
        let from = match old.is_empty() {
            true => "`sei space set-relay`".to_owned(),
            false => format!("config.toml: {}", old.join(", ")),
        };
        crate::log!(
            "sei: settings of an earlier version are ignored ({from}). A relay's address starts \
             with https:// now"
        );
    }
}

/// The Space under its key, as long as somebody may connect.
pub(super) struct Up {
    reached: Reached,
    meeting: Option<Meeting>,
    closing: watch::Sender<bool>,
    serving: tokio::task::JoinHandle<()>,
    since: Instant,
    lost_ways: watch::Receiver<()>,
}

impl Up {
    async fn at(
        shared: &Arc<Shared>,
        sockets: &[SocketAddr],
        meeting: Option<&Meeting>,
        page: Option<String>,
    ) -> Result<Self, LinkError> {
        let key = shared.network.host(&shared.path).await?.transport.private();
        let relay = meeting.map(|at| &at.ours);
        let peer = Arc::new(Peer::bind(&key, Some(sockets), relay, true).await?);
        let closing = watch::Sender::new(false);
        let serving = tokio::spawn({
            let (peer, door) = (peer.clone(), Arc::new(Door(shared.clone(), page)));
            let (changed, closing) = (shared.network.changed.subscribe(), closing.subscribe());
            async move { host::serve(&peer, door, changed, closing, Limits::default()).await }
        });
        Ok(Self {
            since: Instant::now(),
            lost_ways: peer.lost_ways(),
            reached: Reached {
                peer,
                trouble: None,
            },
            meeting: meeting.cloned(),
            closing,
            serving,
        })
    }

    /// Wait at the small relay at `url` too, which is there for pages on this machine.
    pub(super) async fn at_page(shared: &Arc<Shared>, url: &str) -> Result<Self, LinkError> {
        let meeting = Meeting {
            ours: Relay::new(url.to_owned(), None),
            theirs: url.to_owned(),
        };
        Self::at(shared, &[], Some(&meeting), Some(url.to_owned())).await
    }

    pub(super) fn reached(&self) -> &Reached {
        &self.reached
    }

    /// Open what there is to open. `None` if that has to be tried again soon.
    async fn begin(
        shared: &Arc<Shared>,
        meeting: Option<&Meeting>,
        patient: bool,
    ) -> Result<Option<Self>, LinkError> {
        let listen = shared.network.listen;
        let mut sockets = sockets(listen, shared.providers.offline());
        let trouble = if sockets.is_empty() {
            "this Space is offline, so it opens no port that `listen` in config.toml does not name"
                .to_owned()
        } else {
            match Self::at(shared, &sockets, meeting, None).await {
                Ok(up) => return Ok(Some(up)),
                Err(_) if patient => return Ok(None),
                Err(e) => format!("UDP cannot be opened at {}: {e}", sockets[0]),
            }
        };
        if listen.is_none() && !sockets.is_empty() {
            sockets.iter_mut().for_each(|at| at.set_port(0));
            if let Ok(up) = Self::at(shared, &sockets, meeting, None).await {
                crate::log!(
                    "sei: port {PORT} is taken, so devices reach this Space at another one, which \
                     changes when it starts again. `listen` in config.toml gives it one of its own"
                );
                return Ok(Some(up));
            }
        }
        // The relay is left, if there is one.
        let mut up = Self::at(shared, &[], meeting, None).await?;
        crate::log!("sei: devices cannot connect directly: {trouble}");
        up.reached.trouble = Some(trouble);
        Ok(Some(up))
    }

    /// Wait at one more relay. The port that devices know is taken by the first, so here they come
    /// directly to another one, which they hear of through this relay.
    async fn beside(shared: &Arc<Shared>, meeting: &Meeting) -> Result<Self, LinkError> {
        let mut sockets = sockets(shared.network.listen, false);
        sockets.iter_mut().for_each(|at| at.set_port(0));
        match Self::at(shared, &sockets, Some(meeting), None).await {
            Err(_) => Self::at(shared, &[], Some(meeting), None).await,
            up => up,
        }
    }

    /// Whether the sockets that could not be opened can be now.
    fn can_do_better(&self, shared: &Shared) -> bool {
        let sockets = sockets(shared.network.listen, shared.providers.offline());
        self.reached.trouble.is_some()
            && (sockets.first()).is_some_and(|at| UdpSocket::bind(at).is_ok())
    }

    /// Let nobody in any more. Whoever is connected hears why, if there is a reason.
    pub(super) async fn end(mut self, network: &Network) {
        self.closing.send_replace(true);
        // One that is outdated has nobody left who answers.
        let farewell = match self.reached.peer.is_outdated() {
            true => Duration::ZERO,
            false => LEAVING,
        };
        let ended = tokio::time::timeout(farewell, &mut self.serving).await;
        self.reached.peer.close().await;
        if ended.is_err() {
            let _ = self.serving.await;
        }
        // Whatever is left of a connection keeps the port.
        let mut here = network.here.lock().unwrap();
        here.retain(|(_, over, _)| !over.is_closed());
    }
}

/// Keep the Space reachable for as long as that is wanted.
pub(super) async fn run(shared: Arc<Shared>) {
    let shared = &shared;
    let network = &shared.network;
    let mut changed = network.changed.subscribe();
    let mut closing = shared.closing.subscribe();
    let mut up: Option<Up> = None;
    // At the other relays, if there is more than one.
    let mut more: Vec<Up> = Vec::new();
    // At relays that this Space left, and until when.
    let mut behind: Vec<(Instant, Up)> = Vec::new();
    // Since when there is something to open, and whether it was said why that does not work.
    let (mut since, mut said) = (None, false);
    let mut said_more = false;
    tell_outdated(shared);
    loop {
        changed.mark_unchanged();
        let open = match network::wanted(shared).await {
            Ok(open) => open,
            Err(e) => {
                crate::log!("sei: paired devices were not read: {}", e.message);
                false
            }
        };
        shared.update(|life| life.remote = open);
        let mut again = network.expire();
        let mut meetings = if open {
            network.meetings(shared)
        } else {
            Vec::new()
        };
        // A relay serves only the newest connection with a key.
        let urls: Vec<_> = meetings.iter().map(|at| at.ours.url.clone()).collect();
        let same = |old: &Meeting| urls.contains(&old.ours.url);
        let others = meetings.split_off(meetings.len().min(1));
        let meeting = meetings.pop();
        let stays = open && !shared.providers.offline();
        let mut ends: Vec<_> = behind
            .extract_if(.., |(until, old)| {
                !stays || *until <= Instant::now() || old.meeting.as_ref().is_some_and(same)
            })
            .map(|(_, old)| old)
            .collect();
        // One without a relay only gets one more way.
        let ended = up.take_if(|now| {
            let other = now.meeting.is_some() && now.meeting != meeting;
            !open || other || now.can_do_better(shared) || now.reached.peer.is_outdated()
        });
        let gone = more.extract_if(.., |now| {
            let stays = now.meeting.as_ref().is_some_and(|at| others.contains(at));
            !stays || now.reached.peer.is_outdated()
        });
        let gone: Vec<_> = gone.collect();
        let left = ended.iter().chain(&gone);
        let left: Vec<_> = left.filter_map(|old| old.meeting.clone()).collect();
        if ended.is_some() {
            network.reached.send_replace(None);
        }
        ends.extend(ended.into_iter().chain(gone));
        futures_util::future::join_all(ends.into_iter().map(|old| old.end(network))).await;
        // Whoever comes again to the relay that it knows is told there of the new one.
        for left in left.iter().filter(|left| stays && !same(left)) {
            if let Ok(there) = Up::at(shared, &[], Some(left), None).await {
                behind.push((Instant::now() + network.behind, there));
            }
        }
        if let (Some(now), Some(new)) = (&mut up, &meeting)
            && now.meeting.is_none()
        {
            match now.reached.peer.add_relay(&new.ours).await {
                Ok(()) => now.meeting.clone_from(&meeting),
                Err(e) => crate::log!("sei: the relay is not used: {e}"),
            }
        }
        again = behind.iter().map(|(until, _)| *until).chain(again).min();
        let mut soon = |wait| {
            let then = Instant::now() + wait;
            again = Some(again.map_or(then, |again| again.min(then)));
        };
        if open && up.is_none() {
            let since = *since.get_or_insert_with(Instant::now);
            match Up::begin(shared, meeting.as_ref(), since.elapsed() < HANDOVER).await {
                Ok(Some(begun)) => {
                    network.reached.send_replace(Some(begun.reached.clone()));
                    up = Some(begun);
                }
                Ok(None) => soon(Duration::from_millis(200)),
                Err(e) => {
                    if !std::mem::replace(&mut said, true) {
                        crate::log!("sei: devices cannot connect: {e}");
                    }
                    soon(Duration::from_secs(1));
                }
            }
        }
        // After the first one, which has to get the port that devices know.
        let there =
            |more: &[Up], at: &Meeting| more.iter().any(|up| up.meeting.as_ref() == Some(at));
        for at in others.iter().filter(|_| up.is_some()) {
            if there(&more, at) {
                continue;
            }
            match Up::beside(shared, at).await {
                Ok(begun) => more.push(begun),
                Err(e) => {
                    if !std::mem::replace(&mut said_more, true) {
                        crate::log!("sei: another relay is not used yet: {e}");
                    }
                    soon(Duration::from_secs(1));
                }
            }
        }
        *network.beside.lock().unwrap() = (more.iter())
            .filter_map(|up| Some((up.meeting.as_ref()?.theirs.clone(), up.reached.peer.clone())))
            .collect();
        match &up {
            Some(now) => {
                (since, said) = (None, false);
                if now.reached.trouble.is_some() {
                    soon(Duration::from_secs(1));
                }
            }
            None if !open => since = None,
            None => {}
        }
        let peers: Vec<_> = (up.iter().chain(&more))
            .map(|up| up.reached.peer.clone())
            .collect();
        tokio::select! {
            _ = changed.changed() => {}
            // Of none it must not even be built.
            () = async {
                let all = peers.iter().map(|peer| Box::pin(peer.outdated()));
                futures_util::future::select_all(all).await;
            }, if !peers.is_empty() => {}
            // The network may have another public address, and then no link to a relay works any more.
            // The library notices within CHECKED. A device that was cut off looks at another relay
            // before that, so those that serve nobody are opened anew.
            () = async {
                let all = up.iter_mut().chain(&mut more).map(|up| Box::pin(up.lost_ways.changed()));
                let _ = futures_util::future::select_all(all).await;
            }, if !peers.is_empty() => {
                for up in up.iter().chain(&more).filter(|up| up.since.elapsed() > CHECKED) {
                    up.reached.peer.renew_if_idle();
                }
            }
            () = async { tokio::time::sleep_until(again.expect("checked")).await },
                if again.is_some() => {}
            () = async { let _ = closing.wait_for(|closing| *closing).await; } => {
                let all = up.into_iter().chain(more).chain(behind.into_iter().map(|(_, old)| old));
                futures_util::future::join_all(all.map(|up| up.end(network))).await;
                return;
            }
        }
    }
}

/// What a device may do, and the relays it was told of. When either changes, it comes again.
type Access = (Vec<Vec<DeviceGrant>>, Vec<Meeting>);

/// Where devices come in, and the address of the small relay if it is the one for pages on this
/// machine.
struct Door(Arc<Shared>, Option<String>);

impl Host for Door {
    type Access = Access;

    async fn access(&self, who: &Connection) -> Answer<Access> {
        let shared = &self.0;
        let device = match shared
            .store
            .device_by_key(&BASE64.encode(&who.peer()))
            .await
        {
            Ok(Some(device)) => device,
            Ok(None) => return Answer::Unknown,
            Err(_) => return Answer::Later,
        };
        let access = match shared.store.access(device.id).await {
            Ok(Some(access)) => access,
            Ok(None) => return Answer::Refused(network::revoked()),
            Err(_) => return Answer::Later,
        };
        let far = who.way() == Some(sei_link::peer::Way::Relay) && self.1.is_none();
        if shared.providers.offline() && far {
            return Answer::Refused(error(
                ErrorCode::OfflineModeBlocked,
                "this Space went offline, so it uses no relay",
            ));
        }
        let worker = device.device_kind == DeviceKind::Worker;
        let fits = match who.protocol() {
            Protocol::Pair => true,
            Protocol::Client => !worker,
            Protocol::Worker => worker,
        };
        if !fits {
            return Answer::Refused(error(
                ErrorCode::ScopeForbidden,
                "a machine that runs Sessions does nothing else, and no other device does that",
            ));
        }
        if who.protocol() != Protocol::Pair && shared.network.arrived(device.id, who, &self.1) {
            if shared.store.saw_device(device.id).await.is_err() {
                return Answer::Later;
            }
            if worker {
                let opener = Opener::on(who.clone());
                tokio::spawn(hosts::serve(shared.clone(), opener, device.id));
            }
        }
        Answer::Paired((access, shared.network.meetings(shared)))
    }

    async fn pair(&self, who: &Connection) {
        let shared = &self.0;
        let Some((_, mut stream)) = who.accept(Limits::default().patience).await else {
            return;
        };
        let ask = async {
            let length = stream.read_u32().await.ok()?;
            // Before there is room made for it.
            let mut ask = vec![0; (length <= MAX_ASK).then_some(length)? as usize];
            stream.read_exact(&mut ask).await.ok()?;
            serde_json::from_slice(&ask).ok()
        };
        let known = shared
            .store
            .device_by_key(&BASE64.encode(&who.peer()))
            .await;
        let paired = match (ask.await, known) {
            (_, Err(e)) => Err(e),
            // It did not get the answer the first time.
            (Some(_), Ok(Some(device))) => Ok(device.id),
            (Some(pair), Ok(None)) => network::enrol(shared, &who.peer(), pair).await,
            (None, _) => Err(invalid("this is no request to pair a device")),
        };
        let answer = match paired {
            Ok(id) => network::greeting(shared, id).await.map(|mut is| {
                is["device_id"] = json!(id);
                if let Some(url) = &self.1 {
                    is["paths"] = json!(Paths {
                        relay_url: Some(url.clone()),
                        ..Paths::default()
                    });
                }
                is
            }),
            Err(e) => Err(e),
        };
        let answer = answer.unwrap_or_else(|e| json!({ "error": e }));
        let answer = serde_json::to_vec(&answer).unwrap_or_default();
        let _ = frame::write_body(&mut stream, &answer).await;
        let _ = stream.shutdown().await;
    }

    async fn stream(&self, from: &Connection, _: Class, stream: Stream) {
        let shared = &self.0;
        if from.protocol() == Protocol::Worker {
            let mut closing = shared.closing.subscribe();
            tokio::select! {
                () = hosts::forward(&shared.path, Box::new(stream)) => {}
                () = async { let _ = closing.wait_for(|closing| *closing).await; } => {}
                // What it passes on may hang, and would not see that.
                _ = from.closed() => {}
            }
            return;
        }
        let (Some(id), Ok((ours, theirs))) = (shared.network.device(from), UnixStream::pair())
        else {
            return;
        };
        // From here on it is like a connection to the Space's own socket.
        if shared.network.admitted.send((ours, id)).is_ok() {
            let _ = from.carry(stream, theirs).await;
        }
    }
}

/// Have devices reach this Space through the relay at `url` from now on. Those that are connected
/// hear of it at once, and others for a while where they knew it. After that they find it directly,
/// or by the address that `space.address` gives.
pub(super) async fn set_relay(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let network = &shared.network;
    let url = params["url"].as_str().unwrap_or_default();
    if !["https://", "http://"].iter().any(|s| url.starts_with(s)) {
        return Err(invalid("a relay's address starts with https:// or http://"));
    }
    if shared.providers.offline() {
        return Err(error(
            ErrorCode::OfflineModeBlocked,
            "this Space is offline, so it uses no relay",
        ));
    }
    let certificate = network.certificate(shared);
    let relay = choose(&network.official, Some(url), None, certificate);
    let relay = relay.into_iter().next();
    let signs_in = || {
        error(
            ErrorCode::Conflict,
            "run `sei relay login` to use that relay",
        )
    };
    let relay = relay.ok_or_else(signs_in)?;
    let now = network.meetings(shared);
    // A second connection with the Space's key would take the place of the first one.
    if now.iter().all(|now| now.ours != relay.ours) {
        let key = network
            .host(&shared.path)
            .await
            .map_err(internal)?
            .transport
            .private();
        let trial = Peer::bind(&key, Some(&[]), Some(&relay.ours), false).await;
        let trial = trial.map_err(|e| invalid(e.to_string()))?;
        let said = trial.relay_answer().await;
        trial.close().await;
        let why = match said {
            RelayState::Connected => None,
            RelayState::Refused(why) => Some(format!("does not let this Space in: {why}")),
            RelayState::Failed(why) => Some(format!("does not answer: {why}")),
            _ => Some("does not answer".to_owned()),
        };
        if let Some(why) = why {
            // Devices are told of it, so a wrong one would lead all of them away.
            let why = format!("nothing was changed, because that relay {why}");
            return Err(error(ErrorCode::HostUnreachable, &why));
        }
    }
    let lead = network.lead(shared, || network.choose(shared, &relay.theirs));
    lead.await.map_err(internal)?;
    Ok(json!({ "relay": relay.theirs }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_link::spaces::OFFICIAL;

    #[test]
    fn a_certificate_goes_to_the_official_relay_only_and_only_it_leads_there() {
        let relay = |endpoint: &str, public: Option<&str>| crate::provider::Relay {
            endpoint: endpoint.into(),
            public_endpoint: public.map(str::to_owned),
        };
        let own = relay("https://in.example/", Some("https://out.example"));
        let old = relay("wss://old.example", None);
        let certificate = || Some("signed".to_owned());
        let at = |chosen, config, certificate| {
            let all = choose(&[OFFICIAL.into()], chosen, config, certificate);
            (all.into_iter().next()).map(|at| (at.ours.url, at.ours.grant.is_some(), at.theirs))
        };
        let is = |ours: &str, shows, theirs: &str| Some((ours.into(), shows, theirs.into()));
        assert_eq!(at(None, None, None), None);
        assert_eq!(at(Some("wss://old.example"), Some(&old), None), None);
        let official = is(OFFICIAL, true, OFFICIAL);
        assert_eq!(at(None, None, certificate()), official);
        assert_eq!(at(None, Some(&old), certificate()), official);
        // Without a certificate it would only turn this Space away, also where the Owner chose it.
        assert_eq!(at(Some(OFFICIAL), None, certificate()), official);
        assert_eq!(at(Some(OFFICIAL), None, None), None);
        let named = relay(&format!("{OFFICIAL}/"), None);
        assert_eq!(at(None, Some(&named), None), None);
        let own_one = is("https://in.example", false, "https://out.example");
        assert_eq!(at(None, Some(&own), certificate()), own_one);
        assert_eq!(at(Some(OFFICIAL), Some(&own), None), own_one);
        let chosen = is("https://it.example", false, "https://it.example");
        assert_eq!(
            at(Some("https://it.example"), Some(&own), certificate()),
            chosen
        );

        let both = [OFFICIAL.to_owned(), "https://other.example".to_owned()];
        let at = |chosen, certificate| {
            let all = choose(&both, chosen, None, certificate).into_iter();
            all.map(|at| (at.ours.url, at.ours.grant.is_some()))
                .collect::<Vec<_>>()
        };
        let shown = both.clone().map(|url| (url, true));
        assert_eq!(at(None, certificate()), shown);
        // Whichever was named, and with nothing that only looks like one of them.
        assert_eq!(at(Some("https://other.example/"), certificate()), shown);
        assert_eq!(at(Some(&both[1]), None), []);
        for like in [
            "https://other.example:444",
            "http://other.example",
            "https://other.example.evil.test",
            "https://other.example/x",
            "https://it@other.example",
        ] {
            assert_eq!(at(Some(like), certificate()), [(like.into(), false)]);
        }
    }

    #[test]
    fn a_space_that_is_offline_opens_only_what_was_named() {
        let named = "192.168.1.2:7000".parse().unwrap();
        assert_eq!(sockets(None, true), []);
        assert_eq!(sockets(None, false).len(), 2);
        for offline in [true, false] {
            assert_eq!(sockets(Some(named), offline), [named]);
        }
    }
}
