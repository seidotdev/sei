//! Services that a person connected. A chat service is asked for new messages, which only become
//! suggestions, and gets the answers that a person approved. Others tell by themselves what
//! happened, at an address that has nothing else, and the Tasks that are there for it run.
use super::*;
use crate::interaction::invalid;
use crate::{channels as said, frame::Frame, hooks};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1};
use hyper_util::rt::TokioIo;
use sei_plugin::hook::Act;
use sei_proxy::{Refused, Socket};
use sei_store::ChannelStore;
use sei_types::{
    id::ConnectorId,
    store::{ChannelDraft, ChannelView, EventFact, NextPart, PartFact},
};
use std::{collections::HashMap, convert::Infallible, net::SocketAddr};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle, time::Instant};

/// How long Telegram holds back its answer while there is nothing new, in seconds.
const HELD: u64 = 50;
/// How long any other request may take.
pub(super) const ANSWER: Duration = Duration::from_secs(30);
/// Slack sends a ping more often than this, and the others answer ours.
const SILENCE: Duration = Duration::from_secs(90);
/// Most pieces of one event, and most events that are in pieces at a time.
const PIECES: usize = 64;
const FIRST_WAIT: Duration = Duration::from_secs(1);
const LONGEST_WAIT: Duration = Duration::from_secs(300);
/// Nothing was sent, so it is tried again after so many seconds.
pub(super) const UNREACHED: u32 = 30;

/// Longest notice, how long one may take to arrive, and how many arrive at a time.
const NOTICE: usize = 1024 * 1024;
const ARRIVING: Duration = Duration::from_secs(10);
const AT_ONCE: usize = 32;
/// So many of one channel are taken in a minute.
const A_MINUTE: u32 = 300;

