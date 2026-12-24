//! An agent that runs somewhere else and speaks AG-UI. It is only talked to: it is sent what was
//! said and offered no tool, and all it answers is material. There is no process here, so what it
//! does over there cannot be stopped or looked at, and an answer that breaks off stays unknown.
use super::{
    Attached, Boxed, NotSent, Out, TurnEnd, TurnOutcome, TurnSpec, Undelivered,
    capture::{Capture, Done},
    unavailable,
};
use crate::proxy::Class;
use ag_ui::{
    Event, InputContent, InputContentSource, MediaInputContent, Message, MessageId, ResumeEntry,
    RunAgentInput, Tool, ToolCallId, ToolContent, ToolMessage,
    client::{
        AbortHandle, Error, MessageChangeKind, RunEnd, Thread, ThreadSnapshot, Transport,
        TransportStream, Update,
        transport::{TransportFuture, decode_raw_events},
    },
};
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, header};
use sei_types::{policy::IN_PANEL, store::Opened};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

/// The most that is read of one answer.
const MAX_RUN: usize = 64 * 1024 * 1024;
const MAX_REFUSAL: usize = 64 * 1024;
/// How long an answer may stay open after it said that it is over. A failure can still follow.
const LATE: Duration = Duration::from_secs(5);
/// The most that is kept of a name or of the arguments of a tool over there.
const MAX_INPUT: usize = 64 * 1024;

/// How a tool is called that shows a panel. Only Sei itself names one like this.
pub const PANEL: &str = "sei.panel";
/// The same for one that asks something of the application.
pub const ASKS: &str = "sei.asks";
/// The kind of activity that a panel is.
const ACTIVITY: &str = "a2ui-surface";
const OPERATIONS: &str = "a2ui_operations";
/// The most that a panel may hold.
const MAX_PANEL: usize = 1024 * 1024;

/// Where Sei keeps what the next request has to repeat.
#[derive(Serialize, Deserialize)]
struct Kept {
    last_turn_id: String,
    thread: ThreadSnapshot,
    /// Why its last panel was not taken, which it has not been told yet.
    #[serde(default)]
    owed: Option<Value>,
}

/// What of panels goes with a turn: what clients can draw, and perhaps what was done in one.
#[derive(Default, Deserialize)]
struct Panels {
    capabilities: Value,
    did: Option<Did>,
    /// What is filled in in the panels that want that with every message.
    #[serde(default)]
    models: Value,
    #[serde(default)]
    tools: Offer,
    /// What the application answered to what the last turn asked of it.
    #[serde(default)]
    answers: Vec<Answer>,
    #[serde(default)]
    resume: Vec<ResumeEntry>,
    /// The message only says so once more.
    #[serde(default)]
    alone: bool,
}

/// The tools of the application, which it uses itself.
#[derive(Default, Deserialize)]
struct Offer {
    #[serde(default)]
    tools: Vec<Tool>,
}

#[derive(Deserialize)]
struct Answer {
    call: ToolCallId,
    content: ToolContent,
    error: Option<String>,
}

