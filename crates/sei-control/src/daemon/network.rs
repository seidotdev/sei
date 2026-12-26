//! How paired devices reach this Space: the listener, the way through a relay, and invitations.
//! A connection that got through is served like one on the Space's own socket, but as its device.
//! The present kind of connection is in [`peers`]; the listener and the relay here are for the
//! earlier one.
use super::*;
use data_encoding::{BASE64, HEXLOWER};
use sei_crypto::PublicKey;
use sei_link::{
    identity::Host,
    notice,
    offer::{Offer, Paths, Relay},
    remote::{self, Pair, Standing},
};
use sei_store::DeviceStore;
use sei_types::{
    id::DeviceId,
    schema::{
        DeviceGrant, DeviceKind, DeviceRole, DeviceTransport, GrantTarget, PairedDevice,
        PairingMethod, Permission, RevocationReason,
    },
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};
use tokio::{io::AsyncWrite, net::TcpListener, sync::watch, time::Instant};

const PORT: u16 = 7345;
const PUBLIC_RELAY: &str = "wss://relay.sei.dev";
const OFFER_LIFE: Duration = Duration::from_secs(5 * 60);
/// Wrong tokens an invitation outlives.
const TRIES: u8 = 5;
const OFFERS: usize = 16;
/// Connections that have not proved who they are.
const UNKNOWN: usize = 64;
/// There if the Owner switched the relay on.
pub(super) const RELAY_ON: &str = "relay-on";

/// Which relay, in that file. An empty one stands for the relay in `config.toml`, or the public one.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Switched {
    /// Chosen with `sei space set-relay`.
    url: Option<String>,
    /// Those before it, for devices that have not heard of the change.
    previous: Vec<String>,
    /// When it changed. A device that was here later knows.
    at: Option<String>,
}

/// An invitation that nobody has used yet.
struct Open {
    token: [u8; 32],
    until: Instant,
    failures: u8,
    label: Option<String>,
    grants: Vec<DeviceGrant>,
    /// For a machine that runs Sessions, which gets no permission for anything else.
    worker: bool,
    /// For this device, which was paired before keys changed, to go on as itself.
    replaces: Option<(DeviceId, DeviceKind)>,
    /// The device that made it.
    by: Option<DeviceId>,
}

pub(super) struct Network {
    pub(super) listen: Option<SocketAddr>,
    pub(super) names: Vec<String>,
    pub(super) origins: Vec<String>,
    pub(super) relay: Option<crate::provider::Relay>,
    /// The relay that the Owner has to sign in for, and where.
    pub(super) official: String,
    pub(super) service: String,
    /// The folder with the page for `sei web`.
    // shortcut: only tests have one, until the page is built in.
    pub(super) page: Option<std::path::PathBuf>,
    host: tokio::sync::OnceCell<Host>,
    offers: Mutex<HashMap<String, Open>>,
    /// Held while an invitation that is used up becomes a device.
    enrolling: Arc<()>,
    /// Told whenever devices, invitations or the relay switch changed.
    pub(super) changed: watch::Sender<()>,
    /// Where it listens now, or why it does not.
    bound: watch::Sender<Option<Result<SocketAddr, String>>>,
    pub(super) reached: watch::Sender<Option<peers::Reached>>,
    /// The devices that are connected, and possibly some that were. A page on this machine comes
    /// through the small relay at the address that is with it.
    pub(super) here: Mutex<Vec<(DeviceId, sei_link::peer::Connection, Option<String>)>>,
    /// Connections for the daemon to serve.
    pub admitted: tokio::sync::mpsc::UnboundedSender<(UnixStream, DeviceId)>,
}

impl Network {
    pub fn new(
        config: &crate::provider::Config,
        admitted: tokio::sync::mpsc::UnboundedSender<(UnixStream, DeviceId)>,
    ) -> Self {
        Self {
            listen: config.listen,
            names: config.host_names.clone(),
            origins: config.web_origins.clone(),
            relay: config.relay.clone(),
            official: peers::OFFICIAL.into(),
            service: relay::SERVICE.into(),
            page: None,
            host: Default::default(),
            offers: Mutex::default(),
            enrolling: Arc::default(),
            changed: Default::default(),
            bound: Default::default(),
            reached: Default::default(),
            here: Mutex::default(),
            admitted,
        }
    }

    /// The Space's keys. They are made with the first invitation, not before.
    pub(super) async fn host(&self, home: &Path) -> io::Result<&Host> {
        self.host
            .get_or_try_init(|| async { Host::open(home) })
            .await
    }

    /// What was chosen with `sei space set-relay`.
    pub(super) fn chosen(&self, shared: &Shared) -> Option<String> {
        let text = std::fs::read(shared.path.join(RELAY_ON)).ok()?;
        serde_json::from_slice::<Switched>(&text).ok()?.url
    }

