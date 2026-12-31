//! An engine that speaks the Agent Client Protocol, version 1. Such an engine runs its own tools
//! with the full rights of its process and asks only when it wants to, so answering its requests
//! does not confine it. [`arguments`] refuses to start one outside a sandbox. OpenCode is the one
//! that is known to work in there, with a model that it asks through Sei.
use super::{
    Approvals, Boxed, NotSent, TurnEnd, TurnOutcome, TurnSpec, Undelivered,
    capture::{Capture, Done},
    installer::numbers,
    lines, translate, unavailable,
};
use crate::policy::Access;
use agent_client_protocol::{
    Agent, Client, Lines, is_connection_terminated, is_incoming_transport_closed,
    schema::ProtocolVersion,
    v1::{ConnectionTo, Responder, schema::*},
};
use futures_util::{sink, stream};
use sei_types::{policy::ModelApi, store::Opened};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::Child,
    sync::{mpsc, oneshot},
};

/// Why no other engine of this kind runs yet.
pub const UNCONTAINED: &str = "it runs its own tools without asking Sei, and it is not known to \
     work in a sandbox, so it is not started";
/// The oldest OpenCode whose frames were checked.
const MINIMUM: &str = "1.19.6";
/// Longest an engine may take to answer something that needs no model.
const ANSWER: Duration = Duration::from_secs(60);

/// How OpenCode is started, if it may be. It has a server of its own for its parts to talk to.
pub fn arguments(spec: &TurnSpec) -> io::Result<super::Program> {
    // The unit tests' stand-in runs no tool. No build that can be installed has this line.
    #[cfg(all(test, unix))]
    if spec.program == tests::fixture() {
        return Ok(Default::default());
    }
    let (true, Some(model), Some(name)) = (spec.isolated(), spec.model_proxy(), &spec.model) else {
        return Err(io::Error::other(
            "this harness runs its own tools without asking Sei, so it is started only in a sandbox",
        ));
    };
    let port = crate::sandbox::own_port()?.to_string();
    if let Some(launch) = &spec.launch {
        let api = match model.api {
            ModelApi::Messages => "messages",
            ModelApi::Responses => "responses",
        };
        let blanks = [
            ("{model}", name.as_str()),
            ("{url}", &model.url),
            ("{key}", model.token),
            ("{api}", api),
            ("{port}", &port),
        ];
        let fill = |text: &String| filled(text, &blanks);
        let env = launch.env.iter().map(|(n, v)| (n.into(), fill(v).into()));
        return Ok((launch.args.iter().map(fill).collect(), env.collect()));
    }
    let name = model_name(spec);
    let args = ["acp", "--hostname", "127.0.0.1", "--port", &port];
    let (provider, path) = provider(model.api);
    let options = json!({ "baseURL": format!("{}{path}", model.url), "apiKey": model.token });
    let known = json!({ spec.model.as_deref().unwrap_or_default(): {} });
    // Nothing is left to ask for in there, and nothing but the model can be reached.
    let config = json!({
        "provider": { provider: { "options": options, "models": known } },
        "enabled_providers": [provider],
        "model": name,
        "small_model": name,
        "agent": { "title": { "disable": true } },
        "permission": "allow",
        "share": "disabled",
        "autoupdate": false,
    });
    let env = [
        ("OPENCODE_CONFIG_CONTENT", config.to_string()),
        ("OPENCODE_DISABLE_MODELS_FETCH", "1".into()),
        // Other programs of this machine can reach its port.
        ("OPENCODE_SERVER_PASSWORD", uuid::Uuid::new_v4().to_string()),
    ];
    let env = env.map(|(name, value)| (name.into(), value.into()));
    Ok((args.map(String::from).into(), env.into()))
}

/// `text` with each blank filled in, once: what is filled in is not looked at again.
fn filled(mut text: &str, blanks: &[(&str, &str)]) -> String {
    let mut done = String::new();
    while let Some(at) = text.find('{') {
        done.push_str(&text[..at]);
        text = &text[at..];
        let blank = blanks.iter().find(|(blank, _)| text.starts_with(blank));
        let (from, to) = blank.copied().unwrap_or(("{", "{"));
        done.push_str(to);
        text = &text[from.len()..];
    }
    done + text
}