/// Whether an agent can be given this as what a tool gave.
pub fn fits_answer(content: &Value) -> Result<(), String> {
    if content.is_null() {
        return Ok(());
    }
    let fits: Result<ToolContent, _> = serde_json::from_value(content.clone());
    (fits.map(|_| ())).map_err(|e| format!("content is a text, or parts as AG-UI has them: {e}"))
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Did {
    instance_id: String,
    revision: i64,
    message: Value,
}

fn folder(cwd: &Path) -> PathBuf {
    cwd.join("agui")
}

type Heard = Arc<Mutex<Option<oneshot::Sender<Result<(), Undelivered>>>>>;

/// The way there, which is the daemon's: it alone has the address and the credential.
struct Http {
    port: u16,
    path: String,
    token: String,
    /// Told once it is known whether the agent has the request.
    heard: Heard,
}

impl Transport for Http {
    fn run(&self, input: RunAgentInput) -> TransportFuture {
        let body = serde_json::to_vec(&input);
        let request = Request::post(&self.path)
            .header(header::HOST, "127.0.0.1")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "text/event-stream");
        let (port, heard) = (self.port, self.heard.clone());
        Box::pin(async move {
            let request = request.body(Full::new(Bytes::from(body?)));
            let request = request.map_err(|e| Error::Request(e.to_string()))?;
            let asked = ask(port, request).await;
            let heard = heard.lock().unwrap().take();
            let (told, answer) = match asked {
                Ok(answer) => (Ok(()), Ok(answer)),
                Err(why) => {
                    let (Undelivered::NotSent(said) | Undelivered::Unknown(said)) = &why;
                    let said = Error::Request(said.clone());
                    (Err(why), Err(said))
                }
            };
            if let Some(heard) = heard {
                let _ = heard.send(told);
            }
            let body = Limited::new(answer?, MAX_RUN).into_data_stream();
            Ok(TransportStream::json(decode_raw_events(
                body.map(|part| part.map_err(io::Error::other)),
            )))
        })
    }
}

async fn ask(
    port: u16,
    request: Request<Full<Bytes>>,
) -> Result<hyper::body::Incoming, Undelivered> {
    let gone =
        |e: &dyn std::fmt::Display| Undelivered::NotSent(format!("Sei was not reached: {e}"));
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
    let stream = hyper_util::rt::TokioIo::new(stream.map_err(|e| gone(&e))?);
    let (mut sender, link) =
        (hyper::client::conn::http1::handshake(stream).await).map_err(|e| gone(&e))?;
    tokio::spawn(link);
    let answer = sender.send_request(request).await.map_err(|e| {
        Undelivered::Unknown(format!(
            "the connection broke before the agent answered ({e}), so nobody knows whether it \
             works on this; it was not sent again"
        ))
    })?;
    let status = answer.status();
    let kind = answer.headers().get(header::CONTENT_TYPE);
    let kind = kind.and_then(|kind| kind.to_str().ok()).unwrap_or_default();
    let kind = kind.split(';').next().unwrap_or_default().trim().to_owned();
    if status.is_success() && kind.eq_ignore_ascii_case("text/event-stream") {
        return Ok(answer.into_body());
    }
    if status.is_success() {
        return Err(Undelivered::Unknown(
            "the agent took the message, but what it answered is not AG-UI".into(),
        ));
    }
    let body = Limited::new(answer.into_body(), MAX_REFUSAL).collect();
    let body = tokio::time::timeout(LATE, body).await;
    let body = body.ok().and_then(Result::ok).map(|b| b.to_bytes());
    let said: Value = (body.as_ref())
        .and_then(|body| serde_json::from_slice(body).ok())
        .unwrap_or_default();
    let words = (said["error"]["message"].as_str())
        .or(said["message"].as_str())
        .unwrap_or_default();
    let why = format!("the agent answered {status}: {}", short(words, 500));
    // A refusal, or one that never got as far as the agent.
    match status.is_client_error() || said["error"]["code"] == "UNREACHED" {
        true => Err(Undelivered::NotSent(why)),
        false => Err(Undelivered::Unknown(format!(
            "{why}. Nobody knows what it did before that; it was not sent again"
        ))),
    }
}

fn short(text: &str, most: usize) -> &str {
    &text[..text.floor_char_boundary(most)]
}

struct Turn {
    id: String,
    /// Nothing, if all there is to say is what was done in a panel.
    message: Option<Message>,
    panels: Panels,
    out: mpsc::Sender<Out>,
    heard: oneshot::Sender<Result<(), Undelivered>>,
}

/// What of the agent's answer goes into the turn. No name in it is the agent's own, except that
/// of a tool.
pub(super) enum Frame {
    Delta {
        id: String,
        text: String,
    },
    Said {
        id: String,
        text: String,
    },
    /// A tool that it used over there, once it told the result.
    Used {
        id: String,
        name: String,
        input: Value,
        output: String,
        failed: bool,
    },
    End(TurnEnd),
}

