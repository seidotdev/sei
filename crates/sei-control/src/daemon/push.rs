//! Notices for phones whose application is asleep. A gateway brings them, and all that it learns
//! is that there is one: the text is sealed for the phone, and each registration has a name and a
//! key of its own. Nothing is sent, not even a name looked up, unless config.toml names a gateway.
use super::*;
use data_encoding::{BASE64, BASE64URL_NOPAD};
use futures_util::future::join_all;
use hyper::{
    Request,
    header::{HeaderName, HeaderValue},
};
use notices::{Notice, Pace};
use sei_crypto::{PublicKey, Signer, push::seal};
use sei_link::identity::Host;
use sei_proxy::{Egress, Refused, Secret, through};
use sei_store::{AttentionStore, DeviceStore, PushStore, StopStore};
use sei_types::{
    push::{self, Provider},
    store::{FeedCard, Presence, PushRegistration, PushState},
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

const LOOK: Duration = Duration::from_secs(2);
const ANSWER: Duration = Duration::from_secs(20);
const LARGEST: usize = 16 * 1024;
/// After the gateway could not be used, and at most.
const WAIT: Duration = Duration::from_secs(30);
const LONGEST: Duration = Duration::from_secs(10 * 60);
/// A gateway forgets what no phone confirmed after five minutes.
const PENDING: i64 = 10 * 60;
/// Then a gateway that cannot be told of an end is left alone. It drops what nobody uses.
const TELL: i64 = 7 * 24 * 60 * 60;
/// Seconds after which nobody has to hear of it any more.
const TTL: u32 = 12 * 60 * 60;

pub(super) struct Push {
    /// What a registration remembers of it.
    name: String,
    egress: Egress,
}

/// What a gateway made of a request.
enum Said {
    Done(Value),
    /// It does not know that registration.
    Gone,
    /// The same will not go better: its status, and its word for why.
    No(u16, String),
    /// It was not reached, or is busy. Nobody knows whether it did it.
    Later(String),
}

impl Push {
    /// It may be in a private network, since the user named it.
    pub fn new(
        url: &url::Url,
        offline: Arc<std::sync::atomic::AtomicBool>,
        loopback: bool,
    ) -> std::io::Result<Self> {
        Ok(Self {
            name: url.as_str().trim_end_matches('/').to_owned(),
            egress: Egress::new(loopback, offline)?.named(),
        })
    }

    async fn ask(&self, key: &Signer, path: &str, body: &impl Serialize) -> Said {
        let broken = |e: &dyn std::fmt::Display| Said::Later(e.to_string());
        let body = match serde_json::to_vec(body) {
            Ok(body) => body,
            Err(e) => return broken(&e),
        };
        let signature = BASE64.encode(&key.sign(push::PURPOSE, &push::signed(path, &body)));
        let (Ok(value), Ok(url)) = (
            HeaderValue::from_str(&signature),
            format!("{}{path}", self.name).parse::<url::Url>(),
        ) else {
            return broken(&"its address cannot be used");
        };
        let secret = Secret::new(HeaderName::from_static(push::SIGNATURE), value, &signature);
        let request = Request::post("/")
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(proxy::whole(body));
        let request = match request {
            Ok(request) => request,
            Err(e) => return broken(&e),
        };
        let asked = async {
            let answer = through::send(&self.egress, &url, &secret, request).await?;
            let status = answer.status().as_u16();
            let body = proxy::all_of(answer.into_body(), LARGEST).await;
            Ok::<_, Refused>((status, body.map_err(Refused::Lost)?))
        };
        let (status, body) = match tokio::time::timeout(ANSWER, asked).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(Refused::Unreached(why) | Refused::Lost(why))) => return Said::Later(why),
            Ok(Err(Refused::Address(why))) => return broken(&why),
            Ok(Err(Refused::Elsewhere)) => return broken(&"it only names another place"),
            Err(_) => return broken(&"no answer in time"),
        };
        let said: Value = serde_json::from_slice(&body).unwrap_or_default();
        let why = said["error"].as_str().unwrap_or_default();
        match status {
            200 | 202 => Said::Done(said),
            410 => Said::Gone,
            429 | 500.. => Said::Later(format!("it answered {status}")),
            // Only words are repeated, since anything can answer at an address.
            _ => Said::No(status, {
                let word = why.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
                if word { why } else { "" }.to_owned()
            }),
        }
    }
}

