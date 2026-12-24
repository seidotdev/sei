//! AG-UI, the protocol that any client may speak with a Space: what a request asks for, and how a
//! turn is told in its events. Nothing here opens a connection or decides what a caller may do.
mod shape;

use ag_ui::{AssistantMessage, Event, Message, RunAgentInput, ToolCall, ToolMessage};
use sei_link::{
    follow::{Follow, Seen},
    rpc::Told,
};
use sei_types::error::{ErrorCode, SeiError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::LazyLock,
};

/// The version of what Sei adds to the protocol.
pub(crate) const EXTENSION: &str = "1.0";

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("agui/schema-1.0.json")).expect("the published schema")
});

fn invalid(message: impl Into<String>) -> SeiError {
    SeiError {
        code: ErrorCode::InvalidParams,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

/// `major.minor`, if it is a version at all.
fn version(text: &str) -> Option<(u32, u32)> {
    let (major, minor) = text.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Whether a peer that speaks `theirs` is understood by one that speaks `ours`.
fn speaks(
    ours: &str,
    theirs: &str,
    what: &str,
    warnings: &mut Vec<String>,
) -> Result<(), SeiError> {
    let known = version(ours).expect("a version");
    match version(theirs) {
        Some((major, _)) if major != known.0 => {
            return Err(invalid(format!("this Space speaks {what} {ours}")));
        }
        Some(given) if given <= known => {}
        _ => warnings.push(format!(
            "this Space speaks {what} {ours}; the rest is left out"
        )),
    }
    Ok(())
}

/// A request, read. What was left out of it is in `warnings`.
pub(crate) fn read(body: &[u8], warnings: &mut Vec<String>) -> Result<RunAgentInput, SeiError> {
    let value = serde_json::from_slice(body).map_err(|e| invalid(format!("not JSON: {e}")))?;
    let value = shape::fit(&SCHEMA, "RunAgentInput", value, warnings).map_err(invalid)?;
    let input: RunAgentInput = serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
    if let Some(theirs) = &input.protocol_version {
        speaks(ag_ui::PROTOCOL_VERSION, theirs, "AG-UI", warnings)?;
    }
    Ok(input)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    /// Reads something, and changes nothing.
    Query,
    /// Does something once, however often it is sent.
    Command,
    /// Tells what happens until the client goes, or answers in private. Nothing is changed.
    Observe,
}

/// What a client that knows Sei asks for, with no model involved.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Operation {
    version: String,
    pub kind: Kind,
    pub operation: String,
    /// Stands for this command. The same one sent again gives the first answer.
    pub operation_id: Option<String>,
    #[serde(default)]
    pub arguments: serde_json::Map<String, Value>,
}

/// The operation in a request, or nothing if it is part of a conversation.
pub(crate) fn operation(
    input: &RunAgentInput,
    warnings: &mut Vec<String>,
) -> Result<Option<Operation>, SeiError> {
    let given = &input.forwarded_props["sei"];
    let system = input.thread_id.as_str().starts_with("system:");
    if given.is_null() {
        return match system {
            true => Err(invalid(
                "a system thread needs an operation in forwardedProps.sei",
            )),
            false => Ok(None),
        };
    }
    let asked: Operation = serde_json::from_value(given.clone())
        .map_err(|e| invalid(format!("forwardedProps.sei: {e}")))?;
    speaks(EXTENSION, &asked.version, "the Sei extension", warnings)?;
    if !system || !input.messages.is_empty() {
        return Err(invalid(
            "an operation goes in a system thread, without messages",
        ));
    }
    if kind_of(&asked.operation) != Some(asked.kind) {
        return Err(invalid(format!("there is no such {}", name(asked.kind))));
    }
    if (asked.kind == Kind::Command) != asked.operation_id.as_ref().is_some_and(|id| !id.is_empty())
    {
        return Err(invalid(
            "a command has an operationId, and nothing else has one",
        ));
    }
    Ok(Some(asked))
}

fn name(kind: Kind) -> &'static str {
    match kind {
        Kind::Query => "query",
        Kind::Command => "command",
        Kind::Observe => "observation",
    }
}

fn kind_of(operation: &str) -> Option<Kind> {
    let of = |all: &[&str]| all.contains(&operation);
    if of(QUERIES) {
        Some(Kind::Query)
    } else if of(COMMANDS) {
        Some(Kind::Command)
    } else {
        of(OBSERVATIONS).then_some(Kind::Observe)
    }
}

const QUERIES: &[&str] = &[
    "account.list",
    "agent.get",
    "agent.holder",
    "agent.queue_list",
    "attention.get",
    "bot.list",
    "bot.memory",
    "channel.events",
    "channel.list",
    "channel.messages",
    "checkpoint.diff",
    "checkpoint.list",
    "daemon.db_verify",
    "daemon.status",
    "debug.replay",
    "device.list",
    "diary.event_payload",
    "diary.read",
    "diary.search",
    "estop.status",
    "feed.guesses",
    "feed.list",
    "gate.list",
    "outbound.list",
    "plugin.calls",
    "plugin.flows",
    "plugin.hooks",
    "plugin.kept",
    "plugin.list",
    "plugin.panel",
    "plugin.panels",
    "plugin.requests",
    "project.inspect",
    "project.list",
    "provider.check_updates",
    "provider.list",
    "race.get",
    "result.list",
    "review.get",
    "session.list",
    "session.ping",
    "session.recent",
    "space.address",
    "surface.list",
    "tools.list",
    "trace.inspect",
    "usage.get",
    "work_item.board",
    "work_item.failures",
    "work_item.goals",
    "work_item.submitted",
    "worker.list",
    "workspace.inspect_hooks",
    "workspace.sandbox",
];

const OBSERVATIONS: &[&str] = &["agent.ask", "feed.watch", "session.attach"];

const COMMANDS: &[&str] = &[
    "account.reopen",
    "account.rotate",
    "agent.export_native",
    "agent.fork",
    "agent.hand_back",
    "agent.import_native",
    "agent.purge",
    "agent.queue_move",
    "agent.queue_recall",
    "agent.queue_resume",
    "agent.rewind",
    "agent.send",
    "agent.steer",
    "agent.switch_provider",
    "agent.takeover",
    "attachment.put",
    "attention.set_mode",
    "bot.change",
    "bot.change_memory",
    "bot.create",
    "bot.tidy_memory",
    "channel.cancel",
    "channel.connect",
    "channel.remove",
    "channel.reply",
    "checkpoint.create",
    "checkpoint.rollback",
    "corpus.export",
    "daemon.db_backup",
    "daemon.start",
    "daemon.stop",
    "device.pair_create",
    "device.revoke",
    "device.set_access",
    "diary.erase_event",
    "estop.release",
    "estop.trigger",
    "feed.respond",
    "gate.resolve",
    "outbound.settle",
    "plugin.allow",
    "plugin.bind",
    "plugin.clear",
    "plugin.decide",
    "plugin.disallow",
    "plugin.follow",
    "plugin.hook",
    "plugin.look",
    "plugin.off",
    "plugin.on",
    "plugin.press",
    "plugin.refuse",
    "plugin.remove",
    "plugin.restore",
    "plugin.unbind",
    "plugin.unhook",
    "plugin.update",
    "project.apply",
    "project.approve_config",
    "project.harness_env",
    "project.outbound",
    "project.register",
    "project.remove",
    "project.restore",
    "project.results",
    "provider.check",
    "provider.install",
    "provider.update",
    "race.auto_pick",
    "race.pick",
    "race.start",
    "race.unpick",
    "result.judge",
    "review.start",
    "run.retry",
    "session.exec",
    "session.link",
    "session.move",
    "session.resume",
    "session.stop",
    "space.set_relay",
    "surface.close",
    "surface.open",
    "surface.resize",
    "tools.add",
    "tools.approve",
    "tools.look",
    "tools.remove",
    "work_item.allow",
    "work_item.approve",
    "work_item.cancel",
    "work_item.complete",
    "work_item.copy",
    "work_item.create",
    "work_item.deliver",
    "work_item.edit",
    "work_item.end",
    "work_item.lead",
    "work_item.look",
    "work_item.note_failure",
    "work_item.run_again",
    "work_item.schedule",
    "work_item.submit",
    "work_item.update",
    "worker.drain",
    "worker.remove",
    "workspace.approve_hooks",
    "workspace.archive",
    "workspace.create",
    "workspace.settle",
];

#[cfg(test)]
pub(crate) fn operations() -> impl Iterator<Item = &'static str> {
    [QUERIES, OBSERVATIONS, COMMANDS]
        .into_iter()
        .flatten()
        .copied()
}