pub(super) struct Session {
    thread: String,
    turns: mpsc::Sender<Turn>,
    frames: mpsc::Receiver<Frame>,
    abort: Arc<Mutex<Option<AbortHandle>>>,
}

impl Session {
    pub(super) fn open(
        spec: &TurnSpec,
        thread: String,
    ) -> Result<(Self, Opened), (NotSent, io::Error)> {
        let proxy = spec.proxy.as_ref();
        let lease = proxy.and_then(|p| p.leases.iter().find(|(_, l)| l.class == Class::Agent));
        let (Some(proxy), Some((name, lease))) = (proxy, lease) else {
            return Err(unavailable("config.toml has no such agent"));
        };
        let heard = Heard::default();
        let http = Http {
            port: proxy.port,
            path: format!("/agent/{name}"),
            token: lease.token.clone(),
            heard: heard.clone(),
        };
        let file = folder(&spec.cwd).join(format!("{thread}.json"));
        let mut owed = None;
        let snapshot = match &spec.resume_thread_id {
            None => ThreadSnapshot::new(thread.as_str()),
            Some(_) => match fs::read(&file) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err((NotSent::ThreadGone, e));
                }
                Err(e) => return Err(unavailable(e)),
                Ok(kept) => {
                    let kept: Option<Kept> = serde_json::from_slice(&kept).ok();
                    match kept.filter(|k| Some(&k.last_turn_id) == spec.last_turn_id.as_ref()) {
                        Some(kept) => {
                            owed = kept.owed;
                            kept.thread
                        }
                        None => {
                            let why = "what Sei kept of the conversation is not where it ended";
                            return Err((NotSent::HistoryChanged, io::Error::other(why)));
                        }
                    }
                }
            },
        };
        let talk = Thread::restore(http, snapshot).map_err(unavailable)?;
        let (turns, asked) = mpsc::channel(1);
        let (said, frames) = mpsc::channel(64);
        let abort = Arc::default();
        tokio::spawn(
            Talk {
                thread: talk,
                file,
                heard,
                abort: Arc::clone(&abort),
                said,
                owed,
            }
            .run(asked),
        );
        let opened = Opened {
            account_ref: super::account(&json!({ "agent": name })),
            ..Opened::default()
        };
        Ok((
            Self {
                thread,
                turns,
                frames,
                abort,
            },
            opened,
        ))
    }

    pub fn thread_id(&self) -> &str {
        &self.thread
    }

    pub(super) async fn send(
        &self,
        prompt: &str,
        images: &[&Attached],
        spec: &TurnSpec,
    ) -> Result<String, Undelivered> {
        let id = uuid::Uuid::new_v4().to_string();
        let panels = spec.attached.iter().find(|f| f.media_type == IN_PANEL);
        let panels = panels.map(|file| serde_json::from_str::<Panels>(&file.data));
        let panels = panels.transpose().map_err(|e| {
            Undelivered::NotSent(format!("what was done in the panel cannot be read: {e}"))
        })?;
        let panels = panels.unwrap_or_default();
        let message = match images {
            [] => Message::user(id.as_str(), prompt.to_owned()),
            images => {
                let image = |image: &&Attached| {
                    let mut part = MediaInputContent::new(InputContentSource::Data {
                        value: image.data.clone(),
                        mime_type: image.media_type.clone(),
                    });
                    part.metadata = Some(json!({ "filename": image.name }));
                    InputContent::Image(part)
                };
                let parts = std::iter::once(InputContent::text(prompt));
                let parts: Vec<_> = parts.chain(images.iter().map(image)).collect();
                Message::user(id.as_str(), parts)
            }
        };
        let (heard, told) = oneshot::channel();
        let gone = || Undelivered::NotSent("the conversation with the agent is over".into());
        // What was done in a panel is not said once more in words, unless the agent knows nothing
        // of what came before.
        let alone = (panels.did.is_some() || panels.alone)
            && prompt == spec.prompt
            && spec.resume_thread_id.is_some();
        let turn = Turn {
            id: id.clone(),
            message: (!alone).then_some(message),
            panels,
            out: spec.out.clone(),
            heard,
        };
        self.turns.send(turn).await.map_err(|_| gone())?;
        told.await.map_err(|_| gone())??;
        Ok(id)
    }

    pub async fn next(&mut self) -> Option<Frame> {
        self.frames.recv().await
    }

    pub fn observe(
        &mut self,
        frame: Frame,
        capture: &mut Capture,
        outcome: Option<&mut TurnOutcome>,
    ) -> Option<TurnEnd> {
        match frame {
            Frame::Delta { id, text } => capture.delta(&id, &text),
            Frame::Said { id, text } => capture.message(&id, &text, outcome),
            Frame::Used {
                id,
                name,
                input,
                output,
                failed,
            } => {
                capture.tool(&id, &name, &input);
                capture.tool_done(
                    &id,
                    &Done {
                        output: &output,
                        failed,
                        exit_code: None,
                    },
                );
            }
            Frame::End(end) => return Some(end),
        }
        None
    }

    /// Only this end stops: AG-UI has no way to stop an agent, or to ask whether it did.
    pub fn interrupt(&self) -> Boxed<()> {
        if let Some(abort) = &*self.abort.lock().unwrap() {
            abort.abort();
        }
        Box::pin(std::future::ready(()))
    }
}