fn invalid(message: &str) -> SeiError {
    error(ErrorCode::InvalidParams, message)
}

fn public(host: &Host) -> String {
    BASE64.encode(&host.signing.public())
}

/// The key that signs for one registration.
fn sender(host: &Host, salt: &str) -> Result<Signer, SeiError> {
    sei_crypto::push::sender(&host.signing, salt.as_bytes()).map_err(internal)
}

/// The gateway, if one is to be used now.
fn gateway(shared: &Shared) -> Result<&Push, SeiError> {
    let gateway = shared.push.as_ref().ok_or_else(|| {
        error(
            ErrorCode::Conflict,
            "this Space sends no notices to phones; name a gateway under [push] in config.toml",
        )
    })?;
    match gateway.egress.offline() {
        true => Err(error(
            ErrorCode::OfflineModeBlocked,
            "this Space is offline, so it sends nothing to phones",
        )),
        false => Ok(gateway),
    }
}

/// A phone speaks for itself alone.
fn itself(view: &View) -> Result<DeviceId, SeiError> {
    match view.caller {
        Caller::Device(id) => Ok(id),
        Caller::Local(_) => Err(error(
            ErrorCode::ScopeForbidden,
            "only the phone itself can do this, over its own connection",
        )),
    }
}

fn unreached(why: &str) -> SeiError {
    let message = format!("the push gateway cannot be used now: {why}");
    error(ErrorCode::HostUnreachable, &message)
}

/// Whether a registration still leads to `gateway`, and this Space can still sign for it.
fn ours(one: &PushRegistration, gateway: &Push, host: &Host) -> bool {
    one.gateway == gateway.name && one.space_key == public(host)
}

/// Begin to send notices to the phone that asks. What it has to give back comes to it as a notice.
pub(super) async fn register(view: &View, params: &Value) -> Result<Value, SeiError> {
    let device = itself(view)?;
    let gateway = gateway(view)?;
    let provider: Provider = serde_json::from_value(params["provider"].clone())
        .map_err(|_| invalid("provider is apns or fcm"))?;
    let token = params["token"].as_str().filter(|token| !token.is_empty());
    let token = token.ok_or_else(|| invalid("token is what Apple or Google gave the phone"))?;
    let given = params["push_key"].as_str().unwrap_or_default();
    let key = BASE64.decode(given.as_bytes()).ok();
    let key: PublicKey = key
        .and_then(|key| key.try_into().ok())
        .ok_or_else(|| invalid("push_key is a public X25519 key in base64"))?;
    let devices = view.store.devices().await?;
    if (devices.iter()).any(|one| {
        BASE64
            .decode(one.noise_public_key.as_bytes())
            .ok()
            .as_deref()
            == Some(&key[..])
    }) {
        return Err(invalid(
            "push_key is the key of a connection; make another one for notices alone",
        ));
    }
    let host = view.network.host(&view.path).await.map_err(internal)?;
    // A key that nothing can be sealed for.
    seal(&host.signing, &key, "", b"").map_err(|_| invalid("push_key is no usable key"))?;
    let salt = BASE64URL_NOPAD.encode(&sei_crypto::random::<16>().map_err(internal)?);
    let signer = sender(host, &salt)?;
    let body = push::Register {
        sender: BASE64.encode(&signer.public()),
        provider,
        token: token.to_owned(),
        at: jiff::Timestamp::now().as_millisecond(),
    };
    let said = match gateway.ask(&signer, push::REGISTER, &body).await {
        Said::Done(said) => said,
        Said::Gone => return Err(unreached("it answered 410")),
        Said::Later(why) => return Err(unreached(&why)),
        Said::No(422, _) => {
            return Err(invalid(
                "the gateway cannot send to that token: it is no token of its application, or it \
                 has no account with that provider",
            ));
        }
        Said::No(status, why) => return Err(unreached(&format!("it answered {status} {why}"))),
    };
    let said: push::Registered = serde_json::from_value(said)
        .map_err(|_| unreached("what answers there is no push gateway"))?;
    let new = PushRegistration {
        id: said.registration.clone(),
        device_id: device,
        provider,
        gateway: gateway.name.clone(),
        space_key: public(host),
        salt,
        push_key: given.to_owned(),
        state: PushState::Pending,
        told: None,
        since: String::new(),
        age_seconds: 0,
    };
    view.store.push_begin(new).await?;
    Ok(
        json!({ "registration": said.registration, "expires_in": said.expires_in,
        "space_key": public(host) }),
    )
}