struct Running {
    kind: String,
    /// Since when, and how many.
    told: (Instant, u32),
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct Channels {
    running: Mutex<HashMap<ConnectorId, Running>>,
    /// Held from what is kept to what runs, so that the last change is what runs.
    changing: tokio::sync::Mutex<()>,
    /// Where it listens for what happened now, or why it does not.
    pub(super) bound: watch::Sender<Option<Result<SocketAddr, String>>>,
    listener: Mutex<Option<JoinHandle<()>>>,
    pub(super) tunnel: tunnel::Tunnel,
}

/// Whether it tells by itself.
fn tells(kind: &str) -> bool {
    matches!(kind, "github" | "webhook")
}

pub(super) fn why(refused: Refused) -> String {
    match refused {
        Refused::Address(why) => why.into(),
        Refused::Elsewhere => proxy::ELSEWHERE.into(),
        Refused::Unreached(why) => format!("it was not reached: {why}"),
        Refused::Lost(why) => format!("it gave no usable answer: {why}"),
    }
}

/// Whether anybody could write at any time, which keeps the daemon up.
pub(super) async fn wanted(shared: &Shared) -> Result<bool, SeiError> {
    if shared.held.is_some() || shared.providers.offline() {
        return Ok(false);
    }
    Ok(shared
        .store
        .channels()
        .await?
        .iter()
        .any(|channel| channel.on))
}

pub(super) async fn start_all(shared: &Arc<Shared>) {
    if shared.held.is_some() {
        return;
    }
    if let Some(at) = shared.webhooks.filter(|_| !shared.providers.offline()) {
        let task = tokio::spawn(listen(shared.clone(), at));
        *shared.channels.listener.lock().unwrap() = Some(task);
        if let Some(port) = shared.funnel {
            tunnel::start(shared, port);
        }
    }
    match shared.store.channels().await {
        Ok(all) => (all.into_iter().filter(|c| c.on)).for_each(|channel| start(shared, channel)),
        Err(e) => crate::log!("sei: no channel was connected: {}", e.message),
    }
    if let Err(e) = open(shared).await {
        crate::log!("sei: no public address was opened: {}", e.message);
    }
}

/// Have a public address only while something may tell by it and nobody stopped everything.
pub(super) async fn open(shared: &Shared) -> Result<(), SeiError> {
    use sei_store::StopStore;
    let told = (shared.channels.running.lock().unwrap().values()).any(|c| tells(&c.kind));
    let stopped =
        |stop: &sei_types::store::StopView| stop.scope == sei_types::store::StopScope::Space;
    let open = told && !shared.store.stops().await?.iter().any(stopped);
    shared.channels.tunnel.set(open);
    Ok(())
}

/// Begin with a channel as it is now, once whatever still goes on with it has come to an end.
fn start(shared: &Arc<Shared>, channel: ChannelView) {
    let Ok(id) = channel.channel_id.parse() else {
        return;
    };
    let mut running = shared.channels.running.lock().unwrap();
    let before = running.remove(&id);
    let kind = channel.kind.clone();
    let (stop, stopped) = watch::channel(false);
    let shared = shared.clone();
    let task = tokio::spawn(async move {
        if let Some(before) = before {
            end(before).await;
        }
        serve(&shared, id, channel, stopped).await;
    });
    running.insert(
        id,
        Running {
            kind,
            told: (Instant::now(), 0),
            stop,
            task,
        },
    );
}

/// A part that is under way may still arrive, so its answer is waited for.
async fn end(running: Running) {
    running.stop.send_replace(true);
    let _ = running.task.await;
}

pub(super) async fn stop_all(shared: &Shared) {
    if let Some(listener) = shared.channels.listener.lock().unwrap().take() {
        listener.abort();
    }
    shared.channels.bound.send_replace(None);
    shared.channels.tunnel.end().await;
    let all = std::mem::take(&mut *shared.channels.running.lock().unwrap());
    for running in all.values() {
        running.stop.send_replace(true);
    }
    for running in all.into_values() {
        end(running).await;
    }
}

async fn trouble(shared: &Shared, id: ConnectorId, why: &str) {
    if let Err(e) = shared.store.channel_is(id, Some(why)).await {
        crate::log!("sei: the state of a channel was not kept: {}", e.message);
    }
}

/// Take notices at `at` for as long as the daemon runs. A notice that is cut off with it comes
/// again, or was kept.
async fn listen(shared: Arc<Shared>, at: SocketAddr) {
    let listener = loop {
        // The daemon before this one may still have it.
        let bound = TcpListener::bind(at).await;
        let bound = bound.and_then(|bound| Ok((bound.local_addr()?, bound)));
        match bound {
            Ok((at, bound)) => {
                shared.channels.bound.send_replace(Some(Ok(at)));
                break bound;
            }
            Err(e) => {
                let why = format!("{at} cannot be used: {e}");
                if shared.channels.bound.borrow().is_none() {
                    crate::log!("sei: no webhook arrives: {why}");
                }
                shared.channels.bound.send_replace(Some(Err(why)));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(AT_ONCE));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let answering = hyper::service::service_fn(|request| {
                let shared = shared.clone();
                Box::pin(async move {
                    let status = notice(&shared, request)
                        .await
                        .unwrap_or_else(|status| status);
                    // Nothing more is told to whoever asks.
                    let mut answer = Response::new(Empty::<bytes::Bytes>::new());
                    *answer.status_mut() = status;
                    Ok::<_, Infallible>(answer)
                })
            });
            let serving = (http1::Builder::new()
                .keep_alive(false)
                .max_buf_size(32 * 1024))
            .serve_connection(TokioIo::new(stream), answering);
            let _ = tokio::time::timeout(ARRIVING, serving).await;
        });
    }
}

/// A service often tells of one thing in several notices. They are looked at together after this.
// shortcut: a guess; measure how far apart real ones come before it is changed.
const TOGETHER: Duration = Duration::from_secs(2);

