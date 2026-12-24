//! AG-UI, a protocol that any client may speak with a Space: what a request asks for, and how a
//! turn is told in its events. Nothing here opens a connection or decides what a caller may do.
mod shape;

use crate::interaction::{
    Act, Asked, Draws, EXTENSION, End, Interaction, Operation, Part, Request, Said, Say, Shown,
    Teller, invalid, speaks,
};
use ag_ui::{
    AssistantMessage, Event, InputContent, InputContentSource, Message, RunAgentInput,
    SseFormatter, ToolCall, ToolMessage, UserContent,
};
use sei_link::{follow::Seen, rpc::Told};
use sei_types::{error::SeiError, store::ClientCall};
use sei_worker::harness::{ASKS, PANEL};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::LazyLock,
};

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("agui/schema-1.0.json")).expect("the published schema")
});

/// A request, read. What was left out of it is in `warnings`.
fn read(ours: &str, body: &[u8], warnings: &mut Vec<String>) -> Result<RunAgentInput, SeiError> {
    let value = serde_json::from_slice(body).map_err(|e| invalid(format!("not JSON: {e}")))?;
    let value = shape::fit(&SCHEMA, "RunAgentInput", value, warnings).map_err(invalid)?;
    let input: RunAgentInput = serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
    if let Some(theirs) = &input.protocol_version {
        speaks(ours, theirs, "AG-UI", warnings)?;
    }
    Ok(input)
}

const A2UI: &str = "a2ui";

/// What is done in a panel, instead of something that is asked for.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Acted {
    instance_id: String,
    revision: i64,
    draft: Option<Drafted>,
    message: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Drafted {
    id: String,
    revision: i64,
}

/// What a client says about panels.
#[derive(Default)]
struct OfPanels {
    draws: Option<Draws>,
    models: Option<Value>,
    act: Option<Act>,
}

/// Take out what is about panels.
fn panels(
    input: &RunAgentInput,
    given: &mut Value,
    warnings: &mut Vec<String>,
) -> Result<OfPanels, SeiError> {
    let of = given.as_object_mut().and_then(|given| given.remove(A2UI));
    let Some(mut of) = of else {
        return Ok(OfPanels::default());
    };
    let at = |e: &dyn std::fmt::Display| invalid(format!("forwardedProps.sei.a2ui: {e}"));
    let mut part = |name: &str| of.as_object_mut().and_then(|of| of.remove(name));
    let draws = part("a2uiRendererCapabilities").map(|capabilities| Draws {
        interface: A2UI,
        capabilities,
    });
    let models = part("a2uiRendererDataModel");
    if models.as_ref().is_some_and(|models| !models.is_object()) {
        return Err(at(&"a2uiRendererDataModel is an object"));
    }
    if of.as_object().is_some_and(serde_json::Map::is_empty) {
        // Only what the client has, next to something else.
        if given
            .as_object()
            .is_some_and(|given| given.len() == 1 && given.contains_key("version"))
        {
            *given = Value::Null;
        }
        return Ok(OfPanels {
            draws,
            models,
            act: None,
        });
    }
    let acted: Acted = serde_json::from_value(of).map_err(|e| at(&e))?;
    let version = given["version"].as_str().unwrap_or_default();
    speaks(EXTENSION, version, "the Sei extension", warnings)?;
    if given.as_object().is_some_and(|given| given.len() != 1) || !news(input).is_empty() {
        return Err(at(&"what is done in a panel goes alone"));
    }
    *given = Value::Null;
    let act = Act {
        interface: A2UI,
        panel: acted.instance_id,
        revision: acted.revision,
        draft: acted.draft.map(|draft| (draft.id, draft.revision)),
        message: acted.message,
    };
    Ok(OfPanels {
        draws,
        models,
        act: Some(act),
    })
}