/// The phone gives back what came to it, so notices go there from now on.
pub(super) async fn confirm(view: &View, params: &Value) -> Result<Value, SeiError> {
    let device = itself(view)?;
    let gateway = gateway(view)?;
    let challenge = params["challenge"].as_str().filter(|text| !text.is_empty());
    let challenge = challenge.ok_or_else(|| invalid("challenge is what came to the phone"))?;
    let host = view.network.host(&view.path).await.map_err(internal)?;
    let over = || {
        error(
            ErrorCode::Conflict,
            "nothing waits to be confirmed; register this phone once more",
        )
    };
    let found = view.store.push_registrations().await?;
    let one = (found.into_iter())
        .find(|one| one.device_id == device && one.state == PushState::Pending)
        .filter(|one| ours(one, gateway, host))
        .ok_or_else(over)?;
    let seq = view.store.push_next(&one.id, PushState::Pending).await?;
    let body = push::Confirm {
        registration: one.id.clone(),
        seq: seq.ok_or_else(over)?,
        challenge: challenge.to_owned(),
    };
    match (gateway.ask(&sender(host, &one.salt)?, push::CONFIRM, &body)).await {
        Said::Done(_) => {}
        Said::Gone => {
            view.store.push_forget(&one.id).await?;
            return Err(over());
        }
        Said::No(_, why) if why == "wrong_challenge" => {
            return Err(invalid("that is not what was sent to the phone"));
        }
        Said::No(status, why) => return Err(unreached(&format!("it answered {status} {why}"))),
        Said::Later(why) => return Err(unreached(&why)),
    }
    // The device may have lost its access meanwhile.
    match view.store.push_confirmed(&one.id).await? {
        true => Ok(json!({ "registration": one.id })),
        false => Err(over()),
    }
}

/// How it stands: with every phone for the user of this machine, and for a phone with itself.
pub(super) async fn status(view: &View) -> Result<Value, SeiError> {
    let found = view.store.push_registrations().await?;
    let shown: Vec<_> = (found.iter())
        .filter(|one| one.state != PushState::Retired)
        .filter(|one| match view.caller {
            Caller::Device(id) => one.device_id == id,
            Caller::Local(_) => true,
        })
        .map(|one| {
            json!({ "registration": one.id, "device_id": one.device_id, "state": one.state,
                "provider": one.provider, "push_key": one.push_key, "since": one.since })
        })
        .collect();
    let off = gateway(view).err().map(|why| why.message);
    Ok(json!({ "off": off, "registrations": shown }))
}

/// Send nothing more to a phone. It can register once more.
pub(super) async fn unregister(view: &View, params: &Value) -> Result<Value, SeiError> {
    let named = &params["device_id"];
    let device = match view.caller {
        Caller::Device(id) if named.is_null() || *named == json!(id) => id,
        Caller::Device(_) => {
            return Err(error(
                ErrorCode::ScopeForbidden,
                "a phone can only end its own notices",
            ));
        }
        Caller::Local(_) => network::device_id(params)?,
    };
    let ended = view.store.push_retire(device).await?;
    Ok(json!({ "device_id": device, "ended": ended }))
}

/// What this daemon knows of a registration besides what is stored.
#[derive(Default)]
struct Phone {
    pace: Option<Pace>,
    wait: Duration,
    until: Option<Instant>,
}

