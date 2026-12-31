//! The entrance for the protocols of clients, such as `POST /ag-ui`: plain HTTP and Server-Sent
//! Events on the same connections as Sei's own frames. It asks the daemon like any other client of
//! the same caller, so there is one place that decides what the caller may do.
use super::{protocols::Using, *};
use crate::interaction::{
    Act, Asked as What, Draws, End, Interaction, Kind, Operation, Part, Request as Input, Say,
    Shown, Teller, asks_for,
};
use bytes::Bytes;
use data_encoding::HEXLOWER;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
};
use hyper_util::rt::TokioIo;
use sei_link::{
    follow::{Follow, Next, Seen},
    rpc::Told,
};
use sei_os::net::UnixStream;
use sei_store::{DeviceStore as _, QueueStore as _};
use sei_types::{
    envelope::Position,
    id::{EventId, QueueItemId},
    schema::QueueItemStatus,
};
use sha2::{Digest, Sha256};
use std::{
    convert::Infallible,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

pub(super) type Body = UnsyncBoxBody<Bytes, io::Error>;

/// What one request may hold, like a frame.
const MOST: usize = frame::MAX_FRAME as usize;
/// What one piece of an answer may hold once it is written.
const PIECE: usize = 4 * MOST;
/// How long reading one request may take.
const READING: Duration = Duration::from_secs(5);
/// How long nothing is said before the client is told that the run is still there.
const QUIET: Duration = Duration::from_secs(15);
/// A refusal that comes within this time is an HTTP status. A later one ends the run.
const SOON: Duration = Duration::from_secs(5);
/// The same for what has no answer but only something to tell, perhaps much later.
const QUICK: Duration = Duration::from_secs(1);

/// How long a connection may wait for its next request. Clients let go of theirs earlier.
const IDLE: Duration = Duration::from_secs(30);

/// Whether a connection that starts with this byte speaks HTTP. The length of a frame starts
/// with a zero.
pub(super) fn starts(first: u8) -> bool {
    first.is_ascii_uppercase()
}

/// Serve one connection until it ends or the daemon does.
pub(super) async fn serve(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    shared: Arc<Shared>,
    caller: Caller,
) {
    let mut closing = shared.closing.subscribe();
    let service = hyper::service::service_fn(|request| {
        let shared = shared.clone();
        async move { Ok::<_, Infallible>(answer(&shared, caller, request).await) }
    });
    let serving = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(IDLE)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::pin!(serving);
    tokio::select! {
        _ = &mut serving => return,
        () = async { let _ = closing.wait_for(|closing| *closing).await; } => {}
    }
    serving.as_mut().graceful_shutdown();
    let _ = serving.await;
}

/// All of a request's body, if it is no longer than `most` and comes in full. Of one that is longer,
/// the rest is read and dropped, within reason: whoever is still sending when the connection
/// closes finds it cut and not the answer.
pub(super) async fn whole(mut body: Incoming, most: usize) -> Option<Bytes> {
    if let Ok(all) = Limited::new(&mut body, most).collect().await {
        return Some(all.to_bytes());
    }
    let rest = async {
        let mut left = 4 * MOST;
        while let Some(Ok(frame)) = body.frame().await {
            left = left.saturating_sub(frame.data_ref().map_or(0, Bytes::len));
            if left == 0 {
                return;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), rest).await;
    None
}

pub(super) fn json_body(status: StatusCode, body: &Value) -> Response<Body> {
    let mut answer = Response::new(
        Full::from(body.to_string())
            .map_err(|never| match never {})
            .boxed_unsync(),
    );
    *answer.status_mut() = status;
    let kind = header::HeaderValue::from_static("application/json");
    answer.headers_mut().insert(header::CONTENT_TYPE, kind);
    answer
}

pub(super) fn refused(e: &SeiError) -> Response<Body> {
    use ErrorCode::*;
    let status = match e.code {
        InvalidParams => StatusCode::BAD_REQUEST,
        Unauthorized | DeviceRevoked => StatusCode::UNAUTHORIZED,
        ScopeForbidden | SsrfBlocked | GateRequired | BudgetExceeded | RunawayCircuitOpen
        | OfflineModeBlocked | SchemaReadOnly => StatusCode::FORBIDDEN,
        RateLimited => StatusCode::TOO_MANY_REQUESTS,
        DaemonDraining | DaemonShuttingDown | HostUnreachable => StatusCode::SERVICE_UNAVAILABLE,
        Internal | StorageOutcomeUnknown | MigrationFailed | Unknown => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        _ => StatusCode::CONFLICT,
    };
    json_body(status, &json!({ "error": e }))
}

async fn answer(
    shared: &Arc<Shared>,
    caller: Caller,
    request: Request<Incoming>,
) -> Response<Body> {
    let told = |status, message: &str| {
        json_body(
            status,
            &json!({ "error": error(ErrorCode::InvalidParams, message) }),
        )
    };
    let post = request.method() == Method::POST;
    match request.uri().path() {
        "/ag-ui/capabilities" if request.method() == Method::GET => {
            let access = match caller {
                Caller::Local(_) => None,
                Caller::Device(id) => match shared.store.access(id).await {
                    Ok(access) => Some(access.unwrap_or_default()),
                    Err(e) => return refused(&e),
                },
            };
            // Somewhere at least. Each one is checked again, for what it is about.
            let may = |operation: &str| match (&access, remote_right(asks_for(operation))) {
                (None, _) => true,
                (Some(chain), Some((permission, _))) => somewhere(chain, permission),
                _ => false,
            };
            let spoken = shared.protocols.spoken();
            let mut can = crate::interaction::capabilities(&spoken, may);
            if let Caller::Device(id) = caller {
                can["custom"]["sei"]["device"] = json!(id);
            }
            return json_body(StatusCode::OK, &can);
        }
        "/ag-ui/capabilities" => {
            return told(StatusCode::METHOD_NOT_ALLOWED, "use GET for capabilities");
        }
        _ => {}
    }
    if let Some(id) = request.uri().path().strip_prefix("/resources/") {
        let id = id.to_owned();
        return files::serve(shared, caller, &id, request).await;
    }
    if let Some(place) = request.uri().path().strip_prefix("/previews/") {
        let place = place.to_owned();
        return previews::serve(shared, caller, &place, request).await;
    }
    // A proxy request names a host and no path.
    let path = request.uri().path();
    let protocol = path.strip_prefix('/').unwrap_or_default().to_owned();
    if !shared.protocols.known(&protocol) {
        return told(
            StatusCode::NOT_FOUND,
            "there is only /ag-ui, /resources and /previews here",
        );
    }
    if !post {
        return told(StatusCode::METHOD_NOT_ALLOWED, "use POST for a run");
    }
    let header = |name| request.headers().get(name).and_then(|v| v.to_str().ok());
    let kind = header(header::CONTENT_TYPE).unwrap_or_default();
    if !(kind.split(';').next()).is_some_and(|k| k.trim().eq_ignore_ascii_case("application/json"))
    {
        return told(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "a run input is application/json",
        );
    }
    let takes = header(header::ACCEPT).unwrap_or("*/*").to_ascii_lowercase();
    if !["text/event-stream", "text/*", "*/*"]
        .iter()
        .any(|kind| takes.contains(kind))
    {
        return told(
            StatusCode::NOT_ACCEPTABLE,
            "a run is told as text/event-stream",
        );
    }
    let Some(body) = whole(request.into_body(), MOST).await else {
        return told(
            StatusCode::PAYLOAD_TOO_LARGE,
            "a request holds 4 MiB at most",
        );
    };
    let run = async {
        let (held, input, teller) = read(shared, &protocol, body).await?;
        let begun = Begun {
            held,
            teller,
            warnings: input.warnings,
            draws: input.draws,
            long: None,
        };
        let models = input.models;
        match input.asked {
            What::Do(asked) => operate(shared, caller, asked, begun).await,
            What::Say(said) => converse(shared, caller, &input.thread, (said, models), begun).await,
            What::Act(act) => did(shared, caller, (act, models), begun).await,
        }
    };
    run.await.unwrap_or_else(|e| refused(&e))
}

/// All that a version of a protocol may be asked for is in what it is given, so it holds up
/// nothing but this request when it fails or takes long.
async fn read(
    shared: &Shared,
    protocol: &str,
    body: Bytes,
) -> Result<(Using, Input, Box<dyn Teller>), SeiError> {
    #[derive(serde::Deserialize)]
    struct Peek {
        #[serde(rename = "protocolVersion")]
        version: Option<String>,
    }
    let asked = serde_json::from_slice::<Peek>(&body);
    let asked = asked.ok().and_then(|peek| peek.version);
    let held = shared.protocols.pick(protocol, asked.as_deref())?;
    let reading = tokio::task::spawn_blocking(move || {
        // What it is still busy with counts as use, also when nobody waits for it any more.
        let read = held.what.read(&body);
        (held, read)
    });
    let (held, read) = tokio::time::timeout(READING, reading)
        .await
        .map_err(|_| {
            error(
                ErrorCode::InvalidParams,
                "this request took too long to read",
            )
        })?
        .map_err(|_| error(ErrorCode::Internal, "this request could not be read"))?;
    let (input, teller) = read?;
    Ok((held, input, teller))
}

/// A request that was read, before anything is said to it.
struct Begun {
    held: Using,
    teller: Box<dyn Teller>,
    warnings: Vec<String>,
    draws: Option<Draws>,
    /// Held by what a client watches.
    long: Option<files::Long>,
}

/// Where an answer goes.
struct Out {
    to: mpsc::Sender<Bytes>,
    held: Using,
    teller: Box<dyn Teller>,
    /// Only something to watch, that can be watched again.
    watched: bool,
    ended: Arc<AtomicBool>,
    draws: Option<Draws>,
    /// The panels that are open have to be told yet.
    due: bool,
    _long: Option<files::Long>,
}

impl Begun {
    /// Start an answer. What goes wrong from now on ends with an event, not with a status.
    fn open(self, watched: bool) -> (Out, Response<Body>) {
        self.with_room(watched, 64)
    }

    /// `room` is how much may wait for a client that reads slowly.
    fn with_room(self, watched: bool, room: usize) -> (Out, Response<Body>) {
        let Self {
            held,
            mut teller,
            warnings,
            draws,
            long,
        } = self;
        let (to, from) = mpsc::channel::<Bytes>(room);
        let first = teller.start(warnings);
        to.try_send(first.into()).expect("there is room for one");
        let ended = Arc::new(AtomicBool::new(false));
        let whole = ended.clone();
        let body = futures_util::stream::unfold(Some(from), move |from| {
            let whole = whole.clone();
            async move {
                let mut from = from?;
                match from.recv().await {
                    Some(next) => Some((Ok(Frame::data(next)), Some(from))),
                    None if whole.load(Ordering::Acquire) => None,
                    // It must not look like one that came to its end.
                    None => Some((Err(io::Error::other("it was cut off")), None)),
                }
            }
        });
        let mut answer = Response::new(StreamBody::new(body).boxed_unsync());
        let headers = answer.headers_mut();
        for (name, value) in [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-store"),
        ] {
            headers.insert(name, header::HeaderValue::from_static(value));
        }
        let out = Out {
            to,
            held,
            teller,
            watched,
            ended,
            draws,
            due: false,
            _long: long,
        };
        (out, answer)
    }
}

impl Out {
    /// Whether the client is still there and may be told more.
    async fn tell(&mut self, text: String) -> bool {
        if text.is_empty() {
            return true;
        }
        if text.len() > PIECE {
            let e = error(
                ErrorCode::Internal,
                "a part of this answer is too large to be told here; `sei diary` has all of it",
            );
            self.finish(End::Failed(&e)).await;
            return false;
        }
        self.send(text).await
    }

    async fn send(&self, text: String) -> bool {
        tokio::select! {
            biased;
            () = self.held.cut(self.watched) => false,
            sent = self.to.send(text.into()) => sent.is_ok(),
        }
    }

    async fn finish(&mut self, end: End<'_>) {
        let text = self.teller.end(end);
        if self.send(text).await {
            self.ended.store(true, Ordering::Release);
        }
    }

    async fn still_there(&self) -> bool {
        self.send(": still there\n\n".into()).await
    }
}

/// Ask the daemon for one thing, as this caller.
pub(super) async fn ask(
    shared: &Arc<Shared>,
    caller: Caller,
    method: &str,
    mut params: Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let _request = admit(shared, method)?;
    let view = view(shared, caller, method, &mut params).await?;
    let before = telemetry::before(shared, method, &params).await;
    let key = own_id(caller, method, key);
    let result = carry_out(&view, method, &params, key.clone()).await;
    let asked = (method, &params, key.as_deref());
    telemetry::saw(shared, caller, asked, result.as_ref(), &before);
    result
}

/// A request whose answer comes in pieces, on a connection of its own.
struct Asked {
    stream: UnixStream,
}

/// Boxed, because this is served by what also serves HTTP.
fn served(
    stream: UnixStream,
    shared: Arc<Shared>,
    caller: Caller,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(super::serve(stream, shared, caller))
}

impl Asked {
    async fn new(
        shared: &Arc<Shared>,
        caller: Caller,
        method: &str,
        params: Value,
        key: Option<String>,
    ) -> Result<Self, SeiError> {
        let (mut stream, theirs) = UnixStream::pair().map_err(internal)?;
        tokio::spawn(served(theirs, shared.clone(), caller));
        let hello = json!({ "protocol_version": PROTOCOL_VERSION, "client_capabilities": [] });
        for (method, params, idempotency_key) in
            [("session.hello", hello, None), (method, params, key)]
        {
            let request = Envelope::Request {
                id: method.into(),
                method: method.into(),
                idempotency_key,
                traceparent: None,
                params,
            };
            (frame::write(&mut stream, &request).await).map_err(|_| shutting_down())?;
        }
        let mut asked = Self { stream };
        // The greeting.
        match asked.next().await {
            Piece::End(Ok(_)) => Ok(asked),
            Piece::End(Err(e)) => Err(e),
            Piece::Told(_) => Err(internal("a greeting was expected")),
        }
    }

    async fn next(&mut self) -> Piece {
        match frame::read(&mut self.stream).await {
            Ok(Some(Envelope::Response { reply, .. })) => Piece::End(match reply {
                Reply::Success { result, .. } => Ok(result),
                Reply::Failure { error, .. } => Err(error),
            }),
            Ok(Some(Envelope::Event {
                topic,
                position,
                data,
                ..
            })) => Piece::Told(Told {
                topic,
                cursor: match position {
                    Position::Durable { cursor, .. } => Some(cursor),
                    Position::Live { .. } => None,
                },
                data,
            }),
            _ => Piece::End(Err(shutting_down())),
        }
    }
}

enum Piece {
    Told(Told),
    End(Result<Value, SeiError>),
}

/// Wait for something, and let the client know meanwhile that the run is still there. `None` once
/// the client is gone.
async fn patiently<T>(out: &Out, what: impl Future<Output = T>) -> Option<T> {
    tokio::pin!(what);
    loop {
        tokio::select! {
            biased;
            done = &mut what => return Some(done),
            () = out.to.closed() => return None,
            () = out.held.cut(out.watched) => return None,
            () = tokio::time::sleep(QUIET) => {
                if !out.still_there().await {
                    return None;
                }
            }
        }
    }
}

/// Something that a client asks of the Space itself. No model has a part in it.
async fn operate(
    shared: &Arc<Shared>,
    caller: Caller,
    asked: Operation,
    mut begun: Begun,
) -> Result<Response<Body>, SeiError> {
    if asked.kind == Kind::Observe {
        begun.long = Some(files::Long::new(shared, caller)?);
    }
    let params = Value::Object(asked.arguments);
    let method = asked.operation;
    match method.as_str() {
        "session.follow" => return observe(shared, caller, params, begun).await,
        "watch" => return watch(shared, caller, params, begun).await,
        "panel.open" => {
            let through = begun.held.what.clone();
            let can = begun.draws.as_ref();
            let shown = panels::draw(shared, caller, &params, &*through, can).await?;
            let result = json!({ "instanceId": shown.id, "revision": shown.revision,
                "summary": shown.summary });
            let (mut out, response) = begun.open(false);
            tokio::spawn(async move {
                let text = out.teller.panel(shown);
                if out.tell(text).await {
                    out.finish(End::Done(Some(result))).await;
                }
            });
            return Ok(response);
        }
        _ => {}
    }
    if asked.kind == Kind::Observe || streams(&method, &params) {
        // Refused before anything starts, however long the first piece takes.
        view(shared, caller, &method, &mut params.clone()).await?;
        let mut answers = Asked::new(shared, caller, &method, params, asked.operation_id).await?;
        // Nothing has started yet if this is all that comes. A quiet Space has nothing to tell yet.
        let mut first = Box::pin(async move { (answers.next().await, answers) });
        let soon = match tokio::time::timeout(QUICK, &mut first).await {
            Ok((Piece::End(Err(e)), _)) => return Err(e),
            soon => soon.ok(),
        };
        // What a terminal shows is made anew for whoever falls behind, so little has to wait.
        let room = if method == "surface.follow" { 1 } else { 64 };
        let (mut out, response) = begun.with_room(asked.kind == Kind::Observe, room);
        tokio::spawn(async move {
            let first = match soon {
                Some(first) => Some(first),
                None => patiently(&out, first).await,
            };
            let Some((mut piece, mut answers)) = first else {
                return;
            };
            loop {
                match piece {
                    Piece::Told(told) => {
                        let text = out.teller.notice(told, None);
                        if !out.tell(text).await {
                            return;
                        }
                    }
                    Piece::End(Ok(result)) => return out.finish(End::Done(Some(result))).await,
                    Piece::End(Err(e)) => return out.finish(End::Failed(&e)).await,
                }
                piece = match patiently(&out, answers.next()).await {
                    Some(piece) => piece,
                    None => return,
                };
            }
        });
        return Ok(response);
    }
    // It is carried out whether or not the client stays for the answer.
    let own = shared.clone();
    let mut doing =
        tokio::spawn(async move { ask(&own, caller, &method, params, asked.operation_id).await });
    let soon = tokio::time::timeout(SOON, &mut doing).await;
    let done = match soon {
        Ok(done) => Some(done.map_err(internal)??),
        Err(_) => None,
    };
    let (mut out, response) = begun.open(false);
    tokio::spawn(async move {
        let done = match done {
            Some(done) => Ok(done),
            None => match patiently(&out, doing).await {
                Some(done) => done.map_err(internal).and_then(|done| done),
                None => return,
            },
        };
        match done {
            Ok(result) => out.finish(End::Done(Some(result))).await,
            Err(e) => out.finish(End::Failed(&e)).await,
        }
    });
    Ok(response)
}

/// What was done in a panel. It is carried out whether or not the client stays for the answer.
async fn did(
    shared: &Arc<Shared>,
    caller: Caller,
    (act, models): (Act, Option<Value>),
    begun: Begun,
) -> Result<Response<Body>, SeiError> {
    let (own, through) = (shared.clone(), begun.held.what.clone());
    let panel = act.panel.clone();
    let doing =
        tokio::spawn(async move { panels::act(&own, caller, act, models, &*through).await });
    let (result, message) = match doing.await.map_err(internal)?? {
        panels::Did::Done(result) => (result, None),
        panels::Did::Into(message) => (None, Some(message)),
        panels::Did::Sent(session, sent) => {
            return answered(shared, caller, session, &sent, None, begun).await;
        }
    };
    let (mut out, response) = begun.open(false);
    tokio::spawn(async move {
        if let Some(message) = message {
            let text = out.teller.within_panel(&panel, message);
            if !out.tell(text).await {
                return;
            }
        }
        out.finish(End::Done(result)).await;
    });
    Ok(response)
}

/// Whether the daemon answers this in pieces.
fn streams(method: &str, params: &Value) -> bool {
    matches!(
        method,
        "session.exec" | "session.resume" | "work_item.run_again" | "run.retry"
    ) || (method == "agent.queue_list" && params["wait"] == true)
}

/// Tell one Session whole: what was said so far, and then what is said, turn after turn, until the
/// client goes. It only looks: nothing it is told is done again.
async fn observe(
    shared: &Arc<Shared>,
    caller: Caller,
    mut params: Value,
    begun: Begun,
) -> Result<Response<Body>, SeiError> {
    view(shared, caller, "session.attach", &mut params).await?;
    let target = params["target"].as_str().unwrap_or_default();
    let session = listener(&shared.store, target).await?.session_id.agent();
    let cursor = params["cursor"].as_str().map(str::to_owned);
    let input = params["input"].as_str().map(str::to_owned);
    if cursor.is_some() != input.is_some_and(|input| input.parse::<EventId>().is_ok()) {
        return Err(error(
            ErrorCode::InvalidParams,
            "`cursor` and `input` go together, as they were told last",
        ));
    }
    if let Some(cursor) = &cursor {
        check_cursor(&shared.store, session, cursor).await?;
    }
    let (mut out, response) = begun.open(true);
    out.teller.all(params["input"].as_str().map(str::to_owned));
    out.due = true;
    let mut talk = Follow::new(&SessionId::from(session).to_string(), cursor);
    let shared = shared.clone();
    tokio::spawn(async move {
        let mut changed = shared.queues.subscribe();
        let end = async {
            loop {
                let seen = place(&shared, session).await?;
                if !follow(&shared, caller, session, &mut talk, &mut out).await? {
                    return Ok(());
                }
                let more = stirred(&shared, session, seen, &mut changed);
                match patiently(&out, more).await {
                    Some(more) => more?,
                    None => return Ok(()),
                }
            }
        };
        let end: Result<(), SeiError> = end.await;
        if let Err(e) = end {
            out.finish(End::Failed(&e)).await;
        }
    });
    Ok(response)
}

/// How long nothing may be heard of a Session before it is looked at anyway.
const LOOK: Duration = Duration::from_secs(5);

/// Only a few Sessions are looked at at once, however many are watched, so that everything else
/// goes on meanwhile.
static LOOKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// How a Session stands now, to see later whether anything happened.
async fn place(shared: &Shared, session: AgentId) -> Result<Option<String>, SeiError> {
    let _turn = LOOKS.acquire().await;
    Ok(shared.store.place(session).await?)
}

/// Wait until a Session does not stand any more as it was `seen` before all of it was told.
async fn stirred(
    shared: &Shared,
    session: AgentId,
    seen: Option<String>,
    changed: &mut tokio::sync::watch::Receiver<()>,
) -> Result<(), SeiError> {
    let mut leaving = shared.leaving.subscribe();
    loop {
        // Many things happen at once when a turn starts or ends.
        tokio::time::sleep(Duration::from_millis(100)).await;
        changed.mark_unchanged();
        if shared.live.lock().unwrap().contains_key(&session) {
            return Ok(());
        }
        if place(shared, session).await? != seen {
            return Ok(());
        }
        tokio::select! {
            _ = changed.changed() => {}
            () = tokio::time::sleep(LOOK) => {}
            () = crate::worker::left(&mut leaving) => return Err(moved_on()),
        }
    }
}

/// How many resources one run may watch.
const RESOURCES: usize = 256;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Resource {
    operation: String,
    #[serde(default)]
    arguments: serde_json::Map<String, Value>,
}

/// Watch many things in one run, so that a client needs one connection for all it shows. Each
/// notice says which of them it is of, and one that ends does not end the others.
async fn watch(
    shared: &Arc<Shared>,
    caller: Caller,
    mut params: Value,
    begun: Begun,
) -> Result<Response<Body>, SeiError> {
    let resources: Vec<Resource> = serde_json::from_value(params["resources"].take())
        .map_err(|e| error(ErrorCode::InvalidParams, &format!("resources: {e}")))?;
    if !(1..=RESOURCES).contains(&resources.len()) {
        return Err(error(
            ErrorCode::InvalidParams,
            &format!("resources has 1 to {RESOURCES} entries"),
        ));
    }
    let mut watched = tokio::task::JoinSet::new();
    let (to, mut from) = mpsc::channel(64);
    let (through, draws) = (begun.held.what.clone(), begun.draws.clone());
    for (n, resource) in resources.into_iter().enumerate() {
        let mut params = Value::Object(resource.arguments);
        let session = match resource.operation.as_str() {
            "feed.watch" => None,
            "session.attach" => {
                view(shared, caller, "session.attach", &mut params).await?;
                let target = params["target"].as_str().unwrap_or_default();
                Some(listener(&shared.store, target).await?.session_id.agent())
            }
            "panel.open" => {
                let id = params["panel_id"].as_str().unwrap_or_default().to_owned();
                panels::there(shared, caller, &id).await?;
                let (shared, to) = (shared.clone(), to.clone());
                let (through, draws) = (through.clone(), draws.clone());
                watched.spawn(async move {
                    let can = (&*through, draws.as_ref());
                    let ended = watch_panel(&shared, caller, &id, can, n, &to).await;
                    let data = ended.map_or_else(|e| json!({ "error": e }), |()| json!({}));
                    let _ = to.send((n, One::Told(over(data)))).await;
                });
                continue;
            }
            _ => {
                return Err(error(
                    ErrorCode::InvalidParams,
                    "a resource is feed.watch, session.attach or panel.open",
                ));
            }
        };
        if session.is_none() {
            view(shared, caller, &resource.operation, &mut params).await?;
        }
        let (shared, to) = (shared.clone(), to.clone());
        watched.spawn(async move {
            let ended = watch_one(&shared, caller, session, params, n, &to).await;
            let data = match ended {
                Ok(()) => return,
                Err(e) => json!({ "error": e }),
            };
            let _ = to.send((n, One::Told(over(data)))).await;
        });
    }
    drop(to);
    let (mut out, response) = begun.open(true);
    tokio::spawn(async move {
        // They end with this.
        let _watched = watched;
        while let Some(told) = patiently(&out, from.recv()).await {
            let text = match told {
                None => return out.finish(End::Done(None)).await,
                Some((n, One::Told(told))) => out.teller.notice(told, Some(n)),
                Some((_, One::Panel(shown))) => out.teller.panel(*shown),
            };
            if !out.tell(text).await {
                return;
            }
        }
    });
    Ok(response)
}

/// What is told of one resource.
enum One {
    Told(Told),
    Panel(Box<Shown>),
}

fn over(data: Value) -> Told {
    Told {
        topic: "resource.ended".into(),
        cursor: None,
        data,
    }
}

/// Tell how a panel is now and each time that it is another one or something was filled in in it,
/// also on another device, until it is over. Whoever made it is not asked again.
async fn watch_panel(
    shared: &Arc<Shared>,
    caller: Caller,
    id: &str,
    (through, draws): (&dyn Interaction, Option<&Draws>),
    n: usize,
    to: &mpsc::Sender<(usize, One)>,
) -> Result<(), SeiError> {
    let mut changed = shared.queues.subscribe();
    let mut leaving = shared.leaving.subscribe();
    let mut seen = None;
    loop {
        changed.mark_unchanged();
        let panel = panels::there(shared, caller, id).await?;
        let draft = panel.draft.as_ref().map(|draft| (draft.id, draft.revision));
        let now = (panel.revision, draft, panel.closed, panel.allows.clone());
        if seen.as_ref() != Some(&now) {
            seen = Some(now);
            let closed = panel.closed;
            let shown = panels::again(shared, caller, panel, through, draws).await?;
            if to.send((n, One::Panel(Box::new(shown)))).await.is_err() || closed {
                return Ok(());
            }
        }
        tokio::select! {
            _ = changed.changed() => {}
            // Who made it may be gone, or the right to see it, without anybody saying so.
            () = tokio::time::sleep(LOOK) => {}
            () = crate::worker::left(&mut leaving) => return Err(moved_on()),
        }
    }
}

/// Tell all of one resource, until it cannot be told any more or nobody listens.
async fn watch_one(
    shared: &Arc<Shared>,
    caller: Caller,
    session: Option<AgentId>,
    mut params: Value,
    n: usize,
    to: &mpsc::Sender<(usize, One)>,
) -> Result<(), SeiError> {
    let method = match session {
        Some(_) => "session.attach",
        None => "feed.watch",
    };
    let mut changed = shared.queues.subscribe();
    loop {
        if session.is_some() {
            params["follow"] = json!(true);
        }
        let seen = match session {
            Some(session) => place(shared, session).await?,
            None => None,
        };
        // Until it has something to say, which is when most of the looking is done. The feed can be
        // quiet for long.
        let turn = match session {
            Some(_) => Some(LOOKS.acquire().await),
            None => None,
        };
        let mut answers = Asked::new(shared, caller, method, params.clone(), None).await?;
        let mut piece = answers.next().await;
        drop(turn);
        let end = loop {
            match piece {
                Piece::End(end) => break end,
                Piece::Told(told) => {
                    if to.send((n, One::Told(told))).await.is_err() {
                        return Ok(());
                    }
                }
            }
            piece = answers.next().await;
        };
        // Nothing is held for a Session while nothing happens in it.
        drop(answers);
        let Some(session) = session else {
            return end.map(|_| ());
        };
        match end {
            Ok(result) => {
                params["cursor"] = result["cursor"].clone();
                stirred(shared, session, seen, &mut changed).await?;
            }
            // Its history changed, and comes from the start again.
            Err(e) if e.code == ErrorCode::ResyncRequired => {
                params["cursor"] = Value::Null;
                let topic = "stream.reset".into();
                let told = Told {
                    topic,
                    cursor: None,
                    data: json!({}),
                };
                if to.send((n, One::Told(told))).await.is_err() {
                    return Ok(());
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whom a thread is with. A client that knows nothing of Sei makes up its threads, and all of
/// those are with the Bot that is always there.
fn with(thread: &str) -> &str {
    let known = thread.parse::<AgentId>().is_ok() || thread.parse::<SessionId>().is_ok();
    match thread.starts_with('@') || known {
        true => thread,
        false => "@sei",
    }
}

/// Send what the user says to a Bot or a Session, and tell what comes of it.
async fn converse(
    shared: &Arc<Shared>,
    caller: Caller,
    thread: &str,
    (said, models): (Say, Option<Value>),
    mut begun: Begun,
) -> Result<Response<Body>, SeiError> {
    use sei_store::CallStore;
    let target = with(thread);
    let session = (listener(&shared.store, target).await).map_err(|e| match caller {
        Caller::Local(_) => e,
        // The same as for one it may not see.
        Caller::Device(_) => error(ErrorCode::ScopeForbidden, "there is no such thread for you"),
    });
    let session = session?;
    let elsewhere = session.provider.starts_with(sei_types::policy::AGENT);
    let mut params = json!({ "target": session.session_id, "background": true });
    let session = session.session_id.agent();
    // Before anything is taken in.
    view(shared, caller, "agent.send", &mut params).await?;
    let before = tip(&shared.store, session).await?;
    if said.offers.is_some() && !elsewhere {
        begun
            .warnings
            .push("the tools of the application are not used".into());
    }
    let offers = said.offers.filter(|_| elsewhere);
    let gave = !said.answers.is_empty();
    let mut known = None;
    for answer in said.answers {
        known = Some(given(shared, caller, session, answer).await?);
    }
    if said.news.is_empty() {
        let offer = offers.map(|offers| calls::offered(caller, &offers));
        let mut sent = calls::go_on(shared, session, offer.transpose()?).await?;
        // They went to the agent before, and what it said to that is told again.
        if let (None, Some(call)) = (sent, known)
            && shared.store.open_calls(session).await?.is_empty()
        {
            sent = shared.store.went_with(call).await?;
        }
        return match sent {
            Some(item) => {
                queue::pump(shared, session);
                let sent = json!({ "queue_item_id": item });
                answered(shared, caller, session, &sent, before, begun).await
            }
            None => {
                let (mut out, response) = begun.open(false);
                let shared = shared.clone();
                tokio::spawn(async move {
                    let end = waits(&shared, caller, session, None, &mut out).await;
                    match end {
                        Ok(true) => {}
                        Ok(false) => out.finish(End::Done(None)).await,
                        Err(e) => out.finish(End::Failed(&e)).await,
                    }
                });
                Ok(response)
            }
        };
    }
    if gave {
        queue::pump(shared, session);
    }
    let mut sent = None;
    let last = said.news.len() - 1;
    for (n, one) in said.news.into_iter().enumerate() {
        let (mut text, attach) = parts(shared, caller, one.parts, &mut begun.warnings).await?;
        if n == last && !said.context.is_empty() {
            text.push_str("\n\nFrom the application the user writes in:");
            for (what, value) in &said.context {
                text.push_str(&format!("\n- {what}: {value}"));
            }
        }
        let mut params = params.clone();
        params["content"] = json!(text);
        params["attach"] = json!(attach);
        params["panels"] = json!(models);
        params["offers"] = json!(offers);
        // The same message again is the same input, over however many runs a client sends it.
        let key = Sha256::digest(json!(["ag-ui", thread, one.id]).to_string());
        let key = Some(HEXLOWER.encode(&key));
        match ask(shared, caller, "agent.send", params, key).await {
            Ok(entry) => sent = Some(entry),
            // An earlier message that is already in may have had other words around it.
            Err(e) if e.code == ErrorCode::ConflictIdempotency && n < last => {}
            Err(e) => return Err(e),
        }
    }
    let sent = sent.expect("the last one is in");
    answered(shared, caller, session, &sent, before, begun).await
}

/// Take what a client says of something that the agent of this Session asked for. One that has its
/// answer already is only part of the conversation as the client repeats it.
async fn given(
    shared: &Arc<Shared>,
    caller: Caller,
    session: AgentId,
    answer: Value,
) -> Result<sei_types::id::EffectId, SeiError> {
    use sei_store::CallStore;
    let id = answer["call_id"].as_str().unwrap_or_default().parse();
    let none = |_| error(ErrorCode::InvalidParams, "there is no such call");
    let id: sei_types::id::EffectId = id.map_err(none)?;
    let call = shared.store.client_call(id).await?;
    if call.session != session.into() {
        return Err(error(ErrorCode::InvalidParams, "there is no such call"));
    }
    if !call.over && !call.settled() {
        ask(shared, caller, "tool.answer", answer, None).await?;
    }
    Ok(id)
}

/// Tell what the agent waits for now, and hand this client what only it was asked for. `turn` is the
/// one that asked. `false` if nothing is missing.
async fn waits(
    shared: &Arc<Shared>,
    caller: Caller,
    session: AgentId,
    turn: Option<sei_types::id::PhysicalSessionId>,
    out: &mut Out,
) -> Result<bool, SeiError> {
    use sei_store::CallStore;
    let mut missing = shared.store.open_calls(session).await?;
    missing.retain(|one| !one.settled() && turn.is_none_or(|turn| one.turn == turn));
    // Nothing is handed to somebody who is not there.
    if missing.is_empty() || out.to.is_closed() {
        return Ok(false);
    }
    let (questions, tools): (Vec<_>, Vec<_>) = missing.into_iter().partition(|one| one.question);
    let mut mine = Vec::new();
    let mut waiting = Vec::new();
    for one in tools {
        // It is refused to whoever did not offer it, and the second time.
        let taken = match turn {
            Some(_) => {
                let params = json!({ "call_id": one.id });
                ask(shared, caller, "tool.take", params, None)
                    .await
                    .map(|_| ())
            }
            None => Err(error(ErrorCode::Conflict, "it is not for this device now")),
        };
        match taken {
            Ok(()) => mine.push(one),
            Err(e) => waiting.push(json!({ "callId": one.id, "name": one.name,
                "state": one.state, "why": e.message })),
        }
    }
    let text = out.teller.calls(&mine);
    if !out.tell(text).await {
        return Ok(true);
    }
    let ids: Vec<_> = mine.iter().map(|one| one.id.to_string()).collect();
    let mut result = json!({ "sessionId": SessionId::from(session), "waiting": waiting });
    if !questions.is_empty() {
        // An end with questions has no field for the calls.
        result["pendingToolCallIds"] = json!(ids);
    }
    out.finish(End::Waits(ids, questions, Some(result))).await;
    Ok(true)
}

/// Tell what comes of a message that is in the queue. `before` is where the history ended then.
async fn answered(
    shared: &Arc<Shared>,
    caller: Caller,
    session: AgentId,
    sent: &Value,
    before: Option<String>,
    begun: Begun,
) -> Result<Response<Body>, SeiError> {
    let item: QueueItemId = serde_json::from_value(sent["queue_item_id"].clone())
        .map_err(|_| internal("an input without an ID"))?;
    // One that was in already may have its answer in what came before.
    let known = shared.store.queue_item(item).await?.input_event_id;
    let before = before.filter(|_| known.is_none());
    let (out, response) = begun.open(false);
    let follow = Follow::new(&SessionId::from(session).to_string(), before);
    tokio::spawn(tell(shared.clone(), caller, session, item, follow, out));
    Ok(response)
}

/// What a message says, and the files that go with it. A file that is only named by its address
/// is left out: nothing is fetched because a message asks for it.
async fn parts(
    shared: &Arc<Shared>,
    caller: Caller,
    parts: Vec<Part>,
    warnings: &mut Vec<String>,
) -> Result<(String, Vec<Value>), SeiError> {
    let (mut text, mut attach) = (Vec::new(), Vec::new());
    for (n, part) in parts.into_iter().enumerate() {
        let (mime_type, value) = match part {
            Part::Text(said) => {
                text.push(said);
                continue;
            }
            Part::File { kind, data } => (kind, data),
            Part::Other => {
                warnings.push(format!("part {n} of a message was left out: only text, images and documents that are in the message are taken"));
                continue;
            }
        };
        let kind = mime_type.rsplit('/').next().unwrap_or_default();
        let params =
            json!({ "name": format!("file-{}.{kind}", n + 1), "data": value, "last": true });
        match ask(shared, caller, "attachment.put", params, None).await {
            Ok(file) => attach.push(json!({ "upload": file["upload"] })),
            Err(e) => warnings.push(format!("part {n} of a message was left out: {}", e.message)),
        }
    }
    let text = match text.join("\n") {
        text if text.trim().is_empty() && !attach.is_empty() => "See what is attached.".into(),
        text => text,
    };
    Ok((text, attach))
}

/// Where the history of a Session ends now.
async fn tip(store: &StorePool, session: AgentId) -> Result<Option<String>, SeiError> {
    use sei_store::TimelineStore;
    let view = crate::live::view(store).await?;
    let segments = store.segments(session).await?;
    let Some(segment) = segments
        .iter()
        .rfind(|s| s.bounds.through_stream_seq > s.bounds.after_stream_seq)
    else {
        return Ok(None);
    };
    let (id, last) = (segment.bounds.segment_id, segment.bounds.through_stream_seq);
    let found = store.event_at(session, id, last).await;
    // Of what is archived there is no such place. All of the history is looked through then.
    let Some(event) = found? else {
        return Ok(None);
    };
    let cursor = crate::live::Cursor {
        session,
        segment: id.cast_signed(),
        path_version: segment.path_version,
        seq: last.cast_signed(),
        event,
        view,
    };
    Ok(Some(cursor.encode()))
}

/// Tell what comes of one input until its turn is settled. A client that goes only stops
/// listening: the input is in the queue.
async fn tell(
    shared: Arc<Shared>,
    caller: Caller,
    session: AgentId,
    item: QueueItemId,
    mut talk: Follow,
    mut out: Out,
) {
    let mut changed = shared.queues.subscribe();
    let mut leaving = shared.leaving.subscribe();
    let end = async {
        loop {
            changed.mark_unchanged();
            let entry = shared.store.queue_item(item).await?;
            let waits = queue::waits(&shared, session, &entry).await?;
            if let Some(input) = entry.input_event_id {
                out.teller.answers(&input.to_string());
                if !follow(&shared, caller, session, &mut talk, &mut out).await? {
                    return Ok(None);
                }
            }
            if !waits {
                return Ok(Some(entry));
            }
            let next = async {
                tokio::select! {
                    _ = changed.changed() => Ok(()),
                    () = crate::worker::left(&mut leaving) => Err(moved_on()),
                }
            };
            match patiently(&out, next).await {
                Some(next) => next?,
                None => return Ok(None),
            }
        }
    };
    let end: Result<_, SeiError> = end.await;
    let entry = match end {
        Ok(Some(entry)) => entry,
        Ok(None) => return,
        Err(e) => return out.finish(End::Failed(&e)).await,
    };
    use sei_types::event::Outcome;
    let result = json!({ "sessionId": SessionId::from(session), "queueItemId": item, "cursor": talk.cursor(),
        "input": entry.input_event_id });
    if entry.outcome == Some(Outcome::Succeeded)
        && let Some(turn) = entry.physical_session_id
    {
        match waits(&shared, caller, session, Some(turn), &mut out).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => return out.finish(End::Failed(&e)).await,
        }
    }
    match (entry.outcome, entry.status) {
        (Some(Outcome::Succeeded), _) => out.finish(End::Done(Some(result))).await,
        (Some(Outcome::Cancelled | Outcome::Interrupted), _)
        | (None, QueueItemStatus::Recalled) => out.finish(End::Cancelled).await,
        (outcome, status) => {
            let paused = outcome.is_none() && status == QueueItemStatus::Paused;
            let why = entry.reason.unwrap_or_else(|| match paused {
                true => "the message is in and waits, because the queue is paused".into(),
                false => "the turn did not end well".into(),
            });
            let code = match paused {
                true => ErrorCode::QueuePaused,
                false => ErrorCode::Conflict,
            };
            out.finish(End::Failed(&error(code, &why))).await
        }
    }
}

/// Tell what the Session does until it does nothing more for now. `false` once the client is gone.
async fn follow(
    shared: &Arc<Shared>,
    caller: Caller,
    session: AgentId,
    talk: &mut Follow,
    out: &mut Out,
) -> Result<bool, SeiError> {
    loop {
        let params = talk.params();
        let mut answers = Asked::new(shared, caller, Follow::METHOD, params, None).await?;
        let end = loop {
            match patiently(out, answers.next()).await {
                None => return Ok(false),
                Some(Piece::End(end)) => break end,
                Some(Piece::Told(told)) => {
                    let before = talk.cursor().map(str::to_owned);
                    let seen = talk.told(told);
                    let there = matches!(seen, Some(Seen::CaughtUp));
                    let text = seen.map(|seen| out.teller.seen(seen));
                    if !out.tell(text.unwrap_or_default()).await
                        || !panels_of(shared, caller, session, there, out).await?
                    {
                        return Ok(false);
                    }
                    if (there || talk.cursor() != before.as_deref())
                        && let Some(cursor) = talk.cursor()
                    {
                        let text = out.teller.reached(cursor);
                        if !out.tell(text).await {
                            return Ok(false);
                        }
                    }
                }
            }
        };
        match talk.ended(end.map_err(sei_link::follow::Error::Refused)) {
            Next::Again(Some(_)) => {
                out.teller.again();
                out.due = out.watched;
            }
            Next::Again(None) if shared.life.lock().unwrap().phase == Phase::Stopping => {
                return Err(shutting_down());
            }
            Next::Again(None) => {}
            Next::End(_) => return Ok(true),
            Next::Stop(sei_link::follow::Error::Refused(e)) => return Err(e),
            Next::Stop(e) => return Err(internal(e)),
        }
    }
}

/// Tell the panels that came up just now, and once those that were open before.
async fn panels_of(
    shared: &Arc<Shared>,
    caller: Caller,
    session: AgentId,
    there: bool,
    out: &mut Out,
) -> Result<bool, SeiError> {
    use sei_store::PanelStore;
    let through = out.held.what.clone();
    let mut now = Vec::new();
    if there && std::mem::take(&mut out.due) {
        now = shared.store.open_panels(session).await?;
    }
    for id in out.teller.panels() {
        let id = id.parse().map_err(|_| internal("a panel without an ID"))?;
        // It is gone if what it is of was erased meanwhile.
        now.extend(shared.store.panel(id).await?);
    }
    for panel in now {
        let shown = panels::made(shared, caller, &panel, &*through, out.draws.as_ref()).await?;
        let text = out.teller.panel(shown);
        if !out.tell(text).await {
            return Ok(false);
        }
    }
    Ok(true)
}