/// The conversation, kept by one task for as long as it is loaded.
struct Talk {
    thread: Thread<Http>,
    file: PathBuf,
    heard: Heard,
    abort: Arc<Mutex<Option<AbortHandle>>>,
    said: mpsc::Sender<Frame>,
    owed: Option<Value>,
}

/// How each panel stands in what the agent said.
fn drawn(messages: &[Message]) -> HashMap<MessageId, Value> {
    let panel = |message: &Message| match message {
        Message::Activity(one) if one.activity_type == ACTIVITY => {
            Some((one.id.clone(), json!(one.content.get(OPERATIONS))))
        }
        _ => None,
    };
    messages.iter().filter_map(panel).collect()
}

impl Talk {
    async fn run(mut self, mut turns: mpsc::Receiver<Turn>) {
        while let Some(turn) = turns.recv().await {
            let id = turn.id.clone();
            let end = self.answer(turn).await;
            // Before it is told: a turn that is on record can always be followed by another one.
            if end == TurnEnd::Completed
                && let Err(e) = self.keep(&id)
            {
                eprintln!("sei: the conversation with an agent was not kept: {e}");
            }
            if self.said.send(Frame::End(end)).await.is_err() {
                return;
            }
        }
    }

    fn keep(&self, turn: &str) -> io::Result<()> {
        let folder = self.file.parent().expect("it is in one");
        (fs::DirBuilder::new().recursive(true).mode(0o700)).create(folder)?;
        let kept = Kept {
            last_turn_id: turn.into(),
            thread: self.thread.snapshot(),
            owed: self.owed.clone(),
        };
        let next = self.file.with_extension("new");
        let mut open = fs::OpenOptions::new();
        let file = open
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&next)?;
        serde_json::to_writer(io::BufWriter::new(&file), &kept)?;
        file.sync_all()?;
        fs::rename(&next, &self.file)
    }

    /// What goes with a request besides what was said.
    fn along(&mut self, panels: &Panels) -> Value {
        let mut of = json!({ "a2uiRendererCapabilities": panels.capabilities });
        match &panels.did {
            Some(did) => {
                of["instanceId"] = json!(did.instance_id);
                of["revision"] = json!(did.revision);
                of["message"] = did.message.clone();
            }
            None => {
                if let Some(owed) = self.owed.take() {
                    of["message"] = owed;
                }
            }
        }
        if !panels.models.is_null() {
            of["a2uiRendererDataModel"] = panels.models.clone();
        }
        match panels.capabilities.is_null() {
            true => json!({}),
            false => json!({ "sei": { "version": "1.0", "a2ui": of } }),
        }
    }

    /// Have the daemon check and keep a panel, and give what the history says of it.
    async fn show(
        &mut self,
        (id, panel): (&MessageId, &Value),
        out: &mpsc::Sender<Out>,
        news: &mut News,
    ) -> Frame {
        let taken = match panel.to_string().len() > MAX_PANEL {
            true => Err("a panel may hold 1 MB at most".to_owned()),
            false => {
                let params = json!({ "activity": id.as_str(), "operations": panel });
                let (answer, told) = oneshot::channel();
                let tool = PANEL.to_owned();
                let asked = Out::Diary {
                    tool,
                    params,
                    answer,
                };
                let _ = out.send(asked).await;
                match told.await {
                    Ok(told) => told.map(|told| serde_json::from_str(&told).unwrap_or(json!({}))),
                    Err(_) => Err("Sei did not take the panel".into()),
                }
            }
        };
        let (input, output, failed) = match taken {
            Ok(mut taken) => {
                if let Some(owed) = taken.get_mut("reply").filter(|owed| !owed.is_null()) {
                    self.owed = Some(owed.take());
                }
                let said = taken["said"].as_str().unwrap_or_default().to_owned();
                (
                    json!({ "panels": taken["panels"] }),
                    said,
                    taken["refused"] == true,
                )
            }
            Err(why) => (json!({ "panels": [] }), why, true),
        };
        Frame::Used {
            id: news.id(id),
            name: PANEL.into(),
            input,
            output,
            failed,
        }
    }

    /// Put what the application answered into the conversation. Gives what its questions got, if
    /// the agent waits for that. One that begins anew hears of it in words.
    fn answered(&mut self, turn: &mut Turn) -> Vec<ResumeEntry> {
        let waits = self.thread.unanswered_tool_calls();
        for (n, one) in turn.panels.answers.drain(..).enumerate() {
            if !waits.contains(&one.call) {
                continue;
            }
            let answer = Message::Tool(ToolMessage {
                id: format!("{}-answer-{n}", turn.id).into(),
                tool_call_id: one.call,
                content: one.content,
                error: one.error,
                ..Default::default()
            });
            if let Err(e) = self.thread.push_message(answer) {
                eprintln!("sei: an answer did not go to the agent: {e}");
            }
        }
        let asked = |one: &ResumeEntry| {
            let asked = self.thread.interrupts().iter();
            asked.clone().any(|asks| asks.id == one.interrupt_id)
        };
        turn.panels.resume.drain(..).filter(asked).collect()
    }

    /// Have the daemon keep what the agent asked of the application.
    async fn asks(&mut self, out: &mpsc::Sender<Out>, news: &News) -> Result<Frame, String> {
        let interrupts = self.thread.interrupts();
        let about: Vec<_> = (interrupts.iter())
            .filter_map(|asks| asks.tool_call_id.clone())
            .collect();
        let open = self.thread.unanswered_tool_calls();
        let calls = self.thread.messages().iter().flat_map(|message| {
            let calls = match message {
                Message::Assistant(said) => said.tool_calls.as_deref(),
                _ => None,
            };
            calls.unwrap_or_default().iter()
        });
        // A call that a question is about is answered with the question.
        let calls: Vec<_> = calls
            .filter(|call| open.contains(&call.id) && !about.contains(&call.id))
            .map(|call| {
                json!({ "id": call.id, "name": call.function.name,
                    "arguments": call.function.arguments })
            })
            .collect();
        let params = json!({ "calls": calls, "interrupts": interrupts });
        if params.to_string().len() > MAX_PANEL {
            return Err("the agent asked for too much at once".into());
        }
        let (answer, told) = oneshot::channel();
        let tool = ASKS.to_owned();
        let asked = Out::Diary {
            tool,
            params,
            answer,
        };
        let _ = out.send(asked).await;
        let gone = "Sei did not take what the agent asked for".to_owned();
        let told = told.await.map_err(|_| gone)??;
        let kept: Value = serde_json::from_str(&told).unwrap_or_default();
        Ok(Frame::Used {
            id: format!("{}-asks", news.turn),
            name: ASKS.into(),
            input: json!({ "calls": kept["calls"] }),
            output: kept["said"].as_str().unwrap_or_default().into(),
            failed: false,
        })
    }

    async fn answer(&mut self, mut turn: Turn) -> TurnEnd {
        let before = drawn(self.thread.messages());
        let along = self.along(&turn.panels);
        self.thread.set_forwarded_props(along);
        self.thread
            .set_tools(std::mem::take(&mut turn.panels.tools.tools));
        let resume = self.answered(&mut turn);
        let (mut end, mut news) = (self.run_one(&turn.id, turn.message, resume, turn.heard)).await;
        // How each panel stands at the end, in their order. What comes between is not shown by
        // itself.
        let changed: Vec<_> = {
            let messages = self.thread.messages();
            let mut now = drawn(messages);
            let changed = messages.iter().filter_map(|message| {
                let panel = now.remove(message.id())?;
                (before.get(message.id()) != Some(&panel)).then(|| (message.id().clone(), panel))
            });
            changed.collect()
        };
        for (id, panel) in &changed {
            let frame = self.show((id, panel), &turn.out, &mut news).await;
            let _ = self.said.send(frame).await;
        }
        // Only now: up to its very end a call can still change, or fail with all the rest.
        let waits =
            !self.thread.unanswered_tool_calls().is_empty() || !self.thread.interrupts().is_empty();
        if end == TurnEnd::Completed && waits {
            match self.asks(&turn.out, &news).await {
                Ok(frame) => {
                    let _ = self.said.send(frame).await;
                }
                Err(reason) => end = TurnEnd::Failed { reason },
            }
        }
        end
    }

    async fn run_one(
        &mut self,
        turn: &str,
        message: Option<Message>,
        resume: Vec<ResumeEntry>,
        heard: oneshot::Sender<Result<(), Undelivered>>,
    ) -> (TurnEnd, News) {
        let mut news = News {
            turn: turn.to_owned(),
            known: self
                .thread
                .messages()
                .iter()
                .map(|m| m.id().clone())
                .collect(),
            ids: Vec::new(),
        };
        news.known.extend(message.iter().map(|m| m.id().clone()));
        self.thread.set_next_run_id(turn);
        let over = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::clone(&over);
        self.thread.on_event(move |event| {
            if matches!(event, Event::RunFinished(_)) {
                finished.notify_one();
            }
        });
        *self.heard.lock().unwrap() = Some(heard);
        let run = match (message, resume.is_empty()) {
            (Some(message), true) => self.thread.send_message(message),
            (None, true) => self.thread.run(),
            (message, false) => (message.map_or(Ok(()), |m| self.thread.push_message(m)))
                .and_then(|()| self.thread.resume_many(resume)),
        };
        let mut run = match run {
            Ok(run) => run,
            Err(e) => {
                if let Some(heard) = self.heard.lock().unwrap().take() {
                    let _ = heard.send(Err(Undelivered::NotSent(e.to_string())));
                }
                let reason = e.to_string();
                return (TurnEnd::Failed { reason }, news);
            }
        };
        *self.abort.lock().unwrap() = Some(run.abort_handle());
        let (mut end, mut late, mut reported) = (None, None, false);
        loop {
            let update = tokio::select! {
                update = run.next() => update,
                () = over.notified() => {
                    late = Some(Instant::now() + LATE);
                    continue;
                }
                // It keeps the end that it reported.
                () = tokio::time::sleep_until(late.unwrap_or_else(Instant::now)),
                    if late.is_some() => {
                    late = None;
                    run.abort();
                    continue;
                }
            };
            let mut frames = Vec::new();
            match update {
                None => break,
                Some(Update::Message(update)) => match update.change {
                    MessageChangeKind::Content { delta } if news.is_new(&update.message) => {
                        let id = news.id(&update.id);
                        frames.push(Frame::Delta { id, text: delta });
                    }
                    MessageChangeKind::Ended | MessageChangeKind::ToolResult { .. } => {
                        frames.extend(news.of(&update.message, run.thread().messages()));
                    }
                    _ => {}
                },
                Some(Update::Error(Error::Run { .. })) => reported = true,
                Some(Update::Done(done)) => {
                    end = Some(done);
                    break;
                }
                Some(_) => {}
            }
            for frame in frames {
                let _ = self.said.send(frame).await;
            }
        }
        // Some agents only show how the conversation stands at the end.
        let messages = run.thread().messages();
        let rest: Vec<_> = messages
            .iter()
            .filter_map(|m| news.of(m, messages))
            .collect();
        drop(run);
        for frame in rest {
            let _ = self.said.send(frame).await;
        }
        (judge(end, reported), news)
    }
}

