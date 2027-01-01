//! The connection of a web page to a Space. A browser opens no connection that others could answer
//! directly, so this always leads through the Space's relay, which passes on what it cannot read.
//!
//! Nothing here writes a log: the address of the connection to a relay contains the grant.
use crate::{
    known::Known,
    link::{framed, read, unframed},
    offer::Offer,
    web::{thrown, wrong},
    wire::{
        self, CLIENT, DIAL, HEAD_START, LISTEN, PAIR, PATH_BEAT, PATH_IDLE, REFUSED, SILENT,
        STRANGER, STREAM_WINDOW, WINDOW, may_go_elsewhere,
    },
};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayProtocolVersion,
    RelayUrl, SecretKey, Watcher,
    endpoint::{
        ConnectError, ConnectingError, Connection, ConnectionError, QuicTransportConfig,
        TransportErrorCode, VarInt, presets,
    },
};
use js_sys::{Function, Uint8Array};
use n0_future::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout};
use sei_types::schema::DeviceKind;
use serde_json::{Value, json};
use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
    rc::Rc,
};
use tokio::sync::{mpsc, oneshot};
use wasm_bindgen::prelude::*;

/// Why the Space was not reached. `reason` is for programs, and the documentation lists them.
fn away(reason: &str, passes: bool, message: &str) -> String {
    json!({
        "code": "HOST_UNREACHABLE",
        "message": message,
        "details": { "reason": reason },
        "passes": passes,
    })
    .to_string()
}

/// What it means that a relay said no with `why`, of which the first word is agreed on with relays.
fn turned_away(why: &str) -> String {
    let word = why.split(':').next().unwrap_or_default();
    if word == "space-offline" {
        return away(
            "space_offline",
            true,
            "the Space's computer is not online now",
        );
    }
    // Only what a link gives ever ends.
    if word == "expired" {
        return away(
            "link_expired",
            false,
            "the relay does not accept this link. A link is good for five minutes, so make a new \
             one. If the relay does not accept that one either, the clock of the Space's computer \
             is wrong",
        );
    }
    // The relay's own words, which can be anything.
    let why: String = why.chars().filter(|c| !c.is_control()).take(200).collect();
    let why = format!("the relay does not let this device in: {why}");
    away("relay_refused", false, &why)
}

/// Why a connection ended, or was never there.
fn lost(e: &ConnectionError) -> String {
    let refused = |why| thrown(crate::Error::Refused(why));
    match e {
        ConnectionError::ApplicationClosed(close)
            if close.error_code == VarInt::from_u32(REFUSED) =>
        {
            refused(wire::refused(&close.reason))
        }
        ConnectionError::TransportError(e) if e.code == TransportErrorCode::crypto(STRANGER) => {
            refused(wire::mismatch())
        }
        _ => gone(),
    }
}

fn gone() -> String {
    away("lost", true, "the connection was lost")
}

/// An endpoint of this device's, and its connection to the Space.
#[wasm_bindgen]
pub struct Way {
    endpoint: Endpoint,
    over: Connection,
    known: Known,
    /// The relay that it goes through.
    url: String,
    /// What a relay said, if this side ended the connection for that.
    decided: Rc<OnceCell<String>>,
}

impl Way {
    /// Wait until the Space does not answer here any more, and does at another of its relays. That one
    /// is tried first from then on. Or until a relay decides about this device: whoever uses this way
    /// hears that, and no other relay gets around it.
    async fn better_elsewhere(&self) {
        let answers = || {
            let heard = self.over.stats().frame_rx;
            heard.acks + heard.path_acks
        };
        let mut relays = self.endpoint.home_relay_status();
        let mut decision = || {
            let relays = relays.get();
            let why = relays.first()?.auth_denied_reason()?;
            (!may_go_elsewhere(why)).then(|| turned_away(why))
        };
        let mut told = self.endpoint.home_relay_status();
        let mut listen = interval_at(Instant::now() + LISTEN, LISTEN);
        listen.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (mut before, mut silent) = (0, 0);
        loop {
            let look = tokio::select! {
                _ = listen.tick() => true,
                Ok(_) = told.updated() => false,
            };
            if let Some(why) = decision() {
                return self.decide(why);
            }
            if !look {
                continue;
            }
            let now = answers();
            silent = if now == before { silent + 1 } else { 0 };
            before = now;
            if silent < SILENT {
                continue;
            }
            silent = 0;
            let others = self.known.paths.relays().filter(|url| **url != self.url);
            for url in others {
                // This protocol does nothing there by itself.
                let there = by(&self.known, url, PAIR, true).await;
                let there = match there {
                    Ok(probe) => {
                        probe.close().await;
                        Ok(())
                    }
                    Err(why) => Err(why),
                };
                if answers() != before {
                    break;
                }
                match (decision(), there) {
                    (Some(why), _) | (None, Err((why, false))) => return self.decide(why),
                    (None, Ok(())) => {
                        let at = (self.known.endpoint.clone(), url.clone());
                        LAST.with_borrow_mut(|last| last.insert(at.0, at.1));
                        return;
                    }
                    (None, Err(_)) => {}
                }
            }
        }
    }

