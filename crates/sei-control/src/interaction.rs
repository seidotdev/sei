//! The seam between the daemon and the protocols that clients speak. A protocol reads what a client
//! asks for and writes what it is told. Connections, rights, receipts and the work itself are the
//! daemon's, so another protocol changes none of them.
use crate::ui::Drawn;
use sei_link::{follow::Seen, rpc::Told};
use sei_types::{
    error::{ErrorCode, SeiError},
    store::ClientCall,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The version of what Sei adds to a protocol.
pub(crate) const EXTENSION: &str = "1.0";

/// One version of a protocol. It is asked by many at once, and keeps nothing between requests.
pub(crate) trait Interaction: Send + Sync {
    /// Read one request whole, or refuse it, and give what tells its answer.
    fn read(&self, body: &[u8]) -> Result<(Request, Box<dyn Teller>), SeiError>;
    /// Whether panels that are described like this can be told in it, and what is done in them can
    /// come back. That both are there does not say so.
    fn carries(&self, interface: &str, version: &str) -> bool;
}

/// What a request comes down to, in whatever protocol it was.
pub(crate) struct Request {
    pub thread: String,
    pub asked: Asked,
    pub draws: Option<Draws>,
    /// All that is filled in in the panels whose maker gets it, in the words of what describes them.
    pub models: Option<Value>,
    /// What was left out of it.
    pub warnings: Vec<String>,
}

pub(crate) enum Asked {
    Do(Operation),
    Say(Say),
    Act(Act),
}

/// What a client can draw panels with.
#[derive(Clone)]
pub(crate) struct Draws {
    pub interface: &'static str,
    /// In the words of that.
    pub capabilities: Value,
}

/// What somebody did in a panel, or what the client has to say of it.
pub(crate) struct Act {
    pub interface: &'static str,
    pub panel: String,
    /// What was seen.
    pub revision: i64,
    /// What was filled in, by its ID and revision, if it was seen like that.
    pub draft: Option<(String, i64)>,
    /// In the words of `interface`.
    pub message: Value,
}

/// A panel for one client.
pub(crate) struct Shown {
    pub id: String,
    pub revision: i64,
    /// Who really made it, which is not up to them.
    pub source: Value,
    /// It says all that can be said to a client that cannot draw it.
    pub summary: String,
    /// How it is described, such as `a2ui@1.0`. Without it, it can only be read.
    pub drawn: Option<(String, Drawn)>,
    /// What was filled in and not sent yet, by all devices. `drawn` has it already.
    pub draft: Option<Value>,
    /// Its maker wants all that is filled in with every message: who that is, and whether it may.
    pub wants: Option<Value>,
}

/// What the user says anew, the oldest first. There is always something, or an answer.
pub(crate) struct Say {
    pub news: Vec<Said>,
    /// What became of what the agent asked for, as `tool.answer` takes it.
    pub answers: Vec<Value>,
    /// The tools that the application offers, as `agent.send` takes them.
    pub offers: Option<Value>,
    /// What the application says of where the user writes, with a description of each.
    pub context: Vec<(String, String)>,
}

pub(crate) struct Said {
    /// Stands for this message in its thread.
    pub id: String,
    pub parts: Vec<Part>,
}

pub(crate) enum Part {
    Text(String),
    File {
        kind: String,
        /// In Base64.
        data: String,
    },
    /// Not in the message itself, or nothing that is taken.
    Other,
}

pub(crate) enum End<'a> {
    Done(Option<Value>),
    /// The agent waits for what the client was asked for, by the IDs of the calls, or for answers
    /// to these questions.
    Waits(Vec<String>, Vec<ClientCall>, Option<Value>),
    Cancelled,
    Failed(&'a SeiError),
}

/// Writes the answer to one request, as `text/event-stream`. Nothing comes after `end`.
pub(crate) trait Teller: Send + Sync {
    fn start(&mut self, warnings: Vec<String>) -> String;
    /// Something that is only told: what is observed, and of which of the resources asked for.
    fn notice(&mut self, told: Told, resource: Option<usize>) -> String;
    fn panel(&mut self, shown: Shown) -> String;
    /// Something for a panel that the client has.
    fn within_panel(&mut self, panel: &str, message: Value) -> String;
    /// Tools for the client to use now. It is told of each of them once.
    fn calls(&mut self, calls: &[ClientCall]) -> String;
    /// From now on, what comes of this input is told, and of no other.
    fn answers(&mut self, input: &str);
    /// All that is said in the Session is told, whoever asked. `input` is what it was at work on
    /// where this goes on; without one it comes from its start.
    fn all(&mut self, input: Option<String>);
    fn seen(&mut self, seen: Seen) -> String;
    /// The IDs of the panels that came up in what was told since this was asked last. They are
    /// told next.
    fn panels(&mut self) -> Vec<String>;
    /// All up to here was told. One that sees everything can go on from here another time.
    fn reached(&mut self, cursor: &str) -> String;
    /// The history changed, and comes from its start again.
    fn again(&mut self);
    fn end(&mut self, end: End) -> String;
}

pub(crate) fn invalid(message: impl Into<String>) -> SeiError {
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
pub(crate) fn speaks(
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

impl Operation {
    /// Read it as it is given in any protocol.
    pub fn read(given: Value, warnings: &mut Vec<String>) -> Result<Self, SeiError> {
        let asked: Self = serde_json::from_value(given).map_err(|e| invalid(e.to_string()))?;
        speaks(EXTENSION, &asked.version, "the Sei extension", warnings)?;
        if kind_of(&asked.operation) != Some(asked.kind) {
            return Err(invalid(format!("there is no such {}", name(asked.kind))));
        }
        let named = asked.operation_id.as_ref().is_some_and(|id| !id.is_empty());
        if (asked.kind == Kind::Command) != named {
            return Err(invalid(
                "a command has an operationId, and nothing else has one",
            ));
        }
        Ok(asked)
    }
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

/// Those that change nothing.
#[cfg(test)]
pub(crate) fn queries() -> impl Iterator<Item = &'static str> {
    QUERIES.iter().copied()
}

const QUERIES: &[&str] = &[
    "account.list",
    "agent.get",
    "agent.holder",
    "agent.queue_list",
    "attention.get",
    "bot.files",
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
    "file.open",
    "file.status",
    "gate.list",
    "outbound.list",
    "panel.draft",
    "panel.list",
    "panel.open",
    "plugin.calls",
    "plugin.flows",
    "plugin.hooks",
    "plugin.kept",
    "plugin.list",
    "plugin.panel",
    "plugin.panels",
    "plugin.requests",
    "project.context",
    "project.files",
    "project.inspect",
    "project.list",
    "project.read_file",
    "protocol.list",
    "provider.check_updates",
    "provider.list",
    "push.status",
    "race.get",
    "relay.status",
    "result.list",
    "review.get",
    "session.list",
    "session.outcomes",
    "session.ping",
    "session.recent",
    "space.address",
    "surface.list",
    "talk.list",
    "telemetry.preview",
    "telemetry.status",
    "tool.list",
    "tools.list",
    "trace.inspect",
    "update.status",
    "usage.get",
    "work_item.board",
    "work_item.failures",
    "work_item.goals",
    "work_item.submitted",
    "worker.list",
    "workspace.inspect_hooks",
    "workspace.list_files",
    "workspace.open_file",
    "workspace.previews",
    "workspace.sandbox",
];

const OBSERVATIONS: &[&str] = &[
    "agent.ask",
    "feed.watch",
    "session.attach",
    "session.follow",
    "surface.follow",
    "watch",
];

/// The request of the daemon that an operation of this seam alone comes down to.
pub(crate) fn asks_for(operation: &str) -> &str {
    match operation {
        "panel.open" => "plugin.panel",
        "session.follow" => "session.attach",
        "watch" => "feed.watch",
        _ => operation,
    }
}

/// Whether a command, sent again with its ID, needs somebody to note that it was carried out.
/// The others note it with what they change, or it makes no difference.
pub(crate) fn is_noted(command: &str) -> bool {
    COMMANDS.contains(&command) && !NOTED.contains(&command)
}

const NOTED: &[&str] = &[
    // Known by its number, for as long as anything can come twice. Nobody keeps what is typed.
    "surface.input",
    "panel.edit",
    "agent.fork",
    "agent.import_native",
    "agent.rewind",
    "agent.send",
    "agent.switch_provider",
    "bot.change",
    "bot.change_files",
    "bot.change_memory",
    "bot.create",
    "bot.reset_context",
    "channel.reply",
    "daemon.start",
    "daemon.stop",
    "estop.release",
    "estop.trigger",
    "feed.respond",
    "gate.resolve",
    "project.register",
    "race.pick",
    "race.start",
    "race.unpick",
    "run.retry",
    "session.continue",
    "session.exec",
    "session.resume",
    "work_item.allow",
    "work_item.approve",
    "work_item.cancel",
    "work_item.complete",
    "work_item.copy",
    "work_item.create",
    "work_item.deliver",
    "work_item.edit",
    "work_item.end",
    "work_item.follow_pull",
    "work_item.lead",
    "work_item.look",
    "work_item.promote",
    "work_item.resume",
    "work_item.run_again",
    "work_item.schedule",
    "work_item.submit",
    "work_item.unwatch",
    "work_item.update",
    "workspace.create",
];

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
    "agent.queue_send",
    "agent.rewind",
    "agent.send",
    "agent.steer",
    "agent.switch_provider",
    "agent.takeover",
    "attachment.put",
    "attention.set_mode",
    "bot.change",
    "bot.change_files",
    "bot.change_memory",
    "bot.create",
    "bot.erase_file",
    "bot.reset_context",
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
    "file.cancel",
    "file.commit",
    "file.start",
    "gate.resolve",
    "outbound.settle",
    "panel.allow",
    "panel.clear",
    "panel.close",
    "panel.edit",
    "panel.move",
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
    "project.adopt",
    "project.apply",
    "project.approve_config",
    "project.archive",
    "project.erase_file",
    "project.harness_env",
    "project.outbound",
    "project.put_file",
    "project.register",
    "project.remove",
    "project.remove_file",
    "project.restore",
    "project.results",
    "project.settings",
    "protocol.restore",
    "protocol.stop",
    "protocol.use",
    "protocol.withdraw",
    "provider.check",
    "provider.install",
    "provider.manage",
    "provider.update",
    "push.confirm",
    "push.register",
    "push.unregister",
    "race.auto_pick",
    "race.pick",
    "race.start",
    "race.unpick",
    "relay.collect",
    "relay.login",
    "relay.logout",
    "result.judge",
    "review.start",
    "run.retry",
    "session.continue",
    "session.exec",
    "session.link",
    "session.move",
    "session.resume",
    "session.stop",
    "space.set_relay",
    "surface.close",
    "surface.input",
    "surface.open",
    "surface.resize",
    "talk.allow",
    "talk.end",
    "telemetry.set",
    "telemetry.told",
    "tool.allow",
    "tool.answer",
    "tool.settle",
    "tool.take",
    "tools.add",
    "tools.approve",
    "tools.look",
    "tools.remove",
    "update.approve",
    "update.check",
    "update.prepare",
    "update.set",
    "update.told",
    "work_item.allow",
    "work_item.approve",
    "work_item.cancel",
    "work_item.complete",
    "work_item.copy",
    "work_item.create",
    "work_item.deliver",
    "work_item.edit",
    "work_item.end",
    "work_item.follow_pull",
    "work_item.lead",
    "work_item.look",
    "work_item.note_failure",
    "work_item.promote",
    "work_item.resume",
    "work_item.run_again",
    "work_item.schedule",
    "work_item.submit",
    "work_item.unwatch",
    "work_item.update",
    "worker.drain",
    "worker.remove",
    "worker.update",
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

/// What this Space can do for a caller that may use the operations for which `may` holds, in these
/// protocols. Without any, there is nothing that it can do for a client.
pub(crate) fn capabilities(spoken: &[Value], may: impl Fn(&str) -> bool) -> Value {
    let list = |all: &[&'static str]| {
        all.iter()
            .copied()
            .filter(|one| !spoken.is_empty() && may(one))
            .collect::<Vec<_>>()
    };
    json!({
        "identity": { "name": "Sei", "type": "sei", "version": env!("CARGO_PKG_VERSION"),
            "documentationUrl": "https://sei.dev" },
        "transport": { "streaming": true, "websocket": false, "httpBinary": false,
            "pushNotifications": false, "resumable": false },
        "tools": { "supported": !spoken.is_empty(), "clientProvided": true },
        "humanInTheLoop": { "supported": true, "interrupts": true },
        "state": { "snapshots": false, "deltas": false, "persistentState": true },
        "reasoning": { "supported": true, "streaming": false },
        "multimodal": { "input": { "image": true, "audio": false, "video": false } },
        "custom": { "sei": { "versions": [EXTENSION], "interactions": spoken, "query": list(QUERIES),
            "command": list(COMMANDS), "observe": list(OBSERVATIONS) } },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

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
        // It is there for as long as the connection of `sei web`.
        "web.open",
    ];

    #[test]
    fn the_public_page_names_every_operation_and_its_kind() {
        let page = include_str!("../../../docs/sdk/operations.md");
        let told: BTreeSet<_> = (page.lines())
            .filter_map(|line| line.strip_prefix("| `")?.split_once("` | "))
            .filter_map(|(name, rest)| Some((rest.split_once(" |")?.0, name)))
            .filter(|(kind, _)| ["query", "command", "observe"].contains(kind))
            .collect();
        let all = [
            ("query", QUERIES),
            ("command", COMMANDS),
            ("observe", OBSERVATIONS),
        ];
        let there = all
            .iter()
            .flat_map(|(kind, all)| all.iter().map(|name| (*kind, *name)));
        assert_eq!(told, there.collect());
    }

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
                // Those of this seam alone come down to one of the daemon's.
                let name = asks_for(name);
                assert!(source.contains(&format!("\"{name}\"")), "{name}");
            }
        }
    }
}