/// OpenCode's name for a provider that speaks this, and what its addresses begin with.
fn provider(api: ModelApi) -> (&'static str, &'static str) {
    match api {
        ModelApi::Messages => ("anthropic", "/v1"),
        ModelApi::Responses => ("openai", ""),
    }
}

/// The turn's model as OpenCode names it, when Sei decides which one that is.
fn model_name(spec: &TurnSpec) -> Option<String> {
    if spec.engine != super::Engine::OpenCode {
        return None;
    }
    let (provider, _) = provider(spec.model_proxy()?.api);
    Some(format!("{provider}/{}", spec.model.as_ref()?))
}

/// OpenCode takes another model without a word when it does not take the one it was told.
fn uses(wanted: &str, options: &impl serde::Serialize) -> Result<(), (NotSent, io::Error)> {
    let options = json!(options);
    let mut options = options.as_array().into_iter().flatten();
    let chosen = options.find(|option| option["id"] == "model");
    match chosen.map(|option| &option["currentValue"]) {
        Some(chosen) if chosen == wanted => Ok(()),
        _ => Err(unavailable(format!(
            "OpenCode does not take the model {wanted}"
        ))),
    }
}

/// What the engine sends, in the order it was sent.
pub enum Event {
    Update(SessionNotification),
    Ask(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    ),
    /// The answer to the prompt of `turn`.
    Ended {
        turn: String,
        result: Result<PromptResponse, agent_client_protocol::Error>,
    },
}

/// The reply being streamed. The protocol sends no final text, so the chunks are all there is.
struct Reply {
    block: String,
    message: Option<MessageId>,
    text: String,
}

pub struct Session {
    engine: ConnectionTo<Agent>,
    events: mpsc::UnboundedReceiver<Event>,
    /// Kept by the connection's task for its handlers; here only to name each prompt's answer.
    sender: mpsc::WeakUnboundedSender<Event>,
    id: SessionId,
    cwd: PathBuf,
    approvals: Arc<Approvals>,
    /// Whether all it asks for may be done, because nothing leaves its sandbox.
    contained: bool,
    /// Whether it is only tried out, and gets nothing of what it asks for.
    refuses: bool,
    /// Whether it takes images.
    sees: bool,
    /// What this engine can and cannot do, until the history says it.
    abilities: Option<String>,
    turn: Option<String>,
    reply: Option<Reply>,
    replies: u64,
    /// This turn's calls without a result.
    tools: HashMap<ToolCallId, ToolCall>,
    /// Calls that are over. A request about one of them is late and gets nothing.
    over: HashSet<ToolCallId>,
    /// The cost the engine last reported, for the whole session.
    cost: Option<Cost>,
    /// That cost when the turn began, in dollars, unless it is not known.
    before: Option<f64>,
    /// How often a model had been asked when the turn began.
    asked: u32,
    /// Dropped with this: the connection then closes, and the engine's stdin with it.
    _open: oneshot::Sender<()>,
    child: Option<Child>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            tokio::spawn(async move { child.wait().await });
        }
    }
}

/// Ask something the engine answers without a model.
async fn ask<T>(
    answer: impl Future<Output = Result<T, agent_client_protocol::Error>>,
) -> Result<T, (NotSent, io::Error)> {
    let answer = tokio::time::timeout(ANSWER, answer).await;
    answer
        .map_err(|_| unavailable("the engine did not answer in time"))?
        .map_err(|e| match ErrorCode::from(i32::from(e.code)) {
            ErrorCode::ResourceNotFound => (
                NotSent::NativeSessionGone,
                io::Error::other("the engine no longer has it"),
            ),
            ErrorCode::AuthRequired => {
                unavailable("the engine is not signed in; sign in with its own command")
            }
            _ => unavailable(refusal(&e)),
        })
}

/// The engine's words and nothing concluded from them, such as that a quota is used up.
fn refusal(e: &agent_client_protocol::Error) -> String {
    format!(
        "the engine refused (code {}): {}",
        i32::from(e.code),
        e.message
    )
}