/// What the end of an answer says about the turn.
fn judge(end: Option<RunEnd>, reported: bool) -> TurnEnd {
    let unknown = |reason: &str| TurnEnd::Unknown {
        reason: reason.into(),
    };
    match end {
        Some(RunEnd::Success { .. }) => TurnEnd::Completed,
        Some(RunEnd::Failed { message, .. }) if reported => TurnEnd::Failed {
            reason: format!("the agent says that it failed: {}", short(&message, 1000)),
        },
        Some(RunEnd::Failed { message, .. }) => TurnEnd::Unknown {
            reason: format!(
                "the answer broke off, so nobody knows how it ended; it was not sent again: {}",
                short(&message, 1000)
            ),
        },
        // What it waits for is asked next.
        Some(RunEnd::Interrupted { .. } | RunEnd::SuccessWithPendingToolCalls { .. }) => {
            TurnEnd::Completed
        }
        Some(RunEnd::Cancelled) => TurnEnd::Interrupted,
        Some(RunEnd::Aborted) => unknown(
            "Sei stopped listening. There is no way to tell whether the agent stopped as well",
        ),
        None => {
            unknown("the answer broke off, so nobody knows how it ended; it was not sent again")
        }
    }
}

/// What of the conversation this turn has not shown yet.
struct News {
    turn: String,
    known: HashSet<MessageId>,
    /// Those of this turn, which the history numbers.
    ids: Vec<MessageId>,
}

