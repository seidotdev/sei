//! The AG-UI entrance, `POST /ag-ui`: plain HTTP and Server-Sent Events on the same connections
//! as Sei's own frames. It asks the daemon like any other client of the same caller, so there is
//! one place that decides what the caller may do.
use super::*;
use crate::agui::{self, Kind, Talk};
use ag_ui::{
    Event, InputContent, InputContentSource, RunAgentInput, RunOutcome, SseFormatter, UserContent,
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
    follow::{Follow, Next},
    rpc::Told,
};
use sei_store::{DeviceStore as _, QueueStore as _};
use sei_types::{envelope::Position, id::QueueItemId, schema::QueueItemStatus};
use sha2::{Digest, Sha256};
use std::{convert::Infallible, pin::Pin};
use tokio::sync::mpsc;

type Body = UnsyncBoxBody<Bytes, Infallible>;

/// What one request may hold, like a frame.
const MOST: usize = frame::MAX_FRAME as usize;
/// How long nothing is said before the client is told that the run is still there.
const QUIET: Duration = Duration::from_secs(15);
/// A refusal that comes within this time is an HTTP status. A later one ends the run.
const SOON: Duration = Duration::from_secs(5);
/// The same for what has no answer but only something to tell, perhaps much later.
const QUICK: Duration = Duration::from_secs(1);

/// Whether a connection that starts with this byte speaks HTTP. The length of a frame starts
/// with a zero.
pub(super) fn starts(first: u8) -> bool {
    first.is_ascii_uppercase()
}

/// Serve one connection until it ends or the daemon does.
pub(super) async fn serve(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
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
        .header_read_timeout(HELLO)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(serving);
    tokio::select! {
        _ = &mut serving => return,
        () = async { let _ = closing.wait_for(|closing| *closing).await; } => {}
    }
    serving.as_mut().graceful_shutdown();
    let _ = serving.await;
}

fn json_body(status: StatusCode, body: &Value) -> Response<Body> {
    let mut answer = Response::new(Full::from(body.to_string()).boxed_unsync());
    *answer.status_mut() = status;
    let kind = header::HeaderValue::from_static("application/json");
    answer.headers_mut().insert(header::CONTENT_TYPE, kind);
    answer
}

fn refused(e: &SeiError) -> Response<Body> {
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
            let may = |operation: &str| match (&access, remote_right(operation)) {
                (None, _) => true,
                (Some(chain), Some((permission, _))) => somewhere(chain, permission),
                _ => false,
            };
            return json_body(StatusCode::OK, &agui::capabilities(may));
        }
        "/ag-ui" if post => {}
        "/ag-ui" | "/ag-ui/capabilities" => {
            return told(
                StatusCode::METHOD_NOT_ALLOWED,
                "use POST /ag-ui, or GET for capabilities",
            );
        }
        _ => return told(StatusCode::NOT_FOUND, "there is only /ag-ui here"),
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
    let Ok(body) = Limited::new(request.into_body(), MOST).collect().await else {
        return told(
            StatusCode::PAYLOAD_TOO_LARGE,
            "a request holds 4 MiB at most",
        );
    };
    let mut warnings = Vec::new();
    let run = async {
        let input = agui::read(&body.to_bytes(), &mut warnings)?;
        match agui::operation(&input, &mut warnings)? {
            Some(asked) => operate(shared, caller, input, asked, &mut warnings).await,
            None => converse(shared, caller, input, &mut warnings).await,
        }
    };
    run.await.unwrap_or_else(|e| refused(&e))
}

/// Where the events of one answer go.
struct Out {
    to: mpsc::Sender<Bytes>,
    thread: String,
    run: String,
}