async fn notice(
    shared: &Arc<Shared>,
    request: Request<Incoming>,
) -> Result<StatusCode, StatusCode> {
    let id = request.uri().path().strip_prefix("/hook/");
    let id: ConnectorId = (id.and_then(|id| id.parse().ok())).ok_or(StatusCode::NOT_FOUND)?;
    // For which project it is, and with which key, changes in one step.
    let changing = shared.channels.changing.lock().await;
    let channel = shared.store.channel(id).await;
    drop(changing);
    let channel = channel.map_err(|e| match e.code {
        ErrorCode::Conflict => StatusCode::NOT_FOUND,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })?;
    if !channel.on || !tells(&channel.kind) {
        return Err(StatusCode::NOT_FOUND);
    }
    let (kind, credential) = (&channel.kind, &channel.credential);
    if request.method() != Method::POST {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    if request.headers().contains_key(header::CONTENT_ENCODING) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let (head, body) = request.into_parts();
    let body = Limited::new(body, NOTICE).collect().await;
    let body = body.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?.to_bytes();
    let secret = shared.proxy.signs(credential, &shared.ambient).await;
    let secret = secret.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let now = jiff::Timestamp::now();
    if !hooks::signed(kind, &head.headers, &body, &secret, now.as_second()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if let Some(channel) = shared.channels.running.lock().unwrap().get_mut(&id) {
        if channel.told.0.elapsed() > Duration::from_secs(60) {
            channel.told = (Instant::now(), 0);
        }
        channel.told.1 += 1;
        if channel.told.1 > A_MINUTE {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }
    let body = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let Some(new) = hooks::read(kind, &head.headers, body, now.to_string()) else {
        return Ok(StatusCode::NO_CONTENT);
    };
    match shared.store.event(&channel, &new).await {
        Ok(fact) => {
            // Also one that starts nothing may be what a Bot waits for.
            if !matches!(fact, EventFact::Known) {
                let shared = shared.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(TOGETHER).await;
                    shared.alarm.notify_one();
                });
            }
            Ok(StatusCode::ACCEPTED)
        }
        Err(e) if e.code == ErrorCode::ConflictIdempotency => Err(StatusCode::CONFLICT),
        Err(e) => {
            trouble(shared, id, &format!("an event was not kept: {}", e.message)).await;
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

/// Say of a channel that tells by itself whether it can be reached, until that is cut off.
async fn reachable(shared: &Shared, id: ConnectorId) {
    let mut bound = shared.channels.bound.subscribe();
    let mut public = shared.channels.tunnel.public.subscribe();
    loop {
        let now = bound.borrow_and_update().clone();
        let public_now = public.borrow_and_update().clone();
        match now {
            Some(Ok(_)) if shared.funnel.is_some() && public_now.is_none() => {}
            Some(Ok(_)) if let Some(Err(why)) = public_now => {
                trouble(shared, id, &format!("no public address: {why}")).await;
            }
            Some(Ok(_)) => {
                if let Err(e) = shared.store.channel_is(id, None).await {
                    crate::log!("sei: the state of a channel was not kept: {}", e.message);
                }
            }
            Some(Err(why)) => trouble(shared, id, &why).await,
            None if shared.webhooks.is_none() => {
                trouble(shared, id, "config.toml does not say where: set webhooks").await;
            }
            None => {}
        }
        let changed = tokio::select! {
            changed = bound.changed() => changed,
            changed = public.changed() => changed,
        };
        if changed.is_err() {
            return;
        }
    }
}

async fn serve(
    shared: &Arc<Shared>,
    id: ConnectorId,
    channel: ChannelView,
    stopped: watch::Receiver<bool>,
) {
    if shared.providers.offline() {
        return trouble(shared, id, "Sei is offline").await;
    }
    // Whoever keeps it may ask the user for it, so that is not tried again by itself.
    if let Err(e) = shared
        .proxy
        .unlock(&channel.credential, &shared.ambient)
        .await
    {
        return trouble(shared, id, &e).await;
    }
    let receive = async {
        let mut stopped = stopped.clone();
        let mut from = channel.cursor.clone();
        let mut seat = None;
        let mut wait = FIRST_WAIT;
        let all = async {
            if tells(&channel.kind) {
                return reachable(shared, id).await;
            }
            loop {
                let mut up = false;
                let ended = match channel.kind.as_str() {
                    "telegram" => telegram(shared, id, &channel, &mut from, &mut up).await,
                    "discord" => discord(shared, id, &channel, &mut seat, &mut up).await,
                    "lark" => lark(shared, id, &channel, &mut up).await,
                    "email" => mail::receive(shared, id, &channel, &mut from, &mut up).await,
                    _ => slack(shared, id, &channel, &mut up).await,
                };
                if up {
                    wait = FIRST_WAIT;
                }
                if let Err(e) = ended {
                    trouble(shared, id, &e).await;
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(LONGEST_WAIT);
            }
        };
        // What is cut off here comes again, and a message that was kept is known by its name.
        tokio::select! {
            () = all => {}
            _ = stopped.wait_for(|stop| *stop) => {}
        }
    };
    tokio::join!(receive, send(shared, id, &channel, stopped.clone()));
}

/// The result of a request that changes nothing, or what is wrong.
async fn ask(
    shared: &Shared,
    credential: &str,
    method: &str,
    params: &Value,
    within: Duration,
) -> Result<Value, String> {
    let asked = shared
        .proxy
        .post(credential, method, params, within, &shared.ambient);
    let (status, _, mut answer) = asked.await.map_err(why)?;
    // Telegram and Slack say so, Lark has a code for it, and Discord only the status.
    let fine = match (&answer["ok"], &answer["code"]) {
        (Value::Bool(ok), _) => *ok,
        (_, Value::Number(code)) => code.as_i64() == Some(0),
        _ => status == 200,
    };
    if fine {
        return Ok(answer.take());
    }
    let said = ["description", "error", "message", "msg"];
    let said = said.iter().find_map(|name| answer[name].as_str());
    Err(match said {
        Some(said) => format!("it refused: {said}"),
        None => format!("it answered {status}"),
    })
}

async fn telegram(
    shared: &Shared,
    id: ConnectorId,
    channel: &ChannelView,
    from: &mut Option<String>,
    up: &mut bool,
) -> Result<(), String> {
    // The first time it answers at once, so that a wrong key shows at once.
    let mut held = 0;
    loop {
        let params = json!({ "offset": from.as_deref().and_then(|n| n.parse::<i64>().ok()),
            "timeout": held, "allowed_updates": ["message"] });
        let within = ANSWER + Duration::from_secs(held);
        let got = ask(shared, &channel.credential, "getUpdates", &params, within).await?;
        *up = true;
        held = HELD;
        let kept = |e: SeiError| e.message;
        shared.store.channel_is(id, None).await.map_err(kept)?;
        for update in got["result"].as_array().into_iter().flatten() {
            if let Some(new) = said::telegram(update) {
                shared.store.intake(id, &new).await.map_err(kept)?;
            }
            // Asking for what comes after it has Telegram forget this one.
            *from = update["update_id"]
                .as_i64()
                .map(|n| (n + 1).to_string())
                .or(from.take());
        }
    }
}

/// Until Slack wants another connection, which it does every few hours.
async fn slack(
    shared: &Shared,
    id: ConnectorId,
    channel: &ChannelView,
    up: &mut bool,
) -> Result<(), String> {
    let app = format!("{}/app", channel.credential);
    let open = ask(shared, &app, "apps.connections.open", &json!({}), ANSWER).await?;
    let at = open["url"].as_str().and_then(|url| url.parse().ok());
    let at = at.ok_or("it named no address to connect to")?;
    let mut socket: Socket = shared.proxy.socket(&at).await.map_err(why)?;
    loop {
        let message = socket.next(SILENCE).await?;
        let message: Value = serde_json::from_slice(&message).unwrap_or_default();
        match message["type"].as_str() {
            Some("hello") => {
                *up = true;
                shared
                    .store
                    .channel_is(id, None)
                    .await
                    .map_err(|e| e.message)?;
            }
            Some("disconnect") => return Ok(()),
            _ => {
                if let Some(new) = said::slack(&message) {
                    shared.store.intake(id, &new).await.map_err(|e| e.message)?;
                }
                // Only now is it Sei's. Without this, Slack delivers it again.
                if let Some(envelope) = message["envelope_id"].as_str() {
                    socket
                        .say(json!({ "envelope_id": envelope }).to_string())
                        .await?;
                }
            }
        }
    }
}

/// What a connection to Discord needs to go on where the one before it ended.
struct Seat {
    url: String,
    session: String,
    /// The last event that was dealt with.
    last: Option<i64>,
    me: String,
}

/// Until Discord wants another connection. What was said between two of them comes with the next.
async fn discord(
    shared: &Shared,
    id: ConnectorId,
    channel: &ChannelView,
    seat: &mut Option<Seat>,
    up: &mut bool,
) -> Result<(), String> {
    let at = match seat {
        Some(seat) => seat.url.clone(),
        None => {
            let open = ask(
                shared,
                &channel.credential,
                "gateway/bot",
                &Value::Null,
                ANSWER,
            );
            open.await?["url"].as_str().unwrap_or_default().to_owned()
        }
    };
    let at = format!("{}/?v=10&encoding=json", at.trim_end_matches('/')).parse();
    let at = at.map_err(|_| "it named no address to connect to")?;
    let mut socket: Socket = shared.proxy.socket(&at).await.map_err(why)?;
    let key = shared
        .proxy
        .signs(&channel.credential, &shared.ambient)
        .await?;
    let hello = match seat {
        Some(Seat { session, last, .. }) => {
            json!({ "op": 6, "d": { "token": key, "session_id": session, "seq": last } })
        }
        // Servers, what is said in them, and direct messages.
        None => json!({ "op": 2, "d": { "token": key, "intents": 1 | 1 << 9 | 1 << 12,
            "properties": { "os": std::env::consts::OS, "browser": "sei", "device": "sei" } } }),
    };
    let (mut every, mut heard) = (SILENCE, true);
    let mut beat = Instant::now() + SILENCE;
    let resumes = seat.is_some();
    let ended = loop {
        let message = tokio::select! {
            message = socket.next(SILENCE) => message,
            () = tokio::time::sleep_until(beat) => {
                if !heard {
                    break Err("it answers no more".into());
                }
                let last = seat.as_ref().and_then(|seat| seat.last);
                (heard, beat) = (false, Instant::now() + every);
                socket.say(json!({ "op": 1, "d": last }).to_string()).await?;
                continue;
            }
        };
        let message: Value = match message {
            Ok(message) => serde_json::from_slice(&message).unwrap_or_default(),
            Err(e) => break Err(e),
        };
        let about = &message["d"];
        match message["op"].as_u64() {
            Some(10) => {
                let ms = about["heartbeat_interval"].as_u64().unwrap_or_default();
                every = Duration::from_millis(ms).clamp(Duration::from_secs(1), SILENCE / 2);
                beat = Instant::now() + every / 2;
                socket.say(hello.to_string()).await?;
            }
            Some(11) => heard = true,
            Some(1) => beat = Instant::now(),
            Some(7) => break Ok(()),
            Some(9) => {
                if about != true {
                    *seat = None;
                }
                break Err("it wants to begin anew".into());
            }
            Some(0) => {
                let kept = |e: SeiError| e.message;
                match message["t"].as_str() {
                    Some("READY") => {
                        let text = |of: &Value| of.as_str().unwrap_or_default().to_owned();
                        *seat = Some(Seat {
                            url: text(&about["resume_gateway_url"]),
                            session: text(&about["session_id"]),
                            last: None,
                            me: text(&about["user"]["id"]),
                        });
                        *up = true;
                        shared.store.channel_is(id, None).await.map_err(kept)?;
                    }
                    Some("RESUMED") => {
                        *up = true;
                        shared.store.channel_is(id, None).await.map_err(kept)?;
                    }
                    Some("MESSAGE_CREATE") => {
                        let me = seat.as_ref().map_or("", |seat| &seat.me);
                        if let Some(new) = said::discord(about, me) {
                            shared.store.intake(id, &new).await.map_err(kept)?;
                        }
                    }
                    _ => {}
                }
                // Only now is it Sei's. The next connection goes on after it.
                if let (Some(seat), Some(this)) = (seat.as_mut(), message["s"].as_i64()) {
                    seat.last = Some(this);
                }
            }
            _ => {}
        }
    };
    if resumes && !*up {
        // It did not take that, and says so in many ways.
        *seat = None;
    }
    ended
}

/// Until the connection to Lark ends. What was not acknowledged by then comes again.
async fn lark(
    shared: &Shared,
    id: ConnectorId,
    channel: &ChannelView,
    up: &mut bool,
) -> Result<(), String> {
    let bot = ask(
        shared,
        &channel.credential,
        "open-apis/bot/v3/info",
        &Value::Null,
        ANSWER,
    );
    let me = bot.await?["bot"]["open_id"].take();
    let me = me.as_str().ok_or("the app has no bot")?;
    let open = shared
        .proxy
        .lark_link(&channel.credential, &shared.ambient)
        .await?;
    let at: Option<url::Url> = open["URL"].as_str().and_then(|url| url.parse().ok());
    let at = at.ok_or("it named no address to connect to")?;
    let service = at.query_pairs().find(|(name, _)| name == "service_id");
    let service = service
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or_default();
    let mut socket: Socket = shared.proxy.socket(&at).await.map_err(why)?;
    *up = true;
    let kept = |e: SeiError| e.message;
    shared.store.channel_is(id, None).await.map_err(kept)?;

    let pause = |config: &Value| {
        let seconds = config["PingInterval"].as_u64().unwrap_or(120);
        Duration::from_secs(seconds.clamp(1, 600))
    };
    let mut every = pause(&open["ClientConfig"]);
    let (mut beat, mut heard, mut count) = (Instant::now(), true, 0);
    let mut pieces: HashMap<String, Vec<Option<Vec<u8>>>> = HashMap::new();
    loop {
        let message = tokio::select! {
            message = socket.next(every * 2) => message?,
            () = tokio::time::sleep_until(beat) => {
                if !heard {
                    return Err("it answers no more".into());
                }
                count += 1;
                let ping = Frame { sequence: count, service, headers: vec![("type".into(), "ping".into())], ..Frame::default() };
                (heard, beat) = (false, Instant::now() + every);
                socket.say(ping.write()).await?;
                continue;
            }
        };
        let Some(mut frame) = Frame::read(&message) else {
            continue;
        };
        if frame.method == 0 {
            heard |= frame.header("type") == "pong";
            if let Ok(config) = serde_json::from_slice(&frame.payload) {
                every = pause(&config);
            }
            continue;
        }
        let part = |name: &str| frame.header(name).parse::<usize>().ok();
        let (parts, nth) = (part("sum").unwrap_or(1), part("seq").unwrap_or(0));
        let mut told = std::mem::take(&mut frame.payload);
        if parts > 1 {
            let name = frame.header("message_id").to_owned();
            if parts > PIECES || nth >= parts || pieces.len() > PIECES {
                return Err("it sent something in too many pieces".into());
            }
            let all = pieces.entry(name.clone()).or_default();
            all.resize(parts, None);
            all[nth] = Some(told);
            if all.iter().any(Option::is_none) {
                continue;
            }
            told = pieces
                .remove(&name)
                .into_iter()
                .flatten()
                .flatten()
                .flatten()
                .collect();
        }
        if frame.header("type") == "event"
            && let Ok(told) = serde_json::from_slice(&told)
            && let Some(new) = said::lark(&told, me)
        {
            shared.store.intake(id, &new).await.map_err(kept)?;
        }
        // Only now is it Sei's. Without this, Lark delivers it again.
        frame.payload = json!({ "code": 200 }).to_string().into();
        socket.say(frame.write()).await?;
    }
}

/// Send what was approved, one part at a time, until `stopped`. A part is never cut off by that.
async fn send(
    shared: &Arc<Shared>,
    id: ConnectorId,
    channel: &ChannelView,
    mut stopped: watch::Receiver<bool>,
) {
    let mut changed = shared.queues.subscribe();
    while !*stopped.borrow_and_update() {
        changed.mark_unchanged();
        let wait = match shared.store.next_part(id).await {
            Ok(NextPart::Send {
                operation,
                thread,
                text,
                whole,
            }) => {
                let what = json!({ "channel": channel.credential, "kind": channel.kind,
                    "to": thread, "parts": whole });
                // The parts after the first one were in what it was asked about.
                let agreed = match (&whole, channel.project_id) {
                    (Some(_), Some(project)) => {
                        Some(guards::cleared(shared, project, Act::Reply, &operation, &what).await)
                    }
                    _ => None,
                };
                let Some(_outward) = super::outward(shared).await else {
                    return;
                };
                // It may have been stopped or taken back while the plugins were asked.
                match shared.store.claim_part(&operation).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        crate::log!("sei: no message could be sent: {}", e.message);
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                }
                if let Some(why) = agreed.and_then(Result::err) {
                    let fact = PartFact::Refused(why);
                    if let Err(e) = shared.store.part_is(&operation, fact).await {
                        crate::log!(
                            "sei: that a message was refused was not kept: {}",
                            e.message
                        );
                    }
                    continue;
                }
                let credential = match channel.kind.as_str() {
                    "github" => format!("{}/app", channel.credential),
                    _ => channel.credential.clone(),
                };
                let fact = if channel.kind == "email" {
                    mail::send(shared, &credential, &operation, &thread, &text).await
                } else {
                    let (method, params) = said::sending(&channel.kind, &thread, &text);
                    let asked =
                        (shared.proxy).post(&credential, &method, &params, ANSWER, &shared.ambient);
                    match asked.await {
                        _ if shared.proxy.chat(&credential).is_none() => PartFact::Refused(
                            "its credential in config.toml has no app token".into(),
                        ),
                        Ok((status, later, answer)) => {
                            said::became(&channel.kind, status, later, &answer)
                        }
                        Err(e @ Refused::Lost(_)) => PartFact::Unknown(why(e)),
                        Err(_) => PartFact::Later(UNREACHED),
                    }
                };
                let state = match fact {
                    PartFact::Sent(_) => "sent",
                    PartFact::Unknown(_) => "unknown",
                    PartFact::Refused(_) => "failed",
                    PartFact::Later(_) => "",
                };
                if channel.kind == "lark" && state.is_empty() {
                    // It may be the token that ended.
                    shared.proxy.forget(&credential).await;
                }
                if let Err(e) = shared.store.part_is(&operation, fact).await {
                    crate::log!("sei: what became of a message was not kept: {}", e.message);
                }
                if let (false, Some(project), Some(_)) =
                    (state.is_empty(), channel.project_id, &whole)
                {
                    guards::observed(shared, project, Act::Reply, &operation, &what, state).await;
                }
                continue;
            }
            Ok(NextPart::Wait(ms)) => Duration::from_millis(ms),
            Ok(NextPart::None) => Duration::MAX,
            Err(e) => {
                crate::log!("sei: no message could be sent: {}", e.message);
                Duration::from_secs(5)
            }
        };
        tokio::select! {
            _ = stopped.changed() => {}
            _ = changed.changed() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

fn channel_id(params: &Value) -> Result<ConnectorId, SeiError> {
    let id = params["channel_id"].as_str().and_then(|id| id.parse().ok());
    id.ok_or_else(|| invalid("a full channel ID is required"))
}

fn thread_id(params: &Value) -> Result<Option<sei_types::id::ChannelBindingId>, SeiError> {
    match params["thread_id"].as_str() {
        None => Ok(None),
        Some(id) => (id.parse().map(Some)).map_err(|_| invalid("a full thread ID is required")),
    }
}

pub(super) async fn connect(shared: &Arc<Shared>, params: &Value) -> Result<Value, SeiError> {
    let text = |name: &str| params[name].as_str().unwrap_or_default();
    let credential = text("credential");
    let kind = shared.proxy.chat(credential).ok_or_else(|| {
        invalid("config.toml has no credential of that name with the kind telegram, slack, discord, lark, email, github or webhook")
    })?;
    if tells(kind) && shared.webhooks.is_none() {
        return Err(invalid(
            "config.toml does not say where services can tell what happened; set webhooks there, such as \"127.0.0.1:4802\"",
        ));
    }
    let bot = match params["bot"].as_str() {
        None => None,
        Some(id) => Some(
            id.parse()
                .map_err(|_| invalid("a full Bot ID is required"))?,
        ),
    };
    let allow = serde_json::from_value(params["allow"].clone());
    let new = ChannelDraft {
        kind: kind.into(),
        credential: credential.into(),
        project_id: project_id(params)?,
        bot_id: bot,
        allow: allow.map_err(|_| invalid("allow lists the IDs of senders"))?,
    };
    let changing = shared.channels.changing.lock().await;
    let channel = shared.store.connect_channel(&new).await?;
    // It may have been replaced where it is kept.
    shared.proxy.forget(credential).await;
    // It may be for another project now, or for another Bot.
    shared.alarm.notify_one();
    start(shared, channel.clone());
    drop(changing);
    changed(shared).await?;
    Ok(json!(channel))
}

pub(super) async fn remove(shared: &Arc<Shared>, params: &Value) -> Result<Value, SeiError> {
    let id = channel_id(params)?;
    let changing = shared.channels.changing.lock().await;
    let channel = shared.store.disconnect_channel(id).await?;
    // A Bot may have waited for something from there.
    shared.alarm.notify_one();
    let running = shared.channels.running.lock().unwrap().remove(&id);
    drop(changing);
    if let Some(running) = running {
        end(running).await;
    }
    changed(shared).await?;
    Ok(json!(channel))
}

async fn changed(shared: &Arc<Shared>) -> Result<(), SeiError> {
    let wanted = wanted(shared).await?;
    shared.update(|life| life.channels = wanted);
    open(shared).await
}

pub(super) async fn list(shared: &Shared) -> Result<Value, SeiError> {
    let mut channels = json!(shared.store.channels().await?);
    let at = shared.channels.bound.borrow().clone();
    let public = shared.channels.tunnel.public.borrow().clone();
    if let Some(Ok(at)) = at {
        let at = public
            .and_then(Result::ok)
            .unwrap_or_else(|| format!("http://{at}"));
        for channel in channels.as_array_mut().into_iter().flatten() {
            if channel["on"] == true && channel["kind"].as_str().is_some_and(tells) {
                let id = channel["channel_id"].as_str().unwrap_or_default();
                channel["address"] = json!(format!("{at}/hook/{id}"));
            }
        }
    }
    Ok(json!({ "channels": channels, "threads": shared.store.threads().await? }))
}

pub(super) async fn events(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = params["channel_id"].as_str().and_then(|id| id.parse().ok());
    let id = id.ok_or_else(|| invalid("a full channel ID is required"))?;
    Ok(json!(shared.store.events(id, 50).await?))
}

pub(super) async fn messages(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    Ok(json!(shared.store.messages(thread_id(params)?).await?))
}

pub(super) async fn reply(
    shared: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("a message needs an idempotency key"))?;
    let to = thread_id(params)?.ok_or_else(|| invalid("a full thread ID is required"))?;
    let text = params["text"].as_str().unwrap_or_default();
    let text = shared.proxy.without(text, &shared.ambient).await;
    let message = shared.store.reply(&key, to, &text).await?;
    shared.queues.send_replace(());
    Ok(json!(message))
}

pub(super) async fn cancel(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = params["message_id"].as_str().unwrap_or_default();
    Ok(json!(shared.store.cancel_message(id).await?))
}