impl Phone {
    fn later(&mut self) {
        self.wait = (self.wait * 2).clamp(WAIT, LONGEST);
        self.until = Some(Instant::now() + self.wait);
    }
}

pub(super) async fn run(shared: Arc<Shared>) {
    let (Some(gateway), None) = (&shared.push, &shared.held) else {
        return;
    };
    let mut phones: HashMap<String, Phone> = HashMap::new();
    let mut said = false;
    loop {
        tokio::time::sleep(LOOK).await;
        if gateway.egress.offline() {
            continue;
        }
        let looked = async {
            let found = shared.store.push_registrations().await?;
            // The keys of a Space are made when it first needs them.
            if found.is_empty() {
                return Ok(());
            }
            let host = shared.network.host(&shared.path).await.map_err(internal)?;
            let known: HashSet<_> = found.iter().map(|one| one.id.clone()).collect();
            phones.retain(|id, _| known.contains(id));
            known.into_iter().for_each(|id| {
                phones.entry(id).or_default();
            });
            let of: HashMap<_, _> = found.iter().map(|one| (one.id.as_str(), one)).collect();
            let all = phones.iter_mut().map(|(id, phone)| {
                let one = of[id.as_str()];
                serve(&shared, gateway, host, one, phone)
            });
            // One whose turn takes long holds up nobody else for longer than one answer.
            join_all(all).await.into_iter().collect::<Result<(), _>>()
        };
        match looked.await {
            Ok(()) => said = false,
            Err(e) if !std::mem::replace(&mut said, true) => {
                eprintln!("sei: notices for phones wait: {}", e.message);
            }
            Err(_) => {}
        }
    }
}

/// Do what one registration needs now.
async fn serve(
    shared: &Arc<Shared>,
    gateway: &Push,
    host: &Host,
    one: &PushRegistration,
    phone: &mut Phone,
) -> Result<(), SeiError> {
    let store = &shared.store;
    // Another gateway never heard of it, and other keys cannot sign for it.
    let old = match one.state {
        PushState::Pending => one.age_seconds > PENDING,
        PushState::Active => false,
        PushState::Retired => one.age_seconds > TELL,
    };
    if old || !ours(one, gateway, host) {
        return store.push_forget(&one.id).await;
    }
    if phone.until.is_some_and(|until| until > Instant::now()) {
        return Ok(());
    }
    let signer = sender(host, &one.salt)?;
    match one.state {
        PushState::Pending => Ok(()),
        PushState::Retired => {
            let Some(seq) = store.push_next(&one.id, PushState::Retired).await? else {
                return Ok(());
            };
            let body = push::Revoke {
                registration: one.id.clone(),
                seq,
            };
            match gateway.ask(&signer, push::REVOKE, &body).await {
                Said::Done(_) | Said::Gone => store.push_forget(&one.id).await,
                // It is refused each time, but by then it may be another gateway.
                Said::No(..) | Said::Later(_) => {
                    phone.later();
                    Ok(())
                }
            }
        }
        PushState::Active => tell(shared, gateway, host, one, phone, &signer).await,
    }
}

/// What the phone may see now, looked up as if it asked itself.
async fn seen(view: &View) -> Result<(Vec<FeedCard>, Presence, bool), SeiError> {
    let Caller::Device(device) = view.caller else {
        return Ok((Vec::new(), Presence::Active, false));
    };
    let access = view.shared.store.access(device).await?.unwrap_or_default();
    if !somewhere(&access, Permission::WorkspaceRead) {
        return Ok((Vec::new(), Presence::Active, false));
    }
    let stopped = !view.store.stops().await?.is_empty();
    Ok((
        feed::cards(view).await?,
        view.store.presence().await?,
        stopped,
    ))
}