impl Out {
    /// Start an answer. What runs from now on ends with an event, not with a status.
    fn open(input: &RunAgentInput, warnings: &mut Vec<String>) -> (Self, Response<Body>) {
        let (to, from) = mpsc::channel::<Bytes>(64);
        let (thread, run) = (input.thread_id.as_str(), input.run_id.as_str());
        let mut started = ag_ui::RunStartedEvent {
            thread_id: thread.into(),
            run_id: run.into(),
            ..Default::default()
        };
        started.protocol_version = Some(ag_ui::PROTOCOL_VERSION.into());
        let mut first = frame_of(&Event::RunStarted(started));
        if !warnings.is_empty() {
            let told = Event::custom("dev.sei.warnings", json!(std::mem::take(warnings)));
            first.push_str(&frame_of(&told));
        }
        to.try_send(first.into()).expect("the first of 64");
        let body = futures_util::stream::unfold(from, |mut from| async {
            let next = from.recv().await?;
            Some((Ok::<_, Infallible>(Frame::data(next)), from))
        });
        let mut answer = Response::new(StreamBody::new(body).boxed_unsync());
        let headers = answer.headers_mut();
        for (name, value) in [
            (header::CONTENT_TYPE, ag_ui::SSE_MEDIA_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ] {
            headers.insert(name, header::HeaderValue::from_static(value));
        }
        let (thread, run) = (thread.to_owned(), run.to_owned());
        (Self { to, thread, run }, answer)
    }

    /// Whether the client is still there.
    async fn tell(&self, events: impl IntoIterator<Item = Event>) -> bool {
        let text: String = events.into_iter().map(|event| frame_of(&event)).collect();
        text.is_empty() || self.to.send(text.into()).await.is_ok()
    }

    async fn still_there(&self) -> bool {
        self.to
            .send(Bytes::from_static(b": still there\n\n"))
            .await
            .is_ok()
    }

    async fn failed(&self, e: &SeiError) {
        let mut event = ag_ui::RunErrorEvent::default();
        event.message.clone_from(&e.message);
        event.code = json!(e.code).as_str().map(str::to_owned);
        self.tell([Event::RunError(event)]).await;
    }

    async fn finished(&self, outcome: RunOutcome, result: Option<Value>) {
        let event = ag_ui::RunFinishedEvent {
            thread_id: self.thread.as_str().into(),
            run_id: self.run.as_str().into(),
            result,
            outcome: Some(outcome),
            ..Default::default()
        };
        self.tell([Event::RunFinished(event)]).await;
    }
}

fn frame_of(event: &Event) -> String {
    (SseFormatter::new().encode_to_string(event)).expect("an event is always JSON")
}

/// Ask the daemon for one thing, as this caller.
async fn ask(
    shared: &Arc<Shared>,
    caller: Caller,
    method: &str,
    mut params: Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let _request = admit(shared, method)?;
    let view = view(shared, caller, method, &mut params).await?;
    handle(&view, method, &params, key).await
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
    input: RunAgentInput,
    asked: agui::Operation,
    warnings: &mut Vec<String>,
) -> Result<Response<Body>, SeiError> {
    let params = Value::Object(asked.arguments);
    let method = asked.operation;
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
        let (out, response) = Out::open(&input, warnings);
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
                        let mut value = json!({ "data": told.data });
                        if let Some(cursor) = told.cursor {
                            value["cursor"] = json!(cursor);
                        }
                        let event = Event::custom(format!("dev.sei.{}", told.topic), value);
                        if !out.tell([event]).await {
                            return;
                        }
                    }
                    Piece::End(Ok(result)) => {
                        return out.finished(RunOutcome::Success, Some(result)).await;
                    }
                    Piece::End(Err(e)) => return out.failed(&e).await,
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
    let (out, response) = Out::open(&input, warnings);
    tokio::spawn(async move {
        let done = match done {
            Some(done) => Ok(done),
            None => match patiently(&out, doing).await {
                Some(done) => done.map_err(internal).and_then(|done| done),
                None => return,
            },
        };
        match done {
            Ok(result) => out.finished(RunOutcome::Success, Some(result)).await,
            Err(e) => out.failed(&e).await,
        }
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

/// Whom a thread is with. A client that knows nothing of Sei makes up its threads, and all of
/// those are with the Bot that is always there.
fn with(thread: &str) -> &str {
    match thread.starts_with('@') || thread.parse::<AgentId>().is_ok() {
        true => thread,
        false => "@sei",
    }
}

/// Send what the user says to a Bot or a Session, and tell what comes of it.
async fn converse(
    shared: &Arc<Shared>,
    caller: Caller,
    input: RunAgentInput,
    warnings: &mut Vec<String>,
) -> Result<Response<Body>, SeiError> {
    let invalid = |message| error(ErrorCode::InvalidParams, message);
    let news = agui::news(&input);
    if news.is_empty() {
        return Err(invalid("the last message must be one of the user"));
    }
    if !input.tools.is_empty() {
        warnings.push("the tools of the application are not used".into());
    }
    let target = with(input.thread_id.as_str());
    let session = (listener(&shared.store, target).await).map_err(|e| match caller {
        Caller::Local(_) => e,
        // The same as for one it may not see.
        Caller::Device(_) => error(ErrorCode::ScopeForbidden, "there is no such thread for you"),
    });
    let session = session?.session_id;
    let mut params = json!({ "target": session, "background": true });
    // Before anything is taken in.
    view(shared, caller, "agent.send", &mut params).await?;
    let before = tip(&shared.store, session).await?;
    let mut sent = None;
    let last = news.len() - 1;
    for (n, said) in news.into_iter().enumerate() {
        let id = said.id.as_str();
        let (mut text, attach) = parts(shared, caller, &said.content, warnings).await?;
        if n == last && !input.context.is_empty() {
            text.push_str("\n\nFrom the application the user writes in:");
            for context in &input.context {
                text.push_str(&format!("\n- {}: {}", context.description, context.value));
            }
        }
        let mut params = params.clone();
        params["content"] = json!(text);
        params["attach"] = json!(attach);
        // The same message again is the same input, over however many runs a client sends it.
        let thread = input.thread_id.as_str();
        let key = Sha256::digest(json!(["ag-ui", thread, id]).to_string());
        let key = Some(HEXLOWER.encode(&key));
        match ask(shared, caller, "agent.send", params, key).await {
            Ok(entry) => sent = Some(entry),
            // An earlier message that is already in may have had other words around it.
            Err(e) if e.code == ErrorCode::ConflictIdempotency && n < last => {}
            Err(e) => return Err(e),
        }
    }
    let sent = sent.expect("the last one is in");
    let item: QueueItemId = serde_json::from_value(sent["queue_item_id"].clone())
        .map_err(|_| internal("an input without an ID"))?;
    // One that was in already may have its answer in what came before.
    let known = shared.store.queue_item(item).await?.input_event_id;
    let before = before.filter(|_| known.is_none());
    let (out, response) = Out::open(&input, warnings);
    let follow = Follow::new(&session.to_string(), before);
    let talk = Talk::new(follow, input.messages);
    tokio::spawn(tell(shared.clone(), caller, session, item, talk, out));
    Ok(response)
}

/// What a message says, and the files that go with it. A file that is only named by its address
/// is left out: nothing is fetched because a message asks for it.
async fn parts(
    shared: &Arc<Shared>,
    caller: Caller,
    content: &UserContent,
    warnings: &mut Vec<String>,
) -> Result<(String, Vec<Value>), SeiError> {
    let parts = match content {
        UserContent::Text(text) => return Ok((text.clone(), Vec::new())),
        UserContent::Parts(parts) => parts,
    };
    let (mut text, mut attach) = (Vec::new(), Vec::new());
    for (n, part) in parts.iter().enumerate() {
        let media = match part {
            InputContent::Text(part) => {
                text.push(part.text.as_str());
                continue;
            }
            InputContent::Image(media) | InputContent::Document(media) => Some(media),
            _ => None,
        };
        let source = media.map(|media| &media.source);
        let Some(InputContentSource::Data { value, mime_type }) = source else {
            warnings.push(format!("part {n} of a message was left out: only text, images and documents that are in the message are taken"));
            continue;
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
    mut talk: Talk,
    out: Out,
) {
    let mut changed = shared.queues.subscribe();
    let mut leaving = shared.leaving.subscribe();
    let end = async {
        loop {
            changed.mark_unchanged();
            let entry = shared.store.queue_item(item).await?;
            let waits = queue::waits(&shared, session, &entry).await?;
            if let Some(input) = entry.input_event_id {
                talk.from = Some(input.to_string());
                if !follow(&shared, caller, &mut talk, &out).await? {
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
    if !out.tell(talk.end()).await {
        return;
    }
    let entry = match end {
        Ok(Some(entry)) => entry,
        Ok(None) => return,
        Err(e) => return out.failed(&e).await,
    };
    use sei_types::event::Outcome;
    let result =
        json!({ "sessionId": session, "queueItemId": item, "cursor": talk.follow.cursor() });
    match (entry.outcome, entry.status) {
        (Some(Outcome::Succeeded), _) => out.finished(RunOutcome::Success, Some(result)).await,
        (Some(Outcome::Cancelled | Outcome::Interrupted), _)
        | (None, QueueItemStatus::Recalled) => out.finished(RunOutcome::Cancelled, None).await,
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
            out.failed(&error(code, &why)).await
        }
    }
}

/// Tell what the Session does until it does nothing more for now. `false` once the client is gone.
async fn follow(
    shared: &Arc<Shared>,
    caller: Caller,
    talk: &mut Talk,
    out: &Out,
) -> Result<bool, SeiError> {
    loop {
        let params = talk.follow.params();
        let mut answers = Asked::new(shared, caller, Follow::METHOD, params, None).await?;
        let end = loop {
            match patiently(out, answers.next()).await {
                None => return Ok(false),
                Some(Piece::End(end)) => break end,
                Some(Piece::Told(told)) => {
                    let events = talk.take(told);
                    if !out.tell(events).await {
                        return Ok(false);
                    }
                }
            }
        };
        match talk
            .follow
            .ended(end.map_err(sei_link::follow::Error::Refused))
        {
            Next::Again(Some(_)) => talk.again(),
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