    fn decide(&self, why: String) {
        let _ = self.decided.set(why);
    }
}

#[wasm_bindgen]
impl Way {
    /// Connect to the Space that `known` is about. There must be no other way with its key by then:
    /// a relay serves only the newest, and does not tell the others.
    pub async fn dial(known: String) -> Result<Way, String> {
        reach(&serde_json::from_str(&known).map_err(wrong)?, CLIENT).await
    }

    /// Open a stream. What goes first when not everything fits is decided by `class`: 0 is for
    /// control, 1 for terminals, and 2 for files and for watching. `say` gets each piece that
    /// arrives, and at last, as text, why nothing more comes.
    pub fn open(&self, class: u8, say: Function) -> Stream {
        let (send, mut asked) = mpsc::unbounded_channel::<Vec<u8>>();
        let (end, mut ended) = oneshot::channel::<()>();
        let (over, decided) = (self.over.clone(), self.decided.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let carried = async {
                let (mut send, mut recv) = over.open_bi().await.map_err(|e| lost(&e))?;
                let _ = send.set_priority(-i32::from(class));
                let outward = async {
                    send.write_all(&[class]).await.ok()?;
                    while let Some(bytes) = asked.recv().await {
                        send.write_all(&bytes).await.ok()?;
                    }
                    Some(())
                };
                let inward = async {
                    while let Ok(Some(piece)) = recv.read_chunk(64 << 10).await {
                        let _ = say.call1(&JsValue::NULL, &Uint8Array::from(&*piece));
                    }
                };
                tokio::select! {
                    () = inward => {}
                    // It is the end of the other direction too, but what arrived counts.
                    Some(()) = outward => {}
                    _ = &mut ended => {}
                }
                // Without this it would only be half closed, and the Space would go on.
                let _ = send.reset(VarInt::from_u32(0));
                Ok(())
            };
            // The connection knows why, and the stream does not.
            let why = match carried.await {
                Err(why) => why,
                Ok(()) => over.close_reason().map_or_else(gone, |e| lost(&e)),
            };
            let why = decided.get().cloned().unwrap_or(why);
            let _ = say.call1(&JsValue::NULL, &why.into());
        });
        Stream { send, _end: end }
    }

    /// Wait until it ended. It is ended when another relay leads to the Space and this one does not, and
    /// when a relay decided that this device does not get through.
    pub async fn closed(&self) {
        tokio::select! {
            _ = self.over.closed() => {}
            () = self.better_elsewhere() => self.over.close(VarInt::from_u32(0), b""),
        }
    }

    /// End it. The Space hears of it, as far as it can be reached.
    pub async fn close(&self) {
        self.endpoint.close().await;
    }
}

/// Bytes in both directions, one of many on a connection. It ends when this is freed.
#[wasm_bindgen]
pub struct Stream {
    send: mpsc::UnboundedSender<Vec<u8>>,
    _end: oneshot::Sender<()>,
}

#[wasm_bindgen]
impl Stream {
    pub fn send(&self, bytes: Vec<u8>) {
        // If it has ended, `say` was told.
        let _ = self.send.send(bytes);
    }
}

/// Answer the invitation in `link`. Gives the text to keep, which holds a private key.
#[wasm_bindgen]
pub async fn pair(link: String, label: String) -> Result<String, String> {
    let offer = Offer::parse(&link).map_err(wrong)?;
    let known = Known::new("web", &offer).map_err(wrong)?;
    let ask = offer.pair(&label, DeviceKind::Web);
    let ask = serde_json::to_vec(&ask).map_err(wrong)?;
    let ask = framed(&ask).map_err(thrown)?;
    let mut answer = enrol(&known, &ask).await?;
    if answer.is_none() {
        // The Space may have let this key in. Then it says so again.
        answer = enrol(&known, &ask).await?;
    }
    let answer = answer.ok_or_else(gone)?;
    if let Ok(refused) = serde_json::from_value(answer["error"].clone()) {
        return Err(thrown(crate::Error::Refused(refused)));
    }
    let (known, _) = known.learned(&answer).map_err(wrong)?;
    serde_json::to_string(&known).map_err(wrong)
}

/// What the Space answers to an invitation, unless it is late or the connection is lost before.
async fn enrol(known: &Known, ask: &[u8]) -> Result<Option<Value>, String> {
    let way = reach(known, PAIR).await?;
    let answer = async {
        let (mut send, mut recv) = way.over.open_bi().await.ok()?;
        send.write_all(&[0]).await.ok()?;
        send.write_all(ask).await.ok()?;
        let mut heard = Vec::new();
        loop {
            if let Some(body) = unframed(&mut heard).transpose() {
                return body.and_then(|body| read(&body)).ok();
            }
            heard.extend_from_slice(&recv.read_chunk(64 << 10).await.ok()??);
        }
    };
    let answer = timeout(DIAL, answer).await.ok().flatten();
    let why = way.over.close_reason();
    way.close().await;
    match why {
        Some(e) if answer.is_none() => Err(lost(&e)),
        _ => Ok(answer),
    }
}