    fn relay_on(&self, shared: &Shared) -> Option<Switched> {
        let old = |url: String| peers::is_old(&url);
        if shared.providers.offline() || !self.chosen(shared).is_none_or(old) {
            return None;
        }
        let text = std::fs::read(shared.path.join(RELAY_ON)).ok()?;
        if text.is_empty() {
            return Some(Switched::default());
        }
        (serde_json::from_slice(&text))
            .inspect_err(|e| crate::log!("sei: the relay is off: {RELAY_ON} is damaged: {e}"))
            .ok()
    }

    /// Where this daemon waits for devices.
    fn endpoint(&self, switched: &Switched) -> String {
        let usual = || (self.relay.as_ref()).map_or(PUBLIC_RELAY, |relay| &relay.endpoint);
        let url = switched.url.as_deref().unwrap_or_else(usual);
        url.trim_end_matches('/').to_owned()
    }

    /// Where devices can find this Space now.
    async fn paths(&self, shared: &Shared) -> io::Result<Paths> {
        let mut paths = Paths::default();
        self.lead(shared, &mut paths).await;
        if let Some(Ok(at)) = &*self.bound.borrow() {
            let ips: Vec<IpAddr> = match at.ip().is_unspecified() {
                true => (peers::own_addresses())
                    .filter(|ip| ip.is_ipv4() || at.is_ipv6())
                    .collect(),
                false => vec![at.ip()],
            };
            let url = |ip| format!("ws://{}", SocketAddr::new(ip, at.port()));
            paths.direct = ips.into_iter().map(url).collect();
        }
        if let Some(switched) = self.relay_on(shared) {
            let public = (self.relay.as_ref())
                .and_then(|relay| relay.public_endpoint.clone())
                .filter(|_| switched.url.is_none());
            paths.relay = Some(Relay {
                url: public.unwrap_or_else(|| self.endpoint(&switched)),
                route: self.host(&shared.path).await?.route(),
            });
        }
        Ok(paths)
    }

    pub(super) fn expire(&self) -> Option<Instant> {
        let mut offers = self.offers.lock().unwrap();
        offers.retain(|_, offer| offer.until > Instant::now());
        offers.values().map(|offer| offer.until).min()
    }

    /// Nobody can use the invitation in `link` any more.
    pub(super) fn withdraw(&self, link: &str) {
        if let Ok(offer) = Offer::parse(link) {
            self.offers.lock().unwrap().remove(&offer.offer);
            self.changed.send_replace(());
        }
    }

    fn offer(&self, id: String, open: Open) -> Result<(), SeiError> {
        self.expire();
        let mut offers = self.offers.lock().unwrap();
        if offers.len() >= OFFERS {
            return Err(error(
                ErrorCode::RateLimited,
                "too many invitations are open; each one ends after 5 minutes",
            ));
        }
        offers.insert(id, open);
        Ok(())
    }

    /// Take the invitation that `pair` names out, so that two devices cannot both have it.
    fn take(&self, pair: &Pair) -> Result<Open, SeiError> {
        let refused = |message| error(ErrorCode::Unauthorized, message);
        self.expire();
        let mut offers = self.offers.lock().unwrap();
        let gone = || refused("this invitation was used, withdrawn or is too old; make a new one");
        let offer = offers.get_mut(&pair.offer).ok_or_else(gone)?;
        if <[u8; 32]>::from(Sha256::digest(&pair.token)) != offer.token {
            offer.failures += 1;
            if offer.failures >= TRIES {
                offers.remove(&pair.offer);
            }
            return Err(refused("that is not this invitation's token"));
        }
        if offer.worker != (pair.kind == DeviceKind::Worker) {
            return Err(refused(match offer.worker {
                true => {
                    "this invitation is for a machine that runs Sessions; use `sei worker join`"
                }
                false => "this invitation is not for a Worker; make one with `sei worker invite`",
            }));
        }
        if let Some((_, kind)) = offer.replaces.filter(|(_, kind)| *kind != pair.kind) {
            let kind = json!(kind);
            return Err(refused(&format!(
                "this invitation is for a device of the kind {kind} that was paired before, and \
                 this one is of another kind"
            )));
        }
        offers.remove(&pair.offer).ok_or_else(gone)
    }
}

/// Whether anybody may connect from elsewhere: a device that is paired, or one about to be. One that
/// has to be paired again cannot. This also keeps the daemon up, for a phone that is only out of reach now.
pub(super) async fn wanted(shared: &Shared) -> Result<bool, SeiError> {
    let network = &shared.network;
    let invited = network.expire().is_some() || Arc::strong_count(&network.enrolling) > 1;
    let devices = shared.store.devices().await?;
    let can = |device: &PairedDevice| device.revoked_at.is_none() && !device.needs_pairing();
    Ok(invited || devices.iter().any(can))
}