/// What this Space can do for a caller that may use the operations for which `may` holds.
pub(crate) fn capabilities(may: impl Fn(&str) -> bool) -> Value {
    let list = |all: &[&'static str]| {
        all.iter()
            .copied()
            .filter(|one| may(one))
            .collect::<Vec<_>>()
    };
    json!({
        "identity": { "name": "Sei", "type": "sei", "version": env!("CARGO_PKG_VERSION"),
            "documentationUrl": "https://sei.dev" },
        "transport": { "streaming": true, "websocket": false, "httpBinary": false,
            "pushNotifications": false, "resumable": false },
        "tools": { "supported": true, "clientProvided": false },
        "state": { "snapshots": false, "deltas": false, "persistentState": true },
        "reasoning": { "supported": true, "streaming": false },
        "multimodal": { "input": { "image": true, "audio": false, "video": false } },
        "custom": { "sei": { "versions": [EXTENSION], "query": list(QUERIES),
            "command": list(COMMANDS), "observe": list(OBSERVATIONS) } },
    })
}

/// All that somebody is told who has not shown yet that they may be here.
pub(crate) fn bootstrap() -> Value {
    json!({ "custom": { "sei": { "protocolVersions": [ag_ui::PROTOCOL_VERSION],
        "versions": [EXTENSION], "pairing": "sei device pair" } } })
}