impl News {
    fn is_new(&self, message: &Message) -> bool {
        matches!(message, Message::Assistant(_)) && !self.known.contains(message.id())
    }

    fn id(&mut self, id: &MessageId) -> String {
        let at = self.ids.iter().position(|known| known == id);
        let at = at.unwrap_or_else(|| {
            self.ids.push(id.clone());
            self.ids.len() - 1
        });
        format!("{}-{at}", self.turn)
    }

    /// Each is shown once. What only the agent claims that somebody else said never is.
    fn of(&mut self, message: &Message, all: &[Message]) -> Option<Frame> {
        if self.known.contains(message.id()) {
            return None;
        }
        let frame = match message {
            Message::Assistant(said) => Frame::Said {
                id: self.id(&said.id),
                text: said.content.clone().filter(|text| !text.is_empty())?,
            },
            Message::Tool(result) => {
                let calls = all.iter().filter_map(|message| match message {
                    Message::Assistant(message) => message.tool_calls.as_ref(),
                    _ => None,
                });
                let call = calls
                    .flatten()
                    .find(|call| call.id == result.tool_call_id)?;
                let given = &call.function.arguments;
                let input = match given.len() <= MAX_INPUT {
                    true => serde_json::from_str(given).unwrap_or_else(|_| json!(given)),
                    false => json!(short(given, MAX_INPUT)),
                };
                Frame::Used {
                    id: self.id(&result.id),
                    name: match call.function.name.strip_prefix("sei.") {
                        Some(name) => format!("agent.{}", short(name, 200)),
                        None => short(&call.function.name, 200).into(),
                    },
                    input,
                    output: match &result.error {
                        Some(why) => format!("{}\n{why}", result.content.to_text()),
                        None => result.content.to_text(),
                    },
                    failed: result.error.is_some(),
                }
            }
            _ => return None,
        };
        self.known.insert(message.id().clone());
        Some(frame)
    }
}