thread_local! {
    /// Through which relay each Space was reached last.
    static LAST: RefCell<HashMap<String, String>> = RefCell::default();
}

/// Connect through the first relay that leads to the Space. They are tried one after the other, and
/// what one of them decided about this device is not got around at the next.
async fn reach(known: &Known, protocol: &[u8]) -> Result<Way, String> {
    let last = LAST.with_borrow(|last| last.get(&known.endpoint).cloned());
    let mut urls: Vec<_> = known.paths.relays().collect();
    urls.sort_by_key(|url| Some(*url) != last.as_ref());
    let mut first = None;
    for (n, url) in urls.iter().enumerate() {
        let more = n + 1 < urls.len();
        match by(known, url, protocol, more).await {
            Ok(way) => {
                let at = (known.endpoint.clone(), (*url).clone());
                LAST.with_borrow_mut(|last| last.insert(at.0, at.1));
                return Ok(way);
            }
            Err((why, elsewhere)) => {
                // A decision tells more than that nobody was found before.
                if !elsewhere {
                    return Err(why);
                }
                let why = first.get_or_insert(why);
                if !more {
                    return Err(why.clone());
                }
            }
        }
    }
    // No relay is asked that nobody named.
    Err(away(
        "no_relay",
        false,
        "a web page reaches a Space only through a relay, and this Space uses none. Set one up on \
         its computer, such as with `sei relay login`, and make a new link",
    ))
}

/// Connect through the relay at `url`. An error says whether another one may be tried.
async fn by(known: &Known, url: &str, protocol: &[u8], more: bool) -> Result<Way, (String, bool)> {
    let never = |why: String| (why, false);
    let (key, host) = known.endpoint_keys().map_err(|e| never(wrong(e)))?;
    let host = EndpointId::from_bytes(&host).map_err(|e| never(wrong(e)))?;
    // Neither the address nor the parser's message: whatever is in the text could be in them.
    let relay = (url.parse::<RelayUrl>().ok())
        .filter(|url| matches!(url.scheme(), "https" | "http"))
        .ok_or_else(|| never(wrong("the relay's address is not valid")))?;
    let mut config = RelayConfig::new(relay.clone(), None);
    if let Some(grant) = known.relay_grant() {
        config = config.with_auth_token(grant.to_owned());
    }
    let transport = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(0))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .stream_receive_window(VarInt::from_u32(STREAM_WINDOW))
        .receive_window(VarInt::from_u32(WINDOW))
        .default_path_max_idle_timeout(PATH_IDLE)
        .default_path_keep_alive_interval(PATH_BEAT);
    let endpoint = Endpoint::builder(presets::Minimal)
        .transport_config(transport.build())
        .secret_key(SecretKey::from_bytes(&key))
        .relay_mode(RelayMode::Custom(RelayMap::from_iter([config])))
        // An earlier one lets a relay pass this side's signature on to another relay.
        .min_relay_protocol_version(RelayProtocolVersion::V3)
        .bind()
        .await
        .map_err(|e| never(thrown(crate::Error::Broken(e.to_string()))))?;
    let to = EndpointAddr::new(host).with_relay_url(relay);
    match meet(&endpoint, to, protocol, more).await {
        Ok(over) => Ok(Way {
            endpoint,
            over,
            known: known.clone(),
            url: url.to_owned(),
            decided: Rc::default(),
        }),
        Err(why) => {
            endpoint.close().await;
            Err(why)
        }
    }
}

/// Connect, or say what stands in the way: at a relay that says no, this would go on in silence.
async fn meet(
    endpoint: &Endpoint,
    to: EndpointAddr,
    protocol: &[u8],
    more: bool,
) -> Result<Connection, (String, bool)> {
    let mut relays = endpoint.home_relay_status();
    let dial = endpoint.connect(to, protocol);
    let end = sleep(if more { HEAD_START } else { DIAL });
    tokio::pin!(dial, end);
    loop {
        let now = relays.get();
        let relay = now.first();
        if let Some(why) = relay.and_then(|relay| relay.auth_denied_reason()) {
            return Err((turned_away(why), may_go_elsewhere(why)));
        }
        let there = relay.is_some_and(|relay| relay.is_connected());
        let late = || {
            let why = match there {
                true => away(
                    "space_offline",
                    true,
                    "the Space's computer does not answer: it is not online now, or cannot reach the \
                 relay",
                ),
                false => away("relay_unreachable", true, "the relay cannot be reached"),
            };
            (why, true)
        };
        if more && relay.is_some_and(|relay| !relay.is_connected() && relay.last_error().is_some())
        {
            return Err(late());
        }
        tokio::select! {
            made = &mut dial => return made.map_err(|e| match e {
                ConnectError::Connection { source, .. }
                | ConnectError::Connecting {
                    source: ConnectingError::ConnectionError { source, .. },
                    ..
                } if !matches!(source, ConnectionError::TimedOut) => (lost(&source), false),
                _ => late(),
            }),
            () = &mut end => return Err(late()),
            Ok(_) = relays.updated() => {}
        }
    }
}