/// The new messages of the user, the oldest first: those after all that was answered.
pub(crate) fn news(input: &RunAgentInput) -> Vec<&ag_ui::UserMessage> {
    let mut found: Vec<_> = (input.messages.iter().rev())
        .map_while(|message| match message {
            Message::User(said) => Some(Some(said)),
            Message::Assistant(_) | Message::Tool(_) => None,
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

/// Tells one turn in standard events, from what a follower of its Session gets.
pub(crate) struct Talk {
    pub follow: Follow,
    /// The input that the turn answers. What comes of another one is not told.
    pub from: Option<String>,
    mine: bool,
    open: BTreeMap<String, Open>,
    told: HashSet<String>,
    /// What each call of a tool is named here.
    calls: HashMap<String, String>,
    /// The whole conversation as the client has it, to say it anew if something was shown wrong.
    known: Vec<Message>,
}

impl Talk {
    pub fn new(follow: Follow, known: Vec<Message>) -> Self {
        let known = known
            .into_iter()
            .filter(|message| !matches!(message, Message::Activity(_)))
            .collect();
        Self {
            follow,
            from: None,
            mine: false,
            open: BTreeMap::new(),
            told: HashSet::new(),
            calls: HashMap::new(),
            known,
        }
    }

    pub fn take(&mut self, told: Told) -> Vec<Event> {
        match self.follow.told(told) {
            Some(Seen::Event { event, block }) => self.event(&event, block),
            Some(Seen::Text {
                block,
                text,
                replace,
            }) => self.text(block, text, replace),
            _ => Vec::new(),
        }
    }

    /// The history changed. It comes from the start again; what was told is not told twice.
    pub fn again(&mut self) {
        self.mine = false;
    }

    /// Nothing more comes, so nothing stays open.
    pub fn end(&mut self) -> Vec<Event> {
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
        if !self.mine || text.is_empty() {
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
        if kind == "message.user" {
            self.mine = self.from.as_deref() == Some(id);
        }
        if !self.mine || !self.told.insert(id.to_owned()) {
            return Vec::new();
        }
        let said = &event["payload_json"];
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
                self.known.push(Message::Assistant(AssistantMessage {
                    id: call.into(),
                    tool_calls: Some(vec![ToolCall::new(call, tool, with.clone())]),
                    ..Default::default()
                }));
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
                self.known.push(Message::Tool(ToolMessage {
                    id: id.into(),
                    tool_call_id: call.as_str().into(),
                    content: text.clone().into(),
                    ..Default::default()
                }));
                vec![Event::tool_call_result(id, call.as_str(), text)]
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
        self.known.push(Message::assistant(id.as_str(), text));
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

    /// What the daemon answers and this entrance does not offer.
    const APART: &[&str] = &[
        // Between two versions of the daemon.
        "daemon.drain",
        "daemon.yield",
        // Each piece is confirmed on the connection that it comes on.
        "diary.event_body",
        "surface.attach",
        // Lent by an editor for as long as its own connection stays.
        "mcp_temporary.attach",
        "mcp_temporary.detach",
        "mcp_temporary.renew",
        // It may write, and cannot be asked twice for one answer.
        "plugin.call",
        "session.hello",
    ];

    #[test]
    fn every_method_is_offered_or_left_out_on_purpose() {
        // How a method looks where it is answered: `"one.name" =>` or `"one.name" |`.
        let source = include_str!("daemon.rs");
        let mut found = 0;
        for (at, _) in source.match_indices('"') {
            let Some((name, rest)) = source[at + 1..].split_once('"') else {
                continue;
            };
            let word = |part: &str| {
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            };
            let method = name
                .split_once('.')
                .is_some_and(|(a, b)| word(a) && word(b));
            let rest = rest.trim_start();
            if method && (rest.starts_with("=>") || rest.starts_with('|')) {
                found += 1;
                assert_ne!(kind_of(name).is_some(), APART.contains(&name), "{name}");
            }
        }
        assert!(found > 100, "{found}");
        for all in [QUERIES, OBSERVATIONS, COMMANDS] {
            assert!(all.is_sorted(), "{all:?}");
            for name in all {
                assert!(source.contains(&format!("\"{name}\"")), "{name}");
            }
        }
    }

    fn follower() -> Talk {
        let mut talk = Talk::new(Follow::new("s", None), Vec::new());
        talk.from = Some("evt_1".into());
        talk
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

    fn told(talk: &mut Talk, what: Vec<Told>) -> Vec<Value> {
        (what.into_iter())
            .flat_map(|one| talk.take(one))
            .map(|event| json!(event))
            .collect()
    }

    fn kinds(events: &[Value]) -> Vec<&str> {
        events.iter().map(|e| e["type"].as_str().unwrap()).collect()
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
        talk.follow = Follow::new("s", None);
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
}