async fn tell(
    shared: &Arc<Shared>,
    gateway: &Push,
    host: &Host,
    one: &PushRegistration,
    phone: &mut Phone,
    signer: &Signer,
) -> Result<(), SeiError> {
    let view = View {
        shared: shared.clone(),
        store: shared.store.clone(),
        caller: Caller::Device(one.device_id),
    };
    let key: PublicKey = (BASE64.decode(one.push_key.as_bytes()).ok())
        .and_then(|key| key.try_into().ok())
        .ok_or_else(|| internal("a stored push key is damaged"))?;
    let told = one.told.clone().unwrap_or_default();
    let mut pace = (phone.pace.take()).unwrap_or_else(|| Pace::from(&told));
    let (cards, mode, stopped) = seen(&view).await?;
    let due = pace.due(tokio::time::Instant::now(), mode, false, stopped, &cards);
    let mut result = Ok(());
    for (nth, notice) in due.iter().enumerate() {
        let sent = send(&view, gateway, host, one, signer, &key, notice).await;
        if let Ok(Sent::Yes) = sent {
            phone.wait = Duration::ZERO;
            continue;
        }
        // Neither this one nor those after it got out.
        due[nth..].iter().for_each(|notice| pace.undo(notice));
        phone.later();
        result = sent.map(|_| ());
        break;
    }
    let kept = pace.kept();
    if kept != told {
        shared.store.push_told(&one.id, &kept).await?;
    }
    phone.pace = Some(pace);
    result
}

enum Sent {
    /// Or nobody has to hear of it any more.
    Yes,
    No,
}

/// Send one notice, if it still holds now: it may have waited behind others.
async fn send(
    view: &View,
    gateway: &Push,
    host: &Host,
    one: &PushRegistration,
    signer: &Signer,
    key: &PublicKey,
    notice: &Notice,
) -> Result<Sent, SeiError> {
    let (cards, _, stopped) = seen(view).await?;
    let Some(said) = notice.told(&cards, stopped) else {
        return Ok(Sent::Yes);
    };
    // The last look at whether it may be sent at all, in the order that things were written down.
    let Some(seq) = view.store.push_next(&one.id, PushState::Active).await? else {
        return Ok(Sent::No);
    };
    let at = jiff::Timestamp::now().as_millisecond();
    let text = short(json!({ "seq": seq, "at": at, "notice": said }));
    let sealed = seal(&host.signing, key, &one.id, text.as_bytes()).map_err(internal)?;
    let body = push::Send {
        registration: one.id.clone(),
        seq,
        ttl: TTL,
        sealed: BASE64.encode(&sealed),
    };
    match gateway.ask(signer, push::SEND, &body).await {
        Said::Done(_) => Ok(Sent::Yes),
        Said::Gone => {
            view.store.push_forget(&one.id).await?;
            Ok(Sent::No)
        }
        Said::No(status, why) => Err(unreached(&format!("it answered {status} {why}"))),
        Said::Later(why) => Err(unreached(&why)),
    }
}

/// As JSON that fits into one notice. Only titles can be long, and the phone reads the rest from
/// the Space.
fn short(mut said: Value) -> String {
    fn cut(value: &mut Value, most: usize) {
        match value {
            Value::Object(all) => {
                for (name, value) in all {
                    match value {
                        Value::String(text) if name == "title" && text.chars().count() > most => {
                            *text = text.chars().take(most).chain(['…']).collect();
                        }
                        value => cut(value, most),
                    }
                }
            }
            Value::Array(all) => all.iter_mut().for_each(|value| cut(value, most)),
            _ => {}
        }
    }
    let mut most = 200;
    loop {
        let text = said.to_string();
        if text.len() <= sei_crypto::push::MAX_TEXT || most == 0 {
            return text;
        }
        cut(&mut said, most);
        most /= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn however_long_the_titles_are_it_fits_and_stays_json() {
        for letter in ["x", "\"", "\u{1}", "雪"] {
            let one = json!({ "title": letter.repeat(5000), "card_id": "c" });
            let said = json!({ "seq": 7, "notice": { "kind": "cards", "first": [one, one, one] } });
            let text = short(said);
            assert!(text.len() <= sei_crypto::push::MAX_TEXT, "{letter:?}");
            let read: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(read["seq"], 7);
            let title = read["notice"]["first"][2]["title"].as_str().unwrap();
            assert!(title.starts_with(letter) && title.ends_with('…'), "{title}");
        }
    }
}