/// Keep the Space reachable for as long as that is wanted.
pub(super) async fn run(shared: Arc<Shared>) {
    tokio::join!(peers::run(&shared), listen(&shared));
}

/// The same for the earlier kind of connection.
async fn listen(shared: &Arc<Shared>) {
    let network = &shared.network;
    let at = (network.listen).unwrap_or((Ipv4Addr::LOCALHOST, PORT).into());
    let mut changed = network.changed.subscribe();
    let mut closing = shared.closing.subscribe();
    let known = Arc::new(tokio::sync::Semaphore::new(UNKNOWN));
    // Held by each connection.
    let busy = Arc::new(());
    let mut listener: Option<TcpListener> = None;
    let mut relays: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    loop {
        changed.mark_unchanged();
        let open = wanted(shared).await.unwrap_or(false);
        let mut again = network.expire();
        if !open {
            listener = None;
            network.bound.send_replace(None);
        } else if listener.is_none() {
            // The daemon before this one may still have it.
            again = Some(Instant::now() + Duration::from_millis(200));
            let bound = match network.host(&shared.path).await {
                Ok(_) => TcpListener::bind(at).await,
                Err(e) => Err(e),
            };
            let bound = bound.and_then(|bound| Ok((bound.local_addr()?, bound)));
            let told = match bound {
                Ok((at, bound)) => {
                    listener = Some(bound);
                    again = network.expire();
                    Ok(at)
                }
                Err(e) => Err(format!("{at} cannot be used: {e}")),
            };
            if network.bound.borrow().as_ref() != Some(&told) {
                if let Err(why) = &told {
                    crate::log!("sei: devices cannot connect directly: {why}");
                }
                network.bound.send_replace(Some(told));
            }
        }
        let through = match open.then(|| network.relay_on(shared)).flatten() {
            Some(switched) => leave_previous(shared, switched).await,
            None => Vec::new(),
        };
        relays.retain(|url, task| {
            let stays = through.contains(url);
            if !stays {
                task.abort();
            }
            stays
        });
        for url in through {
            relays.entry(url.clone()).or_insert_with(|| {
                tokio::spawn(through_relay(
                    shared.clone(),
                    url,
                    known.clone(),
                    busy.clone(),
                ))
            });
        }
        loop {
            tokio::select! {
                accepted = async { listener.as_ref().expect("checked").accept().await },
                    if listener.is_some() =>
                {
                    let Ok((stream, peer)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    let ip = peer.ip().to_canonical();
                    let Some(slot) = known.clone().try_acquire_owned().ok()
                        .filter(|_| remote::private(ip)) else { continue };
                    let shared = shared.clone();
                    let busy = busy.clone();
                    tokio::spawn(async move {
                        let _busy = busy;
                        if let Ok(ws) = remote::accept(stream, &crate::interaction::bootstrap(&shared.protocols.spoken()), &shared.network.names, &shared.network.origins).await {
                            let path = remote::network(ip);
                            let _ = let_in(&shared, ws, path, slot).await;
                        }
                    });
                }
                _ = changed.changed() => break,
                () = async { tokio::time::sleep_until(again.expect("checked")).await },
                    if again.is_some() => break,
                () = async { let _ = closing.wait_for(|closing| *closing).await; } => {
                    drop(listener);
                    for relay in relays.values() {
                        relay.abort();
                    }
                    // Each ends by itself once what it carries has been answered.
                    while Arc::strong_count(&busy) > 1 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    return;
                }
            }
        }
    }
}

/// The relays to wait at now. An earlier one is left once every device was here after the change.
async fn leave_previous(shared: &Shared, mut switched: Switched) -> Vec<String> {
    if !switched.previous.is_empty()
        && let Ok(devices) = shared.store.devices().await
        && (devices.iter().filter(|device| device.revoked_at.is_none()))
            .all(|device| device.last_seen_at > switched.at)
    {
        switched.previous.clear();
        if let Err(e) =
            sei_link::identity::write_private(&shared.path.join(RELAY_ON), &switched, true)
        {
            crate::log!("sei: the change of relay is not finished: {e}");
        }
    }
    let mut urls = vec![shared.network.endpoint(&switched)];
    urls.append(&mut switched.previous);
    urls
}

/// Have devices reach this Space through another relay from now on. Those that are away find it
/// at the earlier one, or by the address that `space.address` gives.
pub(super) async fn set_relay(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let invalid = |message: &str| error(ErrorCode::InvalidParams, message);
    let network = &shared.network;
    let url = params["url"].as_str().unwrap_or_default();
    let url = url.trim_end_matches('/');
    if !["https://", "http://", "wss://", "ws://"]
        .iter()
        .any(|start| url.starts_with(start))
    {
        return Err(invalid("a relay's address starts with https:// or http://"));
    }
    if shared.providers.offline() {
        return Err(error(
            ErrorCode::OfflineModeBlocked,
            "this Space is offline, so it uses no relay",
        ));
    }
    if !peers::is_old(url) {
        return peers::set_relay(shared, url).await;
    }
    let host = network.host(&shared.path).await.map_err(internal)?;
    // Devices are told of it, so a wrong one would lead all of them away.
    remote::Waiting::at(url, &host.signing).await.map_err(|e| {
        error(
            ErrorCode::HostUnreachable,
            &format!("nothing was changed, because that relay does not answer: {e}"),
        )
    })?;
    let before = network.relay_on(shared);
    let mut switched = Switched {
        url: Some(url.to_owned()),
        previous: Vec::new(),
        at: Some(jiff::Timestamp::now().to_string()),
    };
    if let Some(before) = before {
        switched.previous = vec![network.endpoint(&before)];
        switched.previous.extend(before.previous);
        switched.previous.retain(|previous| previous != url);
    }
    sei_link::identity::write_private(&shared.path.join(RELAY_ON), &switched, true)
        .map_err(internal)?;
    network.changed.send_replace(());
    Ok(json!({ "relay": url, "previous": switched.previous }))
}

/// Where this Space is, signed, for devices that could not follow it by themselves.
pub(super) async fn address(shared: &View) -> Result<Value, SeiError> {
    let network = &shared.network;
    if !wanted(shared).await? {
        return Err(error(
            ErrorCode::Conflict,
            "no device is paired; invite one with `sei device pair`",
        ));
    }
    let mut bound = network.bound.subscribe();
    let _ = bound.wait_for(Option::is_some).await;
    let host = network.host(&shared.path).await.map_err(internal)?;
    let address = notice::Address {
        space_id: shared.store.space_id().await?.to_string(),
        generation: shared.store.facts()?.generation,
        at: jiff::Timestamp::now().as_millisecond(),
        paths: network.paths(shared).await.map_err(internal)?,
    };
    if address.paths == Paths::default() {
        return Err(error(
            ErrorCode::Conflict,
            "devices cannot reach this Space now; set `listen` in config.toml or use a relay",
        ));
    }
    let moves = crate::transfer::moves(&shared.path)?;
    let grant = network.provisional(shared, &address.paths).await;
    let grant = grant.map_err(internal)?;
    let notice = notice::Notice::new(moves, &address, &host.signing, grant).map_err(internal)?;
    let link = notice::encode(notice::LINK, &notice).map_err(internal)?;
    Ok(json!({ "link": link, "paths": address.paths }))
}

/// Wait at the relay for devices, and meet each of them there.
async fn through_relay(
    shared: Arc<Shared>,
    url: String,
    known: Arc<tokio::sync::Semaphore>,
    busy: Arc<()>,
) {
    let mut wait = Duration::from_millis(250);
    let mut said = false;
    loop {
        let since = Instant::now();
        let end = at_relay(&shared, &url, &known, &busy).await;
        if since.elapsed() > Duration::from_secs(60) {
            (wait, said) = (Duration::from_millis(250), false);
        }
        if let Err(e) = end
            && !std::mem::replace(&mut said, true)
        {
            crate::log!("sei: the relay at {url} is out of reach, trying again: {e}");
        }
        // Not all Spaces at once when a relay comes back.
        let jitter = sei_crypto::random::<1>().map_or(0, |[byte]| u32::from(byte));
        tokio::time::sleep(wait + wait * jitter / 512).await;
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

async fn at_relay(
    shared: &Arc<Shared>,
    url: &str,
    known: &Arc<tokio::sync::Semaphore>,
    busy: &Arc<()>,
) -> Result<(), LinkError> {
    let host = shared.network.host(&shared.path).await?;
    let mut told = remote::Waiting::at(url, &host.signing).await?;
    loop {
        let visit = told.next().await?;
        let Ok(slot) = known.clone().try_acquire_owned() else {
            continue;
        };
        let (shared, busy) = (shared.clone(), busy.clone());
        tokio::spawn(async move {
            let _busy = busy;
            if let Ok(Ok(ws)) = tokio::time::timeout(remote::HANDSHAKE, visit).await {
                let _ = let_in(&shared, ws, DeviceTransport::E2eeRelay, slot).await;
            }
        });
    }
}

/// Find out who connects, and serve a paired device until it leaves or loses its access.
async fn let_in<S: tokio::io::AsyncRead + AsyncWrite + Unpin>(
    shared: &Arc<Shared>,
    ws: remote::Socket<S>,
    path: DeviceTransport,
    unknown: tokio::sync::OwnedSemaphorePermit,
) -> Result<(), LinkError> {
    let host = shared.network.host(&shared.path).await?;
    let caller = remote::greet(ws, &host.noise).await?;
    let key = *caller.peer();
    let found = device(shared, &key).await?;
    let id = match found {
        Some(device) if device.revoked_at.is_some() => {
            caller.revoked().await;
            return Ok(());
        }
        Some(device) => device.id,
        None => {
            let Some(pair) = caller.greeting().pair else {
                caller.turn_away().await;
                return Ok(());
            };
            // Nothing it said counts until it answers what only it can read.
            let mut wire = caller.admit(Standing::Pairing).await?;
            let answer = match enrol(shared, &key, pair, Some(path)).await {
                Ok(id) => json!({ "device_id": id }),
                Err(e) => json!({ "error": e }),
            };
            wire.send(&answer).await?;
            wire.close().await;
            return Ok(());
        }
    };
    let wire = caller.admit(Standing::Paired).await?;
    drop(unknown);
    // Told of any change from before the check that follows.
    let changed = shared.network.changed.subscribe();
    let access = shared.store.access(id).await;
    let (Some(now), Some(access)) = (
        device(shared, &key).await?,
        access.map_err(LinkError::Refused)?,
    ) else {
        return Ok(());
    };
    shared
        .store
        .saw_device(id, Some(path))
        .await
        .map_err(LinkError::Refused)?;
    let (ours, theirs) = UnixStream::pair()?;
    if now.device_kind == DeviceKind::Worker {
        // Never served like a client, whatever it sends.
        tokio::spawn(hosts::serve_framed(shared.clone(), ours, id));
    } else if shared.network.admitted.send((ours, id)).is_err() {
        return Ok(());
    }
    let ended = wire
        .carry(theirs, unwelcome(shared, id, access, path, changed))
        .await;
    // It was told of the present relay, so an earlier one may have served its purpose.
    if (shared.network.relay_on(shared)).is_some_and(|relay| !relay.previous.is_empty()) {
        shared.network.changed.send_replace(());
    }
    ended
}

async fn device(shared: &Shared, key: &PublicKey) -> Result<Option<PairedDevice>, LinkError> {
    let found = shared.store.device_by_key(&BASE64.encode(key)).await;
    found.map_err(LinkError::Refused)
}

pub(super) fn revoked() -> SeiError {
    error(
        ErrorCode::DeviceRevoked,
        "this device was revoked; pair it again to use it",
    )
}

/// Waits until the device has no access any more, at all or this way, and gives what it is told
/// then.
async fn unwelcome(
    shared: &Shared,
    id: DeviceId,
    had: Vec<Vec<DeviceGrant>>,
    path: DeviceTransport,
    mut changed: watch::Receiver<()>,
) -> Vec<u8> {
    loop {
        let error = match shared.store.access(id).await {
            Ok(Some(_)) if path == DeviceTransport::E2eeRelay && shared.providers.offline() => {
                error(
                    ErrorCode::OfflineModeBlocked,
                    "this Space went offline, so it uses no relay",
                )
            }
            Ok(Some(has)) if has == had => {
                let _ = changed.changed().await;
                continue;
            }
            // What it follows may be beyond it now. It can come back at once.
            Ok(Some(_)) | Err(_) => return Vec::new(),
            Ok(None) => revoked(),
        };
        let reply = Reply::Failure { ok: Flag, error };
        // It names no request: whatever the device still waits for is not answered.
        let last = Envelope::Response {
            id: String::new(),
            reply,
        };
        return serde_json::to_vec(&last).unwrap_or_default();
    }
}

/// Use an invitation up for the device that holds `key`.
pub(super) async fn enrol(
    shared: &Shared,
    key: &PublicKey,
    pair: Pair,
    path: Option<DeviceTransport>,
) -> Result<DeviceId, SeiError> {
    let network = &shared.network;
    let _enrolling = network.enrolling.clone();
    let offer = network.take(&pair)?;
    let now = jiff::Timestamp::now();
    let id: DeviceId = (format!("dev_{}", ulid::Ulid::generate()).parse()).map_err(internal)?;
    let device = PairedDevice {
        id,
        host_id: shared.host,
        member_id: owner(shared).await?,
        label: offer.label.clone().unwrap_or(pair.label),
        device_kind: pair.kind,
        endpoint_id: BASE64.encode(key),
        signing_public_key: None,
        role: DeviceRole::Owner,
        scopes_json: offer.grants.clone(),
        paired_via: PairingMethod::CliToken,
        last_transport: path,
        last_seen_at: Some(now.to_string()),
        created_at: now.to_string(),
        revoked_at: None,
        revoked_reason: None,
        delegated_by: offer.by,
    };
    let stored = match offer.replaces {
        // It keeps its name and all that it had.
        Some((id, kind)) => (shared.store)
            .replace_device(id, kind, &device.endpoint_id)
            .await
            .map(|()| id),
        None => shared.store.pair_device(device).await.map(|()| id),
    };
    let id = stored.inspect_err(|_| {
        network
            .offers
            .lock()
            .unwrap()
            .insert(pair.offer.clone(), offer);
    })?;
    network.changed.send_replace(());
    Ok(id)
}

/// Every device belongs to the one Owner.
async fn owner(shared: &Shared) -> Result<String, SeiError> {
    let devices = shared.store.devices().await?;
    Ok((devices.into_iter().next()).map_or(LOCAL_OWNER.to_owned(), |device| device.member_id))
}

/// Invite one device. Another device can only give what it has itself, and only while it has it.
/// With `page`, it is for a page on this machine, which knows no way but the small relay there.
pub(super) async fn invite(
    shared: &View,
    params: &Value,
    page: Option<&str>,
) -> Result<Value, SeiError> {
    let known = [
        "allow", "scope", "label", "relay", "worker", "preset", "replace",
    ];
    knows(params, &known)?;
    let by = match shared.caller {
        Caller::Local(_) => None,
        Caller::Device(id) => Some(id),
    };
    if params["preset"]
        .as_str()
        .is_some_and(|preset| preset != "owner")
    {
        return Err(error(
            ErrorCode::ScopeForbidden,
            "only your own devices can be paired; use --preset owner",
        ));
    }
    let replaces = match params["replace"].is_null() {
        true => None,
        false => Some(replaced(shared, params).await?),
    };
    let worker = match replaces {
        Some((_, kind)) => kind == DeviceKind::Worker,
        None => params["worker"] == true,
    };
    let grants = match worker {
        true => Vec::new(),
        false => grants(shared.store.space_id().await?, params)?,
    };
    if by.is_some() && worker {
        return Err(error(
            ErrorCode::ScopeForbidden,
            "a machine that runs Sessions can only be invited on the Space's own machine",
        ));
    }
    let checked = shared.store.check_grants(grants.clone(), by).await;
    checked.map_err(|e| match e.code {
        ErrorCode::ScopeForbidden if by.is_some() => error(
            e.code,
            "a device can only give others what it has itself, where it has access.delegate",
        ),
        _ => e,
    })?;
    let network = &shared.network;
    let host = network.host(&shared.path).await.map_err(internal)?;
    let marker = shared.path.join(RELAY_ON);
    if params["relay"] == true {
        if shared.providers.offline() {
            return Err(error(
                ErrorCode::OfflineModeBlocked,
                "this Space is offline, so it uses no relay",
            ));
        }
        if !marker.exists() {
            if by.is_some() {
                return Err(error(
                    ErrorCode::ScopeForbidden,
                    "whether this Space uses a relay is decided on its own machine",
                ));
            }
            std::fs::write(&marker, []).map_err(internal)?;
        }
    }
    let (id, token) = (random()?, random()?);
    let open = Open {
        token: Sha256::digest(&token).into(),
        until: Instant::now() + OFFER_LIFE,
        failures: 0,
        label: params["label"].as_str().map(str::to_owned),
        grants,
        worker,
        replaces,
        by,
    };
    network.offer(id.clone(), open)?;
    let mut bound = network.bound.subscribe();
    network.changed.send_replace(());
    let _ = bound.wait_for(Option::is_some).await;
    let direct = bound.borrow_and_update().clone().expect("just seen");
    let paths = match page {
        Some(url) => Paths {
            relay_url: Some(url.to_owned()),
            ..Paths::default()
        },
        None => network.paths(shared).await.map_err(internal)?,
    };
    let trouble = network.reached().await.and_then(|now| now.trouble);
    if let (Err(_), Some(why), None, None) = (&direct, &trouble, &paths.relay, &paths.relay_url) {
        network.offers.lock().unwrap().remove(&id);
        network.changed.send_replace(());
        return Err(error(
            ErrorCode::Conflict,
            &format!("devices could not connect: {why}. Set another `listen` in config.toml"),
        ));
    }
    let offer = Offer {
        key: BASE64.encode(&host.noise.public()),
        endpoint: BASE64.encode(&host.transport.public()),
        signing: BASE64.encode(&host.signing.public()),
        grant: (network.provisional(shared, &paths).await).map_err(internal)?,
        offer: id,
        token,
        paths: paths.clone(),
    };
    Ok(json!({
        "link": offer.link().map_err(internal)?,
        "expires_in_secs": OFFER_LIFE.as_secs(),
        "paths": paths,
        "direct_error": trouble.or(direct.err()),
    }))
}

/// The device that an invitation is to replace, and its kind. It goes on as itself, so this gives no
/// new access and can only be done on the Space's own machine.
async fn replaced(shared: &View, params: &Value) -> Result<(DeviceId, DeviceKind), SeiError> {
    let invalid = |message: &str| error(ErrorCode::InvalidParams, message);
    if let Caller::Device(_) = shared.caller {
        return Err(error(
            ErrorCode::ScopeForbidden,
            "a device can only be replaced on the Space's own machine",
        ));
    }
    if ["allow", "scope", "label"]
        .iter()
        .any(|name| !params[name].is_null())
    {
        return Err(invalid(
            "a device that is replaced keeps its name and what it may do; change that later with \
             `sei device access`",
        ));
    }
    let id = params["replace"].as_str().and_then(|id| id.parse().ok());
    let id: DeviceId = id.ok_or_else(|| invalid("replace is a full device ID"))?;
    let device = (shared.store.devices().await?.into_iter()).find(|device| device.id == id);
    let device = device.ok_or_else(|| invalid("no such device"))?;
    if !device.needs_pairing() {
        return Err(error(
            ErrorCode::Conflict,
            match device.revoked_at {
                Some(_) => "that device was revoked; pair it as a new one",
                None => "that device is paired already and needs no replacement",
            },
        ));
    }
    if params["worker"] == true && device.device_kind != DeviceKind::Worker {
        return Err(invalid("that device is no Worker"));
    }
    Ok((id, device.device_kind))
}

pub(super) fn random() -> Result<String, SeiError> {
    let bytes = sei_crypto::random::<32>().map_err(internal)?;
    Ok(HEXLOWER.encode(&bytes))
}

fn target(id: &str) -> Option<GrantTarget> {
    let project = id.parse().map(GrantTarget::Project).ok();
    project.or_else(|| id.parse().map(GrantTarget::Agent).ok())
}

/// What `params` says that a device may do. Without a word on it, it may use the whole Space or
/// the projects and Sessions named, and not do what acts on the machine itself, sets up work or
/// gives access on.
fn grants(space: sei_types::id::SpaceId, params: &Value) -> Result<Vec<DeviceGrant>, SeiError> {
    use Permission::*;
    let invalid = |message: &str| error(ErrorCode::InvalidParams, message);
    let targets: Vec<GrantTarget> = match &params["scope"] {
        Value::Null => Vec::new(),
        scope => (scope.as_array())
            .and_then(|scope| scope.iter().map(|id| target(id.as_str()?)).collect())
            .ok_or_else(|| invalid("scope is a list of project and Session IDs"))?,
    };
    let whole = targets.is_empty();
    let permissions: Vec<Permission> = match &params["allow"] {
        Value::Null => {
            let usual = [
                WorkspaceRead,
                WorkspaceWrite,
                GateApprove,
                TerminalRead,
                TerminalWrite,
            ];
            let more: &[_] = match whole {
                true => &[DaemonRead, DaemonManage, AccessManage],
                false => &[],
            };
            [&usual, more].concat()
        }
        // To purge for good is never part of something else.
        allow if *allow == json!(["all"]) => (Permission::ALL.into_iter())
            .filter(|p| *p != HistoryPurge && (whole || p.has_parts()))
            .collect(),
        allow => serde_json::from_value(allow.clone()).map_err(|_| {
            let all = Permission::ALL.map(|p| json!(p).as_str().unwrap_or_default().to_owned());
            invalid(&format!("allow is a list of: all, {}", all.join(", ")))
        })?,
    };
    if permissions.is_empty() {
        return Err(invalid("allow names nothing"));
    }
    if let Some(part) = permissions.iter().find(|p| !whole && !p.has_parts()) {
        let name = json!(part);
        return Err(invalid(&format!(
            "{name} is only given for the whole Space, not with a scope"
        )));
    }
    let targets = match whole {
        true => vec![GrantTarget::Space(space)],
        false => targets,
    };
    let each =
        |target| (permissions.iter()).map(move |&permission| DeviceGrant { permission, target });
    Ok(targets.into_iter().flat_map(each).collect())
}

/// Give a paired device other access than it has. Its connection ends, and it finds the new
/// access when it comes back.
pub(super) async fn set_access(view: &View, params: &Value) -> Result<Value, SeiError> {
    knows(params, &["device_id", "allow", "scope"])?;
    let id = device_id(params)?;
    if params["allow"].is_null() {
        return Err(error(
            ErrorCode::InvalidParams,
            "allow is required: all that this device may do from now on",
        ));
    }
    let grants = grants(view.store.space_id().await?, params)?;
    let by = match view.caller {
        Caller::Local(_) => None,
        Caller::Device(id) => Some(id),
    };
    let set = view.store.set_access(id, grants.clone(), by).await;
    set.map_err(|e| match e.code {
        ErrorCode::Conflict => error(
            ErrorCode::InvalidParams,
            "no device with access has this ID",
        ),
        ErrorCode::ScopeForbidden if by.is_some() => error(
            e.code,
            "a device can only take access away, or add what it has itself to a device that it \
             let in",
        ),
        _ => e,
    })?;
    view.network.changed.send_replace(());
    Ok(json!({ "device_id": id, "access": grants }))
}

pub(super) fn device_id(params: &Value) -> Result<DeviceId, SeiError> {
    (params["device_id"].as_str())
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "a full device ID is required"))
}

pub(super) async fn list(view: &View) -> Result<Value, SeiError> {
    let told = |device: PairedDevice| {
        let mut told = json!(device);
        told["needs_pairing"] = json!(device.needs_pairing());
        told["way"] = json!(view.network.way(device.id));
        told
    };
    let devices = view.store.devices().await?;
    Ok(json!({ "devices": devices.into_iter().map(told).collect::<Vec<_>>() }))
}

pub(super) async fn revoke(view: &View, params: &Value) -> Result<Value, SeiError> {
    let id = device_id(params)?;
    let reason = match &params["reason"] {
        Value::Null => RevocationReason::ManualRevoke,
        reason => serde_json::from_value(reason.clone()).map_err(|_| {
            error(
                ErrorCode::InvalidParams,
                "reason is lost_device, manual_revoke or rotated",
            )
        })?,
    };
    if let Err(e) = view.store.revoke_device(id, reason).await {
        // Asked again, such as after a lost answer.
        let devices = view.store.devices().await?;
        let device = devices.into_iter().find(|device| device.id == id);
        if device.is_none() {
            return Err(error(ErrorCode::InvalidParams, "no such device"));
        }
        if device.is_some_and(|device| device.revoked_at.is_none()) {
            return Err(e);
        }
    }
    view.network.changed.send_replace(());
    // Its inputs that waited are paused now.
    view.queues.send_replace(());
    Ok(json!({ "device_id": id, "revoked": true }))
}

/// What a device learns when it connects.
pub(super) async fn greeting(shared: &Shared, id: DeviceId) -> Result<Value, SeiError> {
    let devices = shared.store.devices().await?;
    let device = devices.into_iter().find(|device| device.id == id);
    let mut paths = shared.network.paths(shared).await.map_err(internal)?;
    if let Some(url) = shared.network.page_of(id) {
        paths.relay_url = Some(url);
    }
    let host = shared.network.host(&shared.path).await.map_err(internal)?;
    let grant = match &device {
        Some(device) => (shared.network.device_grant(shared, device).await).map_err(internal)?,
        None => None,
    };
    let mut greeting = json!({
        "grant": grant,
        "device": device,
        "space_id": shared.store.space_id().await?,
        "generation": shared.store.facts()?.generation,
        "signing": host.keys().signing,
        "paths": paths,
    });
    if let Some(Held::Moved(handoff)) = &shared.held {
        greeting["moved"] = json!(handoff);
    }
    Ok(greeting)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network() -> Network {
        let (admitted, _) = tokio::sync::mpsc::unbounded_channel();
        Network::new(&crate::provider::Config::default(), admitted)
    }

    fn open() -> Open {
        Open {
            token: Sha256::digest("token").into(),
            until: Instant::now() + OFFER_LIFE,
            failures: 0,
            label: None,
            grants: Vec::new(),
            worker: false,
            replaces: None,
            by: None,
        }
    }

    fn pair(offer: &str) -> Pair {
        Pair {
            offer: offer.into(),
            token: "token".into(),
            label: String::new(),
            kind: DeviceKind::Ios,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_invitation_ends_after_five_minutes_and_sixteen_are_open_at_once() {
        let network = network();
        for n in 0..16 {
            network.offer(n.to_string(), open()).unwrap();
        }
        let more = network.offer("more".into(), open()).unwrap_err();
        assert_eq!(more.code, ErrorCode::RateLimited);
        tokio::time::advance(Duration::from_secs(299)).await;
        assert!(network.take(&pair("0")).is_ok());
        network.offer("more".into(), open()).unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        let late = network.take(&pair("1")).err().unwrap();
        assert_eq!(late.code, ErrorCode::Unauthorized);
        assert!(network.take(&pair("more")).is_ok());
    }
}