impl Session {
    pub async fn open(
        mut child: Child,
        spec: &TurnSpec,
        approvals: Arc<Approvals>,
    ) -> Result<(Self, Opened), (NotSent, io::Error)> {
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(unavailable("engine stdio not piped"));
        };
        let through = spec.launch.as_ref().and_then(|l| l.through.as_ref());
        let (stdin, stdout): translate::Ends = match through {
            Some(through) => through.start(stdin, stdout).map_err(unavailable)?,
            None => (Box::new(stdin), Box::new(stdout)),
        };
        // Read so it never blocks; it can quote anything, so it is not shown.
        tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
        let input = sink::unfold(stdin, async |mut stdin, line: String| {
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            Ok::<_, io::Error>(stdin)
        });
        // Anything that is not a JSON record ends the connection: what came before and after it
        // could no longer be told apart. It ends as if closed, so what came before is kept.
        let output = stream::unfold(lines::Lines::new(stdout), async |mut lines| {
            let line = String::from_utf8(lines.next().await.ok()??).ok()?;
            serde_json::from_str::<serde::de::IgnoredAny>(&line).ok()?;
            Some((Ok(line), lines))
        });
        let (tx, mut events) = mpsc::unbounded_channel();
        let sender = tx.downgrade();
        let (updates, asks) = (tx.clone(), tx);
        let (open, closed) = oneshot::channel::<()>();
        let (connected, connection) = oneshot::channel();
        tokio::spawn(
            Client
                .v1()
                .on_receive_notification(
                    async move |update: SessionNotification, _| {
                        let _ = updates.send(Event::Update(update));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .on_receive_request(
                    async move |request: RequestPermissionRequest, responder, _| {
                        let _ = asks.send(Event::Ask(request, responder));
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(
                    Lines::new(Box::pin(input), Box::pin(output)),
                    async move |engine: ConnectionTo<Agent>| {
                        let _ = connected.send(engine.clone());
                        tokio::select! {
                            _ = closed => {}
                            () = engine.incoming_closed() => {}
                        }
                        Ok(())
                    },
                ),
        );
        let engine: ConnectionTo<Agent> = connection.await.map_err(unavailable)?;
        // No file system and no terminal of ours: the engine's sandbox is the only place it has.
        let hello = InitializeRequest::new(ProtocolVersion::V1)
            .client_info(Implementation::new("sei", env!("CARGO_PKG_VERSION")));
        let about = ask(engine.send_request(hello).block_task()).await?;
        if about.protocol_version != ProtocolVersion::V1 {
            return Err(unavailable("the engine does not speak version 1"));
        }
        let name = about.agent_info.as_ref();
        let wanted = model_name(spec);
        if wanted.is_some() {
            let version = name.map_or("of an unknown version", |i| i.version.as_str());
            if numbers(version) < numbers(MINIMUM) {
                return Err(unavailable(format!(
                    "OpenCode {version} is older than {MINIMUM}, the oldest version Sei works with"
                )));
            }
        }
        let can = &about.agent_capabilities;
        let told = &spec.instructions;
        let prompt = (told.as_ref())
            .filter(|_| can.session_capabilities.system_prompt.is_some())
            .map(|text| SystemPrompt::new(vec![text.as_str().into()]));
        let cwd = &spec.cwd;
        let resumes = can.session_capabilities.resume.is_some();
        let id = match &spec.resume_native_session_id {
            None => {
                let new = NewSessionRequest::new(cwd.clone()).system_prompt(prompt);
                let new = ask(engine.send_request(new).block_task()).await?;
                if let Some(wanted) = &wanted {
                    uses(wanted, &new.config_options)?;
                }
                new.session_id
            }
            Some(id) if resumes => {
                let old = ResumeSessionRequest::new(id.clone(), cwd.clone()).system_prompt(prompt);
                let old = ask(engine.send_request(old).block_task()).await?;
                if let Some(wanted) = &wanted {
                    uses(wanted, &old.config_options)?;
                }
                SessionId::new(id.clone())
            }
            // It plays the whole history back, which is not part of any turn here.
            Some(id) if can.load_session => {
                let old = LoadSessionRequest::new(id.clone(), cwd.clone()).system_prompt(prompt);
                let old = ask(engine.send_request(old).block_task()).await?;
                if let Some(wanted) = &wanted {
                    uses(wanted, &old.config_options)?;
                }
                SessionId::new(id.clone())
            }
            Some(_) => {
                let cannot = io::Error::other("this engine cannot continue an earlier session");
                return Err((NotSent::NativeSessionGone, cannot));
            }
        };
        // Handled in order, so all it played back is here by now.
        while events.try_recv().is_ok() {}
        let mut abilities = format!(
            "{} can take a prompt and cancel it{}. It cannot be steered during a turn; going back \
             uses Sei's own checkpoints; its quota is unknown, and so is its cost until it \
             reports one",
            name.map_or("the engine".into(), |i| format!("{} {}", i.name, i.version)),
            match resumes || can.load_session {
                true => ", and continue this session later",
                false => ", but not continue this session once it has left",
            },
        );
        if told.is_some() && can.session_capabilities.system_prompt.is_none() {
            abilities.push_str(". It takes no instructions, so AGENTS.local.md was not given");
        }
        let opened = Opened {
            model: spec.model.clone().filter(|_| wanted.is_some()),
            ..Opened::default()
        };
        let session = Self {
            engine,
            events,
            sender,
            id,
            cwd: cwd.clone(),
            approvals,
            contained: spec.launch.is_some(),
            refuses: spec.launch.as_ref().is_some_and(|launch| launch.refuse),
            sees: about.agent_capabilities.prompt_capabilities.image,
            abilities: Some(abilities),
            turn: None,
            reply: None,
            replies: 0,
            tools: HashMap::new(),
            over: HashSet::new(),
            cost: None,
            // What an earlier process spent on this session is not known here.
            before: spec.resume_native_session_id.is_none().then_some(0.0),
            asked: 0,
            _open: open,
            child: Some(child),
        };
        Ok((session, opened))
    }

    pub fn native_session_id(&self) -> &str {
        &self.id.0
    }

    /// The protocol confirms a prompt only by answering it, which is the end of its turn.
    pub async fn send(
        &mut self,
        prompt: &str,
        images: &[&super::Attached],
    ) -> Result<String, Undelivered> {
        let turn = uuid::Uuid::new_v4().to_string();
        let gone = || Undelivered::NotSent("the engine was gone before the prompt".into());
        let events = self.sender.upgrade().ok_or_else(gone)?;
        if !images.is_empty() && !self.sees {
            return Err(Undelivered::NotSent(
                "this harness takes no images, so nothing of the message was sent".into(),
            ));
        }
        let mut content: Vec<ContentBlock> = vec![prompt.into()];
        content.extend(images.iter().map(|image| {
            ContentBlock::Image(ImageContent::new(
                image.data.clone(),
                image.media_type.clone(),
            ))
        }));
        let prompt = PromptRequest::new(self.id.clone(), content);
        let asked = turn.clone();
        let answered = async move |result: Result<PromptResponse, _>| {
            // A lost connection says nothing about the turn. The channel then closes instead.
            let lost = |e: &_| is_connection_terminated(e) || is_incoming_transport_closed(e);
            if !result.as_ref().is_err_and(lost) {
                let _ = events.send(Event::Ended {
                    turn: asked,
                    result,
                });
            }
            Ok(())
        };
        self.asked = crate::proxy::asked();
        let sent = self.engine.send_request(prompt);
        if let Err(e) = sent.on_receiving_result(answered) {
            return Err(Undelivered::Unknown(refusal(&e)));
        }
        self.turn = Some(turn.clone());
        Ok(turn)
    }

    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    pub fn observe(
        &mut self,
        event: Event,
        capture: &mut Capture,
        outcome: Option<&mut TurnOutcome>,
    ) -> Option<TurnEnd> {
        capture.turn_id.clone_from(&self.turn);
        capture.rounds = crate::proxy::asked() - self.asked;
        if self.turn.is_some()
            && let Some(abilities) = self.abilities.take()
        {
            capture.progress(&abilities);
        }
        match event {
            Event::Ask(request, responder) => {
                if let Some(outcome) = outcome.filter(|_| self.refuses) {
                    outcome.refused = true;
                }
                let answer = RequestPermissionResponse::new(self.decide(request));
                let _ = responder.respond(answer);
            }
            Event::Update(update) if self.turn.is_some() && update.session_id == self.id => {
                self.update(update.update, capture, outcome);
            }
            Event::Update(_) => {}
            Event::Ended { turn, result } if self.turn.as_ref() == Some(&turn) => {
                let end = self.end(result, capture, outcome);
                self.turn = None;
                // What was cut off is recorded as partial when the turn closes.
                self.reply = None;
                self.over.extend(self.tools.drain().map(|(id, _)| id));
                return Some(end);
            }
            Event::Ended { .. } => {}
        }
        None
    }

    fn end(
        &mut self,
        result: Result<PromptResponse, agent_client_protocol::Error>,
        capture: &mut Capture,
        outcome: Option<&mut TurnOutcome>,
    ) -> TurnEnd {
        if let Some(cost) = &self.cost {
            let Cost {
                amount, currency, ..
            } = cost;
            let so_far = (currency == "USD").then_some(*amount);
            // Zero is also what an engine says that has no price for the model.
            let turn = so_far.zip(self.before).map(|(now, before)| now - before);
            capture.usage.cost_microusd = turn
                .filter(|usd| *usd > 0.0)
                .map(|usd| (usd * 1e6).round() as u64);
            self.before = so_far;
            capture.progress(&format!(
                "the engine reports a cost of {amount} {currency} for its session so far"
            ));
        }
        let failed = |reason: &str| TurnEnd::Failed {
            reason: reason.into(),
        };
        match result {
            Ok(response) => match response.stop_reason {
                StopReason::EndTurn => {
                    self.finish_reply(capture, outcome);
                    TurnEnd::Completed
                }
                StopReason::Cancelled => TurnEnd::Interrupted,
                StopReason::MaxTokens => {
                    capture.cause = Some(sei_types::store::Cause::OutputCut);
                    failed("the answer was cut off at the model's output limit")
                }
                StopReason::MaxTurnRequests => {
                    failed("the engine stopped at its own limit of model requests")
                }
                StopReason::Refusal => failed("the model refused to go on"),
                _ => failed("the engine stopped for a reason Sei does not know"),
            },
            // The protocol wants `cancelled` here, but an error ends the turn just as well.
            Err(_) if !self.approvals.running() => TurnEnd::Interrupted,
            Err(e) => failed(&capture.redactor.all(&refusal(&e)).text),
        }
    }

    /// Record the reply so far as one finished message.
    fn finish_reply(&mut self, capture: &mut Capture, outcome: Option<&mut TurnOutcome>) {
        if let Some(reply) = self.reply.take() {
            capture.message(&reply.block, &reply.text, outcome);
        }
    }

    fn update(
        &mut self,
        update: SessionUpdate,
        capture: &mut Capture,
        mut outcome: Option<&mut TurnOutcome>,
    ) {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                let other =
                    |reply: &Reply| chunk.message_id.is_some() && chunk.message_id != reply.message;
                if self.reply.as_ref().is_some_and(other) {
                    self.finish_reply(capture, outcome);
                }
                let ContentBlock::Text(text) = chunk.content else {
                    capture.progress("a part of the reply is not text and was not kept");
                    return;
                };
                let reply = self.reply.get_or_insert_with(|| {
                    self.replies += 1;
                    let turn = self.turn.as_deref().unwrap_or_default();
                    Reply {
                        block: format!("{turn}:{}", self.replies),
                        message: chunk.message_id,
                        text: String::new(),
                    }
                });
                capture.delta(&reply.block, &text.text);
                reply.text.push_str(&text.text);
            }
            SessionUpdate::ToolCall(call) => {
                self.finish_reply(capture, outcome.as_deref_mut());
                self.tool(call, capture, outcome);
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let id = update.tool_call_id;
                if !self.tools.contains_key(&id) && self.over.contains(&id) {
                    return;
                }
                let known = self.tools.remove(&id);
                let mut call = known.unwrap_or_else(|| ToolCall::new(id, "an unnamed tool"));
                call.update(update.fields);
                self.tool(call, capture, outcome);
            }
            SessionUpdate::UsageUpdate(usage) => {
                capture.usage.context_tokens = Some(usage.used);
                capture.usage.context_window = Some(usage.size);
                self.cost = usage.cost.or(self.cost.take());
            }
            SessionUpdate::CompactionUpdate(update)
                if update.status == CompactionStatus::Completed =>
            {
                capture.compacted("acp_compaction");
            }
            _ => {}
        }
    }

    /// A call as far as it is known. It is recorded once it has a result.
    fn tool(&mut self, call: ToolCall, capture: &mut Capture, outcome: Option<&mut TurnOutcome>) {
        let id = call.tool_call_id.clone();
        let name = call.name.as_deref().unwrap_or(&call.title).to_owned();
        let input = call.raw_input.clone();
        let input = input.unwrap_or_else(|| json!({ "title": call.title }));
        capture.tool(&id.0, &name, &input);
        if !matches!(
            call.status,
            ToolCallStatus::Completed | ToolCallStatus::Failed
        ) {
            self.tools.insert(id, call);
            return;
        }
        let done = call.status == ToolCallStatus::Completed;
        capture.tool_done(
            &id.0,
            &Done {
                output: &output(&call),
                failed: !done,
                exit_code: None,
            },
        );
        if let Some(outcome) = outcome {
            outcome.observed_tools.push(name);
            if done && access(call.kind) == Some(Access::Write) {
                let paths = paths(&call).into_iter();
                let paths = paths.map(|path| path.display().to_string());
                outcome.changed_files.extend(paths);
            }
        }
        self.over.insert(id);
    }

    /// Allow one call, once, when every place it names is granted. Nothing is ever allowed for
    /// later, and once a cancel is under way every request is answered as cancelled, so that
    /// neither side waits for the other.
    fn decide(&self, request: RequestPermissionRequest) -> RequestPermissionOutcome {
        let id = request.tool_call.tool_call_id;
        let known = self.tools.get(&id).cloned();
        let late = known.is_none() && self.over.contains(&id);
        if !self.approvals.running() || late {
            return RequestPermissionOutcome::Cancelled;
        }
        let mut call = known.unwrap_or_else(|| ToolCall::new(id, "an unnamed tool"));
        call.update(request.tool_call.fields);
        let option = |kind| {
            let option = request.options.iter().find(|o| o.kind == kind)?;
            let chosen = SelectedPermissionOutcome::new(option.option_id.clone());
            Some(RequestPermissionOutcome::Selected(chosen))
        };
        let what = || match call.raw_input.as_ref().and_then(|i| i["command"].as_str()) {
            Some(command) => format!("run `{command}` in {}", self.cwd.display()),
            None => format!("use {}", call.title),
        };
        let once =
            option(PermissionOptionKind::AllowOnce).filter(|_| request.session_id == self.id);
        if self.refuses {
            return option(PermissionOptionKind::RejectOnce)
                .unwrap_or(RequestPermissionOutcome::Cancelled);
        }
        if self.contained {
            return once.unwrap_or(RequestPermissionOutcome::Cancelled);
        }
        let paths = paths(&call);
        // `..` would name another place than the grant's prefix suggests.
        let plain = |path: &&Path| !path.components().any(|part| part == Component::ParentDir);
        if let (Some(once), Some(access)) = (once, access(call.kind))
            && !paths.is_empty()
            && paths.iter().all(plain)
        {
            let granted =
                |path: &&Path| self.approvals.ask(Some((path, access)), false, None, what);
            if paths.iter().all(granted) {
                return once;
            }
        } else {
            self.approvals.ask(None, false, None, what);
        }
        option(PermissionOptionKind::RejectOnce).unwrap_or(RequestPermissionOutcome::Cancelled)
    }

    pub fn interrupt(&self) -> Boxed<()> {
        let cancel = CancelNotification::new(self.id.clone());
        let _ = self.engine.send_notification(cancel);
        Box::pin(std::future::ready(()))
    }
}

/// What a kind of call does to the places it names; `None` when that does not describe it.
fn access(kind: ToolKind) -> Option<Access> {
    match kind {
        ToolKind::Read | ToolKind::Search => Some(Access::Read),
        ToolKind::Edit | ToolKind::Delete | ToolKind::Move => Some(Access::Write),
        _ => None,
    }
}

/// Every place the engine says the call touches.
fn paths(call: &ToolCall) -> Vec<&Path> {
    let diffs = call.content.iter().filter_map(|part| match part {
        ToolCallContent::Diff(diff) => Some(diff.path.as_path()),
        _ => None,
    });
    let mut paths: Vec<_> = diffs.collect();
    paths.extend(call.locations.iter().map(|at| at.path.as_path()));
    paths.sort_unstable();
    paths.dedup();
    paths
}

fn output(call: &ToolCall) -> String {
    let parts = call.content.iter().filter_map(|part| match part {
        ToolCallContent::Content(Content {
            content: ContentBlock::Text(text),
            ..
        }) => Some(text.text.as_str()),
        _ => None,
    });
    let text = parts.collect::<Vec<_>>().join("\n");
    match (&call.raw_output, text.is_empty()) {
        (Some(Value::String(raw)), true) => raw.clone(),
        (Some(raw), true) => raw.to_string(),
        _ => text,
    }
}

// No engine runs on Windows itself yet.
#[cfg(all(test, unix))]
mod tests;