/// Take out whether nothing may be changed with the tools that go with this message.
fn only_reads(given: &mut Value) -> bool {
    let of = given
        .as_object_mut()
        .and_then(|given| given.remove("tools"));
    let Some(of) = of else {
        return false;
    };
    if given
        .as_object()
        .is_some_and(|given| given.keys().all(|key| key == "version"))
    {
        *given = Value::Null;
    }
    of["readOnly"] == true
}

/// The operation in a request, or nothing if it is part of a conversation.
fn operation(
    input: &RunAgentInput,
    given: &Value,
    warnings: &mut Vec<String>,
) -> Result<Option<Operation>, SeiError> {
    let system = input.thread_id.as_str().starts_with("system:");
    if given.is_null() {
        return match system {
            true => Err(invalid(
                "a system thread needs an operation in forwardedProps.sei",
            )),
            false => Ok(None),
        };
    }
    let asked = Operation::read(given.clone(), warnings)
        .map_err(|e| invalid(format!("forwardedProps.sei: {}", e.message)))?;
    if !system || !input.messages.is_empty() {
        return Err(invalid(
            "an operation goes in a system thread, without messages",
        ));
    }
    Ok(Some(asked))
}

/// What the user says anew, and what the application says of it.
fn say(
    input: &RunAgentInput,
    read_only: bool,
    warnings: &mut Vec<String>,
) -> Result<Say, SeiError> {
    let news = news(input);
    let answers = answers(input);
    if news.is_empty() && answers.is_empty() {
        return Err(invalid(
            "the last message must be one of the user, or answer what the agent asked for",
        ));
    }
    let offers = (!input.tools.is_empty()).then(|| offers(input, read_only, warnings));
    let part = |part: &InputContent| match part {
        InputContent::Text(part) => Part::Text(part.text.clone()),
        InputContent::Image(media) | InputContent::Document(media) => match &media.source {
            InputContentSource::Data { value, mime_type } => Part::File {
                kind: mime_type.clone(),
                data: value.clone(),
            },
            _ => Part::Other,
        },
        _ => Part::Other,
    };
    let said = |said: &ag_ui::UserMessage| Said {
        id: said.id.as_str().to_owned(),
        parts: match &said.content {
            UserContent::Text(text) => vec![Part::Text(text.clone())],
            UserContent::Parts(parts) => parts.iter().map(part).collect(),
        },
    };
    Ok(Say {
        news: news.into_iter().map(said).collect(),
        answers,
        offers,
        context: (input.context.iter())
            .map(|context| (context.description.clone(), context.value.clone()))
            .collect(),
    })
}

/// The tools of the application, in the words of the daemon. What a standard client cannot say about
/// one stands in `metadata.sei`.
fn offers(input: &RunAgentInput, read_only: bool, warnings: &mut Vec<String>) -> Value {
    const MORE: [&str; 5] = ["version", "account", "target", "group", "effect"];
    let tool = |tool: &ag_ui::Tool| {
        let mut one = json!({ "name": tool.name, "description": tool.description,
            "parameters": tool.parameters });
        let more = tool.metadata.as_ref().and_then(|m| m.get("sei"));
        for (key, value) in more.and_then(Value::as_object).into_iter().flatten() {
            match MORE.contains(&key.as_str()) {
                true => one[key] = value.clone(),
                false => warnings.push(format!("{key} of the tool {} is not known", tool.name)),
            }
        }
        one
    };
    let tools: Vec<_> = input.tools.iter().map(tool).collect();
    json!({ "tools": tools, "read_only": read_only })
}

/// What came back since the agent spoke last, for what Sei told this client to do. The results of
/// other tools are history.
fn answers(input: &RunAgentInput) -> Vec<Value> {
    let ours = |id: &str| id.parse::<sei_types::id::EffectId>().is_ok();
    let mut all: Vec<_> = (input.messages.iter().rev())
        .take_while(|message| !matches!(message, Message::Assistant(_)))
        .filter_map(|message| match message {
            Message::Tool(result) if ours(result.tool_call_id.as_str()) => Some(json!({
                "call_id": result.tool_call_id, "content": result.content, "error": result.error,
                "status": if result.error.is_some() { "failed" } else { "done" } })),
            _ => None,
        })
        .collect();
    all.reverse();
    all.extend(input.resume.iter().flatten().map(|one| {
        json!({ "call_id": one.interrupt_id, "content": one.payload, "status": match one.status {
            ag_ui::ResumeStatus::Resolved => "done",
            _ => "refused",
        } })
    }));
    all
}

