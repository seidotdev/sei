//! Which devices may reach this Space and where it is for them: invitations, access and addresses.
//! Their connections are in [`peers`].
use super::*;
use data_encoding::{BASE64, HEXLOWER};
use sei_crypto::PublicKey;
use sei_link::{
    identity::{Host, read_private, write_private},
    notice,
    offer::{Offer, Pair, Paths},
};
use sei_store::DeviceStore;
use sei_types::{
    id::DeviceId,
    schema::{
        DeviceGrant, DeviceKind, DeviceRole, GrantTarget, PairedDevice, PairingMethod, Permission,
        RevocationReason,
    },
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, net::SocketAddr};
use tokio::{sync::watch, time::Instant};

const OFFER_LIFE: Duration = Duration::from_secs(5 * 60);
/// Wrong tokens an invitation outlives.
const TRIES: u8 = 5;
const OFFERS: usize = 16;
/// The relay that `sei space set-relay` chose. In an earlier version it could be empty.
pub(super) const RELAY_ON: &str = "relay-on";
/// The last time that was given out for an address of this Space.
const ADDRESSED: &str = "addressed-at";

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
    pub(super) official: Vec<String>,
    /// Where the Space waits beside the relay of `reached`.
    pub(super) beside: Mutex<Vec<(String, Arc<sei_link::peer::Peer>)>>,
    pub(super) service: String,
    /// Whom tests ask in place of the public server that goes with the official relay.
    pub(super) stun: Option<String>,
    /// How long this Space still answers at a relay that it left.
    pub(super) behind: Duration,
    /// The folder with the page for `sei web`.
    // shortcut: only tests have one, until the page is built in.
    pub(super) page: Option<std::path::PathBuf>,
    host: tokio::sync::OnceCell<Host>,
    offers: Mutex<HashMap<String, Open>>,
    /// Held while an invitation that is used up becomes a device.
    enrolling: Arc<()>,
    /// Where this Space was when somebody last asked, and since when.
    pub(super) placed: tokio::sync::Mutex<Option<(Paths, i64)>>,
    /// Held to give out a time for an address.
    stamping: Mutex<()>,
    /// Told whenever devices, invitations or the relay switch changed.
    pub(super) changed: watch::Sender<()>,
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
            official: (sei_link::spaces::OFFICIALS.iter().map(|&url| url.into())).collect(),
            beside: Mutex::default(),
            behind: peers::BEHIND,
            service: relay::SERVICE.into(),
            stun: None,
            page: None,
            host: Default::default(),
            offers: Mutex::default(),
            enrolling: Arc::default(),
            placed: Default::default(),
            stamping: Default::default(),
            changed: Default::default(),
            reached: Default::default(),
            here: Mutex::default(),
            admitted,
        }
    }

    /// Milliseconds since 1970, and more than any before, even if the clock was put back. It is written
    /// down first, so the next daemon knows of it too.
    pub(super) fn stamp(&self, shared: &Shared) -> io::Result<i64> {
        let _one = self.stamping.lock().unwrap();
        let file = shared.path.join(ADDRESSED);
        let last: i64 = match read_private(&file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            read => read?,
        };
        let after = last.checked_add(1);
        let after = after.ok_or_else(|| io::Error::other(format!("no time is after {last}")))?;
        let next = jiff::Timestamp::now().as_millisecond().max(after);
        write_private(&file, &next, true)?;
        Ok(next)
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
        let chosen: Value = serde_json::from_slice(&text).ok()?;
        chosen["url"].as_str().map(str::to_owned)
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

/// Where this Space is, signed, for devices that could not follow it by themselves.
pub(super) async fn address(shared: &View) -> Result<Value, SeiError> {
    let network = &shared.network;
    if !wanted(shared).await? {
        return Err(error(
            ErrorCode::Conflict,
            "no device is paired; invite one with `sei device pair`",
        ));
    }
    let host = network.host(&shared.path).await.map_err(internal)?;
    let address = notice::Address {
        space_id: shared.store.space_id().await?.to_string(),
        generation: shared.store.facts()?.generation,
        // Before looking, so that it is not later than a change which it does not have in it.
        at: network.stamp(shared).map_err(internal)?,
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

pub(super) fn revoked() -> SeiError {
    error(
        ErrorCode::DeviceRevoked,
        "this device was revoked; pair it again to use it",
    )
}

/// Use an invitation up for the device that holds `key`.
pub(super) async fn enrol(
    shared: &Shared,
    key: &PublicKey,
    pair: Pair,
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
    let known = ["allow", "scope", "label", "worker", "preset", "replace"];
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
    network.changed.send_replace(());
    let paths = match page {
        Some(url) => Paths {
            relay_url: Some(url.to_owned()),
            ..Paths::default()
        },
        None => match network.paths(shared).await {
            Ok(paths) => paths,
            Err(e) => {
                network.offers.lock().unwrap().remove(&id);
                network.changed.send_replace(());
                return Err(internal(e));
            }
        },
    };
    let trouble = network.reached().await.and_then(|now| now.trouble);
    if let (Some(why), None) = (&trouble, &paths.relay_url) {
        network.offers.lock().unwrap().remove(&id);
        network.changed.send_replace(());
        return Err(error(
            ErrorCode::Conflict,
            &format!("devices could not connect: {why}. Set another `listen` in config.toml"),
        ));
    }
    let offer = Offer {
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
        "direct_error": trouble,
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
    let session = || id.parse().map(SessionId::agent).ok();
    project.or_else(|| session().map(GrantTarget::Agent))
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
    // Without them it keeps those that it knows, and this connection goes on.
    let placed = shared.network.placed(shared).await;
    let placed = placed.inspect_err(|e| crate::log!("sei: devices hear of no new address: {e}"));
    let (mut paths, since) = placed.ok().unzip();
    if let (Some(paths), Some(url)) = (&mut paths, shared.network.page_of(id)) {
        (paths.relay_url, paths.other_relays) = (Some(url), Vec::new());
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
        "addressed_at": since.unwrap_or(0),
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