/// A version of the protocol, as this Space speaks it.
pub(crate) struct AgUi(pub &'static str);

impl Interaction for AgUi {
    fn read(&self, body: &[u8]) -> Result<(Request, Box<dyn Teller>), SeiError> {
        let mut warnings = Vec::new();
        let input = read(self.0, body, &mut warnings)?;
        let mut given = input.forwarded_props["sei"].clone();
        let read_only = only_reads(&mut given);
        let OfPanels { draws, models, act } = panels(&input, &mut given, &mut warnings)?;
        let asked = match act {
            Some(act) => Asked::Act(act),
            None => match operation(&input, &given, &mut warnings)? {
                Some(asked) => Asked::Do(asked),
                None => Asked::Say(say(&input, read_only, &mut warnings)?),
            },
        };
        let thread = input.thread_id.as_str().to_owned();
        let teller = Telling {
            version: self.0,
            run: input.run_id.as_str().to_owned(),
            thread: thread.clone(),
            talk: Talk::new(input.messages),
        };
        let request = Request {
            thread,
            asked,
            draws,
            models,
            warnings,
        };
        Ok((request, Box::new(teller)))
    }

    fn carries(&self, interface: &str, version: &str) -> bool {
        // Both sides of `forwardedProps.sei.a2ui` and of the activity are settled for these.
        let settled = self.0.starts_with("1.") && version.starts_with("1.");
        // In tests, another way to describe panels takes the place of the one that there is.
        let tested = cfg!(debug_assertions) && self.0 == "1.1" && version == "2.0";
        interface == A2UI && (settled || tested)
    }
}

/// How one run is told.
struct Telling {
    version: &'static str,
    thread: String,
    run: String,
    talk: Talk,
}

fn written(events: impl IntoIterator<Item = Event>) -> String {
    let one = |event| (SseFormatter::new().encode_to_string(&event)).expect("an event is JSON");
    events.into_iter().map(one).collect()
}

impl Teller for Telling {
    fn start(&mut self, warnings: Vec<String>) -> String {
        let mut started = ag_ui::RunStartedEvent {
            thread_id: self.thread.as_str().into(),
            run_id: self.run.as_str().into(),
            ..Default::default()
        };
        started.protocol_version = Some(self.version.into());
        let warned =
            (!warnings.is_empty()).then(|| Event::custom("dev.sei.warnings", json!(warnings)));
        written(std::iter::once(Event::RunStarted(started)).chain(warned))
    }

    fn notice(&mut self, told: Told, resource: Option<usize>) -> String {
        let mut value = json!({ "data": told.data });
        if let Some(cursor) = told.cursor {
            value["cursor"] = json!(cursor);
        }
        if let Some(resource) = resource {
            value["resource"] = json!(resource);
        }
        written([Event::custom(format!("dev.sei.{}", told.topic), value)])
    }

    fn panel(&mut self, shown: Shown) -> String {
        let (interface, drawn) = shown.drawn.unzip();
        let mut content = json!({ "sei": { "instanceId": shown.id, "revision": shown.revision,
            "interface": interface, "source": shown.source, "summary": shown.summary } });
        for (key, value) in [("draft", shown.draft), ("wants", shown.wants)] {
            if let Some(value) = value {
                content["sei"][key] = value;
            }
        }
        let kind = match drawn {
            Some(drawn) => {
                content["a2ui_operations"] = json!(drawn.operations);
                "a2ui-surface"
            }
            None => "sei-summary",
        };
        let content = content.as_object().expect("an object").clone();
        let id = content["sei"]["instanceId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        written([Event::activity_snapshot(id, kind, content)])
    }

    fn within_panel(&mut self, panel: &str, message: Value) -> String {
        let add = json!([{ "op": "add", "path": "/a2ui_operations/-", "value": message }]);
        let add: Vec<ag_ui::PatchOperation> = serde_json::from_value(add).expect("a patch");
        written([Event::activity_delta(panel, "a2ui-surface", add)])
    }

    fn calls(&mut self, calls: &[ClientCall]) -> String {
        written(calls.iter().flat_map(|call| {
            let id = call.id.to_string();
            [
                Event::tool_call_start(id.clone(), call.name.clone()),
                Event::tool_call_args(id.clone(), call.input.to_string()),
                Event::tool_call_end(id),
            ]
        }))
    }

    fn answers(&mut self, input: &str) {
        self.talk.from = Some(input.to_owned());
    }

    fn all(&mut self, input: Option<String>) {
        self.talk.all = Some(input.is_none());
        self.talk.from = input;
    }

    fn seen(&mut self, seen: Seen) -> String {
        written(self.talk.take(seen))
    }

    fn panels(&mut self) -> Vec<String> {
        std::mem::take(&mut self.talk.panels)
    }

    fn reached(&mut self, cursor: &str) -> String {
        match (self.talk.all, &self.talk.from) {
            (Some(false), Some(input)) => {
                let at = json!({ "cursor": cursor, "input": input });
                written([Event::custom("dev.sei.reached", at)])
            }
            _ => String::new(),
        }
    }

    fn again(&mut self) {
        self.talk.again();
    }

    fn end(&mut self, end: End) -> String {
        let (outcome, result) = match end {
            End::Done(result) => (ag_ui::RunOutcome::Success, result),
            End::Waits(calls, questions, result) if questions.is_empty() => (
                ag_ui::RunOutcome::success_with_pending_tool_calls(calls),
                result,
            ),
            End::Waits(_, questions, result) => {
                let interrupts = questions.into_iter().filter_map(question).collect();
                (ag_ui::RunOutcome::Interrupt { interrupts }, result)
            }
            End::Cancelled => (ag_ui::RunOutcome::Cancelled, None),
            End::Failed(e) => {
                let mut event = ag_ui::RunErrorEvent::default();
                event.message.clone_from(&e.message);
                event.code = json!(e.code).as_str().map(str::to_owned);
                return written(self.talk.end().into_iter().chain([Event::RunError(event)]));
            }
        };
        let event = ag_ui::RunFinishedEvent {
            thread_id: self.thread.as_str().into(),
            run_id: self.run.as_str().into(),
            result,
            outcome: Some(outcome),
            ..Default::default()
        };
        written(
            self.talk
                .end()
                .into_iter()
                .chain([Event::RunFinished(event)]),
        )
    }
}

/// A question of the agent, by the ID that answers it here.
fn question(call: ClientCall) -> Option<ag_ui::Interrupt> {
    let mut asks = call.about;
    asks["id"] = json!(call.id);
    // The call that it is about has another name here, or is not known.
    asks.as_object_mut()?.remove("toolCallId");
    serde_json::from_value(asks).ok()
}

/// The new messages of the user, the oldest first: those after all that was answered.
fn news(input: &RunAgentInput) -> Vec<&ag_ui::UserMessage> {
    let mut found: Vec<_> = (input.messages.iter().rev())
        .map_while(|message| match message {
            Message::User(said) => Some(Some(said)),
            Message::Assistant(_) => None,
            _ => Some(None),
        })
        .flatten()
        .collect();
    found.reverse();
    found
}

/// A block of text that a client is being shown.
#[derive(Default)]
struct Open {
    shown: String,
    /// The harness wrote it anew, so what is shown is wrong until all of it comes.
    stray: bool,
}

/// How much of the past is given to a client that sees all of a Session, in bytes of text. All of
/// it is in the history.
const HISTORY: usize = 4 * 1024 * 1024;

fn weight(message: &Message) -> usize {
    match message {
        Message::Assistant(said) => {
            let calls = said.tool_calls.iter().flatten();
            let calls: usize = calls.map(|call| call.function.arguments.len()).sum();
            said.content.as_ref().map_or(0, String::len) + calls
        }
        Message::Tool(result) => result.content.to_text().len(),
        Message::User(said) => match &said.content {
            UserContent::Text(text) => text.len(),
            UserContent::Parts(_) => 0,
        },
        _ => 0,
    }
}

/// Tells one turn in standard events, from what a follower of its Session gets.
struct Talk {
    /// The input that the turn answers. What comes of another one is not told.
    from: Option<String>,
    mine: bool,
    /// Everything is told, whichever input it answers. True while what is told is still the past,
    /// which comes at once.
    all: Option<bool>,
    /// About how much text `known` has, if everything is told. The oldest is let go.
    held: usize,
    open: BTreeMap<String, Open>,
    told: HashSet<String>,
    /// What each call of a tool is named here.
    calls: HashMap<String, String>,
    /// The panels that came up.
    panels: Vec<String>,
    /// The whole conversation as the client has it, to say it anew if something was shown wrong.
    known: Vec<Message>,
}

impl Talk {
    fn new(known: Vec<Message>) -> Self {
        let known = known
            .into_iter()
            .filter(|message| !matches!(message, Message::Activity(_)))
            .collect();
        Self {
            from: None,
            mine: false,
            all: None,
            held: 0,
            open: BTreeMap::new(),
            told: HashSet::new(),
            calls: HashMap::new(),
            panels: Vec::new(),
            known,
        }
    }

    fn take(&mut self, seen: Seen) -> Vec<Event> {
        match seen {
            Seen::Event { event, block } => {
                let events = self.event(&event, block);
                // Of the past, only how the conversation stands is told.
                match self.all {
                    Some(true) => Vec::new(),
                    _ => events,
                }
            }
            Seen::Text {
                block,
                text,
                replace,
            } => self.text(block, text, replace),
            Seen::CaughtUp if self.all == Some(true) => {
                self.all = Some(false);
                vec![Event::messages_snapshot(self.known.clone())]
            }
            _ => Vec::new(),
        }
    }

    /// The history changed. It comes from the start again; what was told is not told twice.
    fn again(&mut self) {
        self.mine = false;
        if self.all.is_some() {
            self.all = Some(true);
            self.known.clear();
            self.calls.clear();
            self.open.clear();
            self.held = 0;
        }
    }

    /// Keep a message as the client has it, with about as much text as `size`.
    fn keep(&mut self, message: Message, size: usize) {
        self.known.push(message);
        self.held += size;
        if self.all.is_none() || self.held <= HISTORY {
            return;
        }
        let mut gone = 0;
        for message in &self.known {
            // A result says nothing without its call.
            if self.held <= HISTORY / 2 && !matches!(message, Message::Tool(_)) {
                break;
            }
            self.held = self.held.saturating_sub(weight(message));
            gone += 1;
        }
        self.known.drain(..gone);
    }

    /// Nothing more comes, so nothing stays open.
    fn end(&mut self) -> Vec<Event> {
        let open = std::mem::take(&mut self.open);
        open.into_keys()
            .map(|block| Event::text_message_end(self.id(&block)))
            .collect()
    }

    /// The same block name can come again in the answer to another input.
    fn id(&self, block: &str) -> String {
        format!("{}.{block}", self.from.as_deref().unwrap_or_default())
    }

    fn text(&mut self, block: String, text: String, replace: bool) -> Vec<Event> {
        if !(self.mine || self.all.is_some()) || text.is_empty() {
            return Vec::new();
        }
        let id = self.id(&block);
        let mut events = Vec::new();
        let open = self.open.entry(block).or_insert_with(|| {
            events.push(Event::text_message_start(
                id.clone(),
                ag_ui::TextMessageRole::Assistant,
            ));
            Open::default()
        });
        let more = match replace {
            false => Some(text.as_str()),
            true => text.strip_prefix(&open.shown),
        };
        match more {
            Some(more) if !open.stray => {
                if !more.is_empty() {
                    events.push(Event::text_message_content(id, more));
                    open.shown.push_str(more);
                }
            }
            _ => open.stray = true,
        }
        events
    }

    fn event(&mut self, event: &Value, block: Option<String>) -> Vec<Event> {
        let (Some(id), Some(kind)) = (event["id"].as_str(), event["kind"].as_str()) else {
            return Vec::new();
        };
        let said = &event["payload_json"];
        match self.all {
            None => {
                if kind == "message.user" {
                    self.mine = self.from.as_deref() == Some(id);
                }
                if !self.mine || !self.told.insert(id.to_owned()) {
                    return Vec::new();
                }
            }
            Some(_) if kind == "message.user" => {
                self.from = Some(id.to_owned());
                let text = said["text"].as_str().unwrap_or_default();
                self.keep(Message::user(id, text.to_owned()), text.len());
                return vec![
                    Event::text_message_start(id, ag_ui::TextMessageRole::User),
                    Event::text_message_content(id, text),
                    Event::text_message_end(id),
                ];
            }
            Some(_) => {}
        }
        match kind {
            "message.assistant" => self.answer(id, event, block),
            "message.thinking" => match said["text"].as_str() {
                Some(text) if !text.is_empty() => vec![
                    Event::reasoning_start(id),
                    Event::reasoning_message_start(id),
                    Event::reasoning_message_content(id, text),
                    Event::reasoning_message_end(id),
                    Event::reasoning_end(id),
                ],
                _ => Vec::new(),
            },
            "tool.call" if said["tool_name"] == PANEL && said["input"]["panels"][0].is_object() => {
                // It is told as what it is. Of the past, only those that are open are.
                if self.all != Some(true) {
                    let panels = said["input"]["panels"].as_array().into_iter().flatten();
                    let ids = panels.filter_map(|one| one["panel_id"].as_str());
                    self.panels.extend(ids.map(str::to_owned));
                }
                Vec::new()
            }
            // The client gets what it is asked for itself.
            "tool.call" if said["tool_name"] == ASKS && self.all.is_none() => Vec::new(),
            "tool.call" => {
                let given = said["tool_call_id"].as_str().unwrap_or(id);
                // A harness may count its calls anew.
                let call = match self.calls.contains_key(given) {
                    true => id,
                    false => given,
                };
                self.calls.insert(given.to_owned(), call.to_owned());
                let tool = said["tool_name"].as_str().unwrap_or("tool");
                let with = match said["input"].as_str() {
                    Some(text) => text.to_owned(),
                    None => said["input"].to_string(),
                };
                let message = Message::Assistant(AssistantMessage {
                    id: call.into(),
                    tool_calls: Some(vec![ToolCall::new(call, tool, with.clone())]),
                    ..Default::default()
                });
                let call = call.to_owned();
                let (call, tool) = (call.as_str(), tool.to_owned());
                self.keep(message, with.len());
                vec![
                    Event::tool_call_start(call, tool),
                    Event::tool_call_args(call, with),
                    Event::tool_call_end(call),
                ]
            }
            "tool.result" => {
                let given = said["tool_call_id"].as_str().unwrap_or_default();
                let Some(call) = self.calls.get(given) else {
                    return Vec::new();
                };
                let blocks = said["content_blocks"].as_array().into_iter().flatten();
                let text: Vec<&str> = blocks.filter_map(|block| block["text"].as_str()).collect();
                let text = text.join("\n");
                let call = call.clone();
                let message = Message::Tool(ToolMessage {
                    id: id.into(),
                    tool_call_id: call.as_str().into(),
                    content: text.clone().into(),
                    ..Default::default()
                });
                self.keep(message, text.len());
                vec![Event::tool_call_result(id, call, text)]
            }
            _ => Vec::new(),
        }
    }

    fn answer(&mut self, id: &str, event: &Value, block: Option<String>) -> Vec<Event> {
        let text = event["payload_json"]["text"].as_str().unwrap_or_default();
        let live = event["raw_event_id"]
            .as_str()
            .and_then(sei_link::live::block_of);
        let id = live.map_or_else(|| id.to_owned(), |block| self.id(block));
        self.keep(Message::assistant(id.as_str(), text), text.len());
        let mut events = Vec::new();
        let open = match block.and_then(|block| self.open.remove(&block)) {
            Some(open) => open,
            None if text.is_empty() => return events,
            None => {
                let role = ag_ui::TextMessageRole::Assistant;
                events.push(Event::text_message_start(id.as_str(), role));
                Open::default()
            }
        };
        let rest = text.strip_prefix(&open.shown).filter(|_| !open.stray);
        if let Some(rest) = rest.filter(|rest| !rest.is_empty()) {
            events.push(Event::text_message_content(id.as_str(), rest));
        }
        events.push(Event::text_message_end(id.as_str()));
        if rest.is_none() {
            events.push(Event::messages_snapshot(self.known.clone()));
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_link::{follow::Follow, rpc::Told};

    /// A teller with the follower that gives it what it tells.
    struct Follower(Talk, Follow);

    impl std::ops::Deref for Follower {
        type Target = Talk;
        fn deref(&self) -> &Talk {
            &self.0
        }
    }

    impl std::ops::DerefMut for Follower {
        fn deref_mut(&mut self) -> &mut Talk {
            &mut self.0
        }
    }

    fn follower() -> Follower {
        let mut talk = Talk::new(Vec::new());
        talk.from = Some("evt_1".into());
        Follower(talk, Follow::new("s", None))
    }

    fn fact(id: &str, seq: u64, kind: &str, payload: Value) -> Told {
        Told {
            topic: "agent.event".into(),
            cursor: Some(format!("c{seq}")),
            data: json!({ "event": { "id": id, "stream_seq": seq, "batch_end_stream_seq": seq,
                "kind": kind, "raw_event_id": format!("{}#message", payload["block"].as_str().unwrap_or(id)),
                "payload_json": payload } }),
        }
    }

    fn live(block: &str, revision: u64, offset: u64, text: &str) -> Told {
        Told {
            topic: "agent.delta".into(),
            cursor: None,
            data: json!({ "block": block, "revision": revision, "offset": offset, "text": text }),
        }
    }

    fn told(talk: &mut Follower, what: Vec<Told>) -> Vec<Value> {
        (what.into_iter())
            .filter_map(|one| talk.1.told(one))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|seen| talk.0.take(seen))
            .map(|event| json!(event))
            .collect()
    }

    fn kinds(events: &[Value]) -> Vec<&str> {
        events.iter().map(|e| e["type"].as_str().unwrap()).collect()
    }

    #[test]
    fn only_what_came_back_since_the_agent_spoke_last_is_an_answer() {
        let old = "eff_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let new = "eff_01ARZ3NDEKTSV4RRFFQ69G5FAW";
        let input = json!({ "threadId": "@scout", "runId": "r", "messages": [
            { "id": "1", "role": "tool", "toolCallId": old, "content": "of a call that is purged" },
            { "id": "2", "role": "assistant", "content": "thanks" },
            { "id": "3", "role": "tool", "toolCallId": "theirs", "content": "of another tool" },
            { "id": "4", "role": "tool", "toolCallId": new, "content": "it is on" }] });
        let input: RunAgentInput = serde_json::from_value(input).unwrap();
        let ids: Vec<_> = answers(&input)
            .iter()
            .map(|one| one["call_id"].clone())
            .collect();
        assert_eq!(ids, [json!(new)]);
    }

    #[test]
    fn a_turn_is_told_once_and_only_the_one_that_was_asked_for() {
        let mut talk = follower();
        let another = [
            fact("evt_0", 1, "message.user", json!({ "text": "before" })),
            fact("evt_a", 2, "message.assistant", json!({ "text": "old" })),
        ];
        assert!(told(&mut talk, another.into()).is_empty());
        let own = vec![
            fact("evt_1", 3, "message.user", json!({ "text": "hello" })),
            live("m1", 0, 0, "Hel"),
            live("m1", 0, 3, "lo"),
            fact(
                "evt_b",
                4,
                "message.assistant",
                json!({ "text": "Hello.", "block": "m1" }),
            ),
            fact(
                "evt_c",
                5,
                "tool.call",
                json!({ "tool_call_id": "c1", "tool_name": "sh", "input": { "a": 1 } }),
            ),
            fact(
                "evt_d",
                6,
                "tool.result",
                json!({ "tool_call_id": "c1", "content_blocks": [{ "text": "ok" }] }),
            ),
        ];
        let events = told(&mut talk, own);
        let start_to_end = [
            "TEXT_MESSAGE_START",
            "TEXT_MESSAGE_CONTENT",
            "TEXT_MESSAGE_CONTENT",
            "TEXT_MESSAGE_CONTENT",
            "TEXT_MESSAGE_END",
            "TOOL_CALL_START",
            "TOOL_CALL_ARGS",
            "TOOL_CALL_END",
            "TOOL_CALL_RESULT",
        ];
        assert_eq!(kinds(&events), start_to_end);
        let text: String = events
            .iter()
            .take(4)
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert_eq!(text, "Hello.");
        assert_eq!(events[5]["toolCallId"], events[8]["toolCallId"]);
        assert!(talk.end().is_empty());
        // The history changed, and all of it comes again.
        talk.again();
        talk.1 = Follow::new("s", None);
        let again = vec![
            fact("evt_1", 3, "message.user", json!({ "text": "hello" })),
            fact(
                "evt_b",
                4,
                "message.assistant",
                json!({ "text": "Hello.", "block": "m1" }),
            ),
        ];
        assert!(told(&mut talk, again).is_empty());
    }

    #[test]
    fn text_that_was_shown_wrong_is_put_right_with_the_whole_conversation() {
        let mut talk = follower();
        told(
            &mut talk,
            vec![
                fact("evt_1", 1, "message.user", json!({ "text": "hello" })),
                live("m1", 0, 0, "Wrong"),
            ],
        );
        let end = fact(
            "evt_b",
            2,
            "message.assistant",
            json!({ "text": "Right", "block": "m1" }),
        );
        let events = told(&mut talk, vec![end]);
        assert_eq!(kinds(&events), ["TEXT_MESSAGE_END", "MESSAGES_SNAPSHOT"]);
        let said = events[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(
            (&said["id"], &said["content"]),
            (&events[0]["messageId"], &json!("Right"))
        );
        // What never came to an end is closed, and what is told about it has nothing open.
        told(&mut talk, vec![live("m2", 0, 0, "cut o")]);
        assert_eq!(talk.end().len(), 1);
        assert!(talk.end().is_empty());
    }

    #[test]
    fn a_long_past_is_given_from_a_message_that_stands_for_itself() {
        let mut talk = follower();
        (talk.all, talk.from) = (Some(true), None);
        let half = "x".repeat(HISTORY / 4);
        for n in 0..8 {
            let call = json!({ "tool_call_id": format!("c{n}"), "tool_name": "sh", "input": {} });
            let result =
                json!({ "tool_call_id": format!("c{n}"), "content_blocks": [{ "text": half }] });
            let past = vec![
                fact(&format!("evt_c{n}"), 2 * n + 1, "tool.call", call),
                fact(&format!("evt_r{n}"), 2 * n + 2, "tool.result", result),
            ];
            assert!(told(&mut talk, past).is_empty(), "the past comes as one");
        }
        let shown = json!(talk.0.take(Seen::CaughtUp));
        let messages = &shown[0]["messages"];
        let messages = messages.as_array().unwrap();
        assert!(json!(messages).to_string().len() < 2 * HISTORY);
        assert_eq!(messages[0]["role"], "assistant", "a result needs its call");
        assert_eq!(messages.last().unwrap()["role"], "tool");
    }
}
