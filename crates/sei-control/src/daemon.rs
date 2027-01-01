//! One daemon per Space directory: it holds the store's single-writer lock, publishes the
//! local endpoint and stays up while any keep-alive condition holds.
use crate::live::News;
use crate::transfer::Held;
use sei_link::{
    frame,
    local::{LinkError, PROTOCOL_VERSION},
    uds,
};
use sei_os::net::UnixStream;
use sei_store::{
    CheckpointStore, EffectStore, ProjectStore, ResultStore, SessionStore, TakeoverStore,
    WorkspaceStore,
    sqlite::{StoreError, StorePool},
};
use sei_types::{
    envelope::{Envelope, Flag, Reply},
    error::{ErrorCode, SeiError},
    id::{AgentId, DeviceId, HostId, ProjectId, SessionId, WorkspaceId},
    schema::{CheckoutKind, GrantTarget, Permission, RevocationReason},
    store::{Adopt, Choice, LOOSE, ProjectRegistration, SessionDelegation, StoreCaller},
};
use serde_json::{Value, json};
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};
use tokio::sync::{Notify, broadcast::error::RecvError};

pub(crate) use race::{candidates, harness};
pub(crate) use review::named as reviewer;
mod accounts;
mod aside;
mod attachments;
mod attention;
mod beside;
mod bot_files;
mod bots;
mod branch;
mod calls;
mod channels;
mod checks;
mod corpus;
mod deliveries;
mod estop;
mod feed;
mod files;
mod flows;
mod guards;
mod harnesses;
mod interaction;
mod talk;
mod upkeep;
pub(crate) use harnesses::prints;
use harnesses::{Brought, Hold};
mod drafts;
mod hosts;
mod lent;
mod library;
mod mail;
mod memory;
mod native;
mod network;
mod notices;
mod observe;
mod panels;
mod peers;
#[cfg(debug_assertions)]
mod plain;
mod plugins;
mod previews;
mod prompter;
mod protocols;
pub(crate) mod proxy;
mod pulls;
mod purge;
mod push;
mod queue;
mod race;
mod relay;
mod requests;
mod review;
mod shown;
mod tasks;
mod telemetry;
mod terminal;
mod tools;
mod tunnel;
mod updates;
mod web;
pub(crate) use checks::plain as one_line;
pub(crate) use hosts::Elsewhere;
pub(crate) use panels::Taker;
pub(crate) use peers::{CERTIFICATE, will_answer};
pub(crate) use tools::Desk;
pub use updates::there;

/// How long a cold-started daemon waits for its launcher's first connection.
// The launcher connects within milliseconds of a measured cold start; this covers slow disks.
const FIRST_CLIENT: Duration = Duration::from_secs(10);
const HELLO: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum DaemonError {
    /// Another daemon already serves this Space.
    Incumbent,
    Store(sei_store::sqlite::StoreError),
    /// Space initialization failed after the store opened.
    Init(SeiError),
    Io(io::Error),
    /// The Space's `config.toml` cannot be used.
    Config(io::Error),
    /// The daemon stopped, but could not see every process it was responsible for gone.
    Cleanup,
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Incumbent => f.write_str("another Sei daemon already serves this Space"),
            Self::Store(e) => write!(f, "{e}"),
            Self::Init(e) => write!(f, "{}", e.message),
            Self::Io(e) | Self::Config(e) => write!(f, "{e}"),
            Self::Cleanup => f.write_str("some processes may still be running"),
        }
    }
}

impl DaemonError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Store(e) => e.code().exit_code(),
            Self::Init(e) => e.code.exit_code(),
            // Temporary: the incumbent is often a daemon still shutting down.
            Self::Incumbent => sei_link::local::EXIT_INCUMBENT,
            Self::Config(_) => 2,
            Self::Io(_) | Self::Cleanup => 1,
        }
    }
}

/// Temporary directories of loaded Workers, in the Space.
pub(crate) const TMP: &str = "run/tmp";

#[derive(Clone, Copy, Default, PartialEq, PartialOrd)]
enum Phase {
    #[default]
    Serving,
    /// A successor waits for what runs to end. No new turn starts.
    Draining,
    /// Nothing runs and nothing more is accepted; only the successor's reply is left to send.
    Closed,
    Stopping,
}

/// Keep-alive state. Admission and the final check share this lock, so a new request is
/// either admitted before shutdown begins or refused after it.
#[derive(Default)]
struct Life {
    phase: Phase,
    clients: usize,
    resident: bool,
    seen_client: bool,
    /// Turns still running, foreground or background; each keeps the daemon up.
    turns: usize,
    /// Devices may connect from elsewhere at any time.
    remote: bool,
    /// Somebody may write in a connected channel at any time.
    channels: bool,
    /// A run rests until a time that is set.
    resting: bool,
    /// Requests being carried out, and those that only watch.
    requests: usize,
    watching: usize,
    /// What is being sent out of this machine for somebody, and nobody could send again.
    outward: usize,
}

impl Life {
    /// `terminals` is how many are open right now.
    fn stop_if_unused(&mut self, terminals: usize) {
        if self.phase < Phase::Closed
            && self.seen_client
            && self.clients == 0
            && self.turns == 0
            && terminals == 0
            && !self.resting
            && !self.resident
            && !self.remote
            && !self.channels
        {
            self.phase = Phase::Stopping;
        }
    }
}

struct Shared {
    life: Mutex<Life>,
    changed: Notify,
    /// Set when a successor takes over: turns are left to it.
    leaving: tokio::sync::watch::Sender<bool>,
    /// Whether somebody at this machine has reached it.
    seen: AtomicBool,
    /// Set while the disk is nearly full: then what works on this machine stands still.
    brake: tokio::sync::watch::Sender<bool>,
    /// Set at the end: connections read no further request.
    closing: tokio::sync::watch::Sender<bool>,
    /// Told of each emergency stop. Which work it holds is in the store.
    stops: tokio::sync::watch::Sender<()>,
    /// What the last look at the folder with the files of Bots found.
    folder: tokio::sync::Mutex<bot_files::Last>,
    /// The file this daemon's endpoint is, and a new listener when that had to be put back.
    endpoint: Mutex<(u64, u64)>,
    relisten: Mutex<Option<sei_os::net::UnixListener>>,
    generation: String,
    home: Value,
    path: std::path::PathBuf,
    store: StorePool,
    /// The machines that run Sessions for this Space and are connected.
    hosts: Arc<crate::remote::Hosts>,
    /// This one.
    host: HostId,
    providers: crate::provider::Providers,
    /// How full a native session may get before the Session goes on in a new one.
    context_limit: Option<i64>,
    derived: crate::derived::Derived,
    /// Serializes read-modify-write of the approval file.
    trust: tokio::sync::Mutex<()>,
    workspaces: crate::workspace::Workspaces,
    checkpoints: crate::checkpoint::Checkpoints,
    /// Set when a Worker left a process group that was not seen gone.
    unclean: AtomicBool,
    /// Sessions whose vendor process is loaded.
    slots: sei_worker::session::Slots<AgentId, crate::worker::Runtime>,
    /// How long such a process may sit idle.
    idle: std::time::Duration,
    /// How long a Task's Session is at rest before its history is archived.
    archive_after: Duration,
    turn_limits: sei_worker::harness::TurnLimits,
    /// What turns that no plan pays for may cost in a day.
    daily: Option<sei_types::policy::SpendingLimit>,
    /// How long a Worker goes on without a daemon.
    window: std::time::Duration,
    /// Delegated turns, which outlive the request that started them until they are settled.
    turns: Mutex<tokio::task::JoinSet<()>>,
    /// The same turns, by Session, for subscribers and `session.stop`.
    live: crate::live::Registry,
    /// The looks of checks that this daemon takes right now, by their duty.
    looks: Mutex<std::collections::HashSet<String>>,
    /// Those for whom a question is answered right now.
    asked: Mutex<std::collections::HashSet<String>>,
    reviewers: crate::provider::Reviewers,
    feed: crate::provider::Feed,
    /// Checks of one race run one after the other.
    races: Mutex<std::collections::HashMap<sei_types::id::WorkItemId, Arc<tokio::sync::Mutex<()>>>>,
    /// Held while branches of pull requests are compared.
    comparing: Arc<tokio::sync::Mutex<()>>,
    /// Told whenever another run may rest, or fewer do.
    alarm: Notify,
    /// Told whenever a queued input may have changed.
    queues: tokio::sync::watch::Sender<()>,
    drafts: drafts::Batches,
    ambient: std::collections::HashMap<String, String>,
    /// Serializes read-modify-write of the recent-conversation file.
    recent: Mutex<()>,
    network: network::Network,
    push: Option<push::Push>,
    proxy: proxy::Proxy,
    channels: channels::Channels,
    loans: Arc<lent::Loans>,
    parts: attachments::Parts,
    files: files::Files,
    /// Who types into which terminal, by the generation they were given.
    typing: Mutex<std::collections::HashMap<String, Arc<terminal::Typing>>>,
    /// How many things each device has going on that last.
    lasting: Mutex<std::collections::HashMap<DeviceId, usize>>,
    tools: tools::Tools,
    plugins: plugins::Plugins,
    protocols: protocols::Protocols,
    flows: flows::Flows,
    guards: guards::Guards,
    requests: requests::Requests,
    /// One harness is tried at a time.
    trying: tokio::sync::Mutex<()>,
    /// Where services tell what happened.
    webhooks: Option<std::net::SocketAddr>,
    funnel: Option<u16>,
    observe: crate::provider::Observe,
    telemetry: telemetry::Telemetry,
    updates: Arc<updates::Updates>,
    /// Why nothing here goes on, if so. It can be read all the same.
    held: Option<Held>,
    /// History copied from other Spaces. Only somebody on this machine reads it.
    copied: Vec<StorePool>,
}

impl Shared {
    fn one_race(&self, race: sei_types::id::WorkItemId) -> Arc<tokio::sync::Mutex<()>> {
        let mut races = self.races.lock().unwrap();
        // Those that nobody holds are of no more use.
        races.retain(|_, one| Arc::strong_count(one) > 1);
        races.entry(race).or_default().clone()
    }
}

/// The ID of no Session.
const NOBODY: &str = "ses_00000000000000000000000000";

/// Who sends a connection's requests.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    /// Somebody on this machine, by the user ID that the kernel gives.
    Local(u32),
    /// A paired device, by the key it proved to hold.
    Device(DeviceId),
}

/// What one request works with: everything this daemon has, but the store as its caller may use
/// it. For a device every read and write made through that checks its access again.
struct View {
    shared: Arc<Shared>,
    store: StorePool,
    caller: Caller,
}

impl std::ops::Deref for View {
    type Target = Arc<Shared>;

    fn deref(&self) -> &Arc<Shared> {
        &self.shared
    }
}

/// What a request is about, for the check whether a device may make it.
enum About {
    Space,
    /// The Session that this parameter names, by its full ID.
    Session(&'static str),
    /// The Session that `queue_item_id` waits in.
    Input,
    /// The workspace that `workspace_id` names, or the one that has the terminal `surface_id`.
    Workspace,
    /// Many things, each of which is checked by itself.
    Each,
}

/// What a device needs for a method. Everything that is not here can only be done on the Space's
/// own machine. What uses paths, programs, repository hooks or credentials there takes a right
/// that a device only has when it was named.
fn remote_right(method: &str) -> Option<(Permission, About)> {
    use Permission::*;
    Some(match method {
        "session.ping" | "daemon.status" | "provider.list" => (DaemonRead, About::Space),
        "provider.check_updates" | "provider.install" | "provider.manage" | "provider.update" => {
            (DaemonManage, About::Space)
        }
        "device.list" | "device.revoke" | "device.set_access" => (AccessManage, About::Space),
        // What it gives is checked against what it has.
        "device.pair_create" => (AccessDelegate, About::Each),
        "session.list" => (WorkspaceRead, About::Each),
        "bot.list" | "estop.status" => (WorkspaceRead, About::Space),
        "estop.trigger" => (WorkspaceWrite, About::Space),
        "feed.list" | "feed.watch" => (WorkspaceRead, About::Each),
        // A phone gets what it could list, and only ever speaks for itself.
        "push.register" | "push.confirm" | "push.status" | "push.unregister" => {
            (WorkspaceRead, About::Each)
        }
        "attention.get" => (WorkspaceRead, About::Space),
        "attention.set_mode" => (AccessManage, About::Space),
        "account.list" | "trace.inspect" => (WorkspaceRead, About::Space),
        "account.rotate" | "account.reopen" => (AccessManage, About::Space),
        "feed.respond" | "gate.resolve" => (GateApprove, About::Each),
        "estop.release" => (AccessManage, About::Space),
        // By itself it does nothing. The message that it goes with is checked.
        "attachment.put" | "file.start" | "file.status" | "file.commit" | "file.cancel" => {
            (WorkspaceWrite, About::Each)
        }
        "session.attach" | "agent.get" | "agent.queue_list" | "usage.get" | "debug.replay" => {
            (WorkspaceRead, About::Session("target"))
        }
        "diary.read"
        | "diary.event_payload"
        | "diary.event_body"
        | "diary.search"
        | "file.open" => (WorkspaceRead, About::Session("session_id")),
        "agent.send"
        | "agent.queue_resume"
        | "agent.switch_provider"
        | "agent.ask"
        | "agent.fork"
        | "agent.rewind" => (WorkspaceWrite, About::Session("target")),
        "session.stop" => (WorkspaceWrite, About::Session("session_id")),
        "agent.holder" => (WorkspaceRead, About::Session("target")),
        "agent.takeover" | "agent.hand_back" => (WorkspaceWrite, About::Session("target")),
        "plugin.panels" | "plugin.panel" => (WorkspaceRead, About::Space),
        "plugin.press" => (WorkspaceWrite, About::Space),
        "panel.list" => (WorkspaceRead, About::Session("target")),
        // What each needs for the panel that it is about is looked at there.
        "panel.draft" | "panel.edit" | "panel.clear" | "panel.close" | "panel.move" => {
            (WorkspaceWrite, About::Each)
        }
        "tool.list" => (WorkspaceRead, About::Session("target")),
        // The same for the conversation that a call is of.
        "tool.take" | "tool.answer" | "tool.allow" | "tool.settle" => (WorkspaceWrite, About::Each),
        // More than to fill it in: it lets all of that go to somebody else.
        "panel.allow" => (GateApprove, About::Session("target")),
        // What became of the work, for whoever may see all of it.
        "work_item.board" | "work_item.goals" | "session.outcomes" | "race.get" | "review.get"
        | "result.list" | "gate.list" | "checkpoint.diff" => (WorkspaceRead, About::Space),
        "project.list" => (WorkspaceRead, About::Each),
        "checkpoint.list" | "workspace.list_files" | "workspace.open_file" => {
            (WorkspaceRead, About::Workspace)
        }
        "surface.list" => (TerminalRead, About::Each),
        "surface.attach" | "surface.follow" => (TerminalRead, About::Workspace),
        // What a page there lets one do is not known, and a terminal reaches it anyway.
        "surface.open" | "surface.input" | "surface.resize" | "surface.close"
        | "workspace.previews" => (TerminalWrite, About::Workspace),
        "agent.queue_recall" | "agent.queue_move" | "agent.queue_send" | "agent.steer" => {
            (WorkspaceWrite, About::Input)
        }
        "checkpoint.create"
        | "checkpoint.rollback"
        | "project.apply"
        | "project.adopt"
        | "project.archive"
        | "project.approve_config"
        | "project.inspect"
        | "project.outbound"
        | "project.register"
        | "project.remove"
        | "project.restore"
        | "project.results"
        | "project.settings"
        | "workspace.approve_hooks"
        | "workspace.archive"
        | "workspace.create"
        | "workspace.inspect_hooks"
        | "workspace.sandbox"
        | "workspace.settle" => (WorkspaceManage, About::Space),
        "bot.change"
        | "bot.change_files"
        | "bot.change_memory"
        | "bot.create"
        | "bot.files"
        | "bot.memory"
        | "bot.reset_context"
        | "bot.tidy_memory"
        | "channel.cancel"
        | "channel.connect"
        | "channel.events"
        | "channel.list"
        | "channel.messages"
        | "channel.remove"
        | "channel.reply"
        | "feed.guesses"
        | "outbound.list"
        | "outbound.settle"
        | "project.context"
        | "project.files"
        | "project.put_file"
        | "project.read_file"
        | "project.remove_file"
        | "race.auto_pick"
        | "race.pick"
        | "race.start"
        | "race.unpick"
        | "result.judge"
        | "review.start"
        | "run.retry"
        | "session.continue"
        | "session.exec"
        | "session.link"
        | "session.recent"
        | "session.resume"
        | "talk.allow"
        | "talk.end"
        | "talk.list"
        | "work_item.allow"
        | "work_item.approve"
        | "work_item.cancel"
        | "work_item.complete"
        | "work_item.copy"
        | "work_item.create"
        | "work_item.deliver"
        | "work_item.edit"
        | "work_item.end"
        | "work_item.failures"
        | "work_item.follow_pull"
        | "work_item.lead"
        | "work_item.look"
        | "work_item.note_failure"
        | "work_item.run_again"
        | "work_item.promote"
        | "work_item.resume"
        | "work_item.schedule"
        | "work_item.submit"
        | "work_item.submitted"
        | "work_item.unwatch"
        | "work_item.update" => (AutomationManage, About::Space),
        "plugin.allow" | "plugin.bind" | "plugin.calls" | "plugin.clear" | "plugin.decide"
        | "plugin.disallow" | "plugin.flows" | "plugin.follow" | "plugin.hook" | "plugin.hooks"
        | "plugin.kept" | "plugin.list" | "plugin.look" | "plugin.off" | "plugin.on"
        | "plugin.refuse" | "plugin.remove" | "plugin.requests" | "plugin.restore"
        | "plugin.unbind" | "plugin.unhook" | "plugin.update" => (PluginManage, About::Space),
        "agent.export_native"
        | "agent.import_native"
        | "corpus.export"
        | "daemon.db_backup"
        | "daemon.db_verify"
        | "daemon.start"
        | "daemon.stop"
        | "project.harness_env"
        | "protocol.list"
        | "protocol.restore"
        | "protocol.stop"
        | "protocol.use"
        | "protocol.withdraw"
        | "provider.check"
        | "relay.collect"
        | "relay.login"
        | "relay.logout"
        | "relay.status"
        | "session.move"
        | "space.address"
        | "space.set_relay"
        | "telemetry.preview"
        | "telemetry.set"
        | "telemetry.status"
        | "telemetry.told"
        | "update.approve"
        | "update.check"
        | "update.prepare"
        | "update.set"
        | "update.status"
        | "update.told"
        | "tools.add"
        | "tools.approve"
        | "tools.list"
        | "tools.look"
        | "tools.remove"
        | "worker.drain"
        | "worker.list"
        | "worker.remove"
        | "worker.update" => (SystemControl, About::Space),
        "agent.purge" | "bot.erase_file" | "diary.erase_event" | "project.erase_file" => {
            (HistoryPurge, About::Space)
        }
        _ => return None,
    })
}

/// What may be done in a Space that is held: nothing that goes on with it. A device can still be
/// kept out.
fn harmless(method: &str) -> bool {
    matches!(
        method,
        "session.ping"
            | "daemon.status"
            | "daemon.start"
            | "daemon.stop"
            | "daemon.drain"
            | "daemon.db_backup"
            | "daemon.db_verify"
            | "provider.list"
            | "device.list"
            | "relay.status"
            | "telemetry.preview"
            | "telemetry.set"
            | "telemetry.status"
            | "update.set"
            | "update.status"
            | "worker.list"
            | "device.revoke"
            | "session.list"
            | "bot.list"
            | "bot.files"
            | "bot.memory"
            | "estop.status"
            | "agent.queue_list"
            | "agent.holder"
            | "usage.get"
            | "trace.inspect"
            | "debug.replay"
            | "diary.search"
            | "checkpoint.list"
            | "workspace.list_files"
            | "workspace.open_file"
            | "work_item.board"
            | "race.get"
            | "review.get"
            | "work_item.failures"
            | "result.list"
            | "gate.list"
            | "feed.list"
            | "attention.get"
            | "push.status"
            | "account.list"
            | "feed.guesses"
            | "channel.list"
            | "tools.list"
            | "protocol.list"
            | "protocol.withdraw"
            | "plugin.list"
            | "plugin.calls"
            | "plugin.flows"
            | "plugin.hooks"
            | "plugin.requests"
            | "plugin.kept"
            | "plugin.panels"
            | "channel.messages"
            | "channel.events"
            | "project.context"
            | "project.files"
            | "project.read_file"
            | "project.list"
            | "project.inspect"
            | "checkpoint.diff"
            | "outbound.list"
            | "talk.list"
            | "work_item.goals"
            | "session.outcomes"
            | "work_item.submitted"
            | "session.recent"
            | "panel.list"
            | "panel.draft"
            | "tool.list"
            | "file.open"
            | "workspace.inspect_hooks"
            | "workspace.previews"
    ) || of_a_copy(method).is_some()
}

/// What can be asked about a Session in copied history, and the parameter that names it.
fn of_a_copy(method: &str) -> Option<&'static str> {
    match method {
        "session.attach" | "agent.get" => Some("target"),
        "diary.read" | "diary.event_payload" | "diary.event_body" => Some("session_id"),
        _ => None,
    }
}

fn is_held(held: &Held) -> SeiError {
    let message = match held {
        Held::Moved(_) => "this Space goes on on another machine; here it can only be read",
        Held::Leaving => {
            "this Space is on its way to another machine, so here it can only be read. \
             `sei space complete` ends that, with the text from there"
        }
        Held::Copy => {
            "this is a copy or an older state of a Space. What happened after it is not known \
             here, so it can only be read"
        }
    };
    error(ErrorCode::SchemaReadOnly, message)
}

/// Whether a method has a Session run something, now or once its queue goes on, or acts on a
/// terminal, where anything can be run. All that sets up work or changes the machine counts.
fn runs(method: &str, permission: Permission) -> bool {
    use Permission::*;
    matches!(
        permission,
        WorkspaceManage | AutomationManage | PluginManage | SystemControl
    ) || matches!(
        method,
        "agent.send"
            | "agent.steer"
            | "agent.queue_resume"
            | "agent.queue_move"
            | "agent.queue_send"
            | "agent.switch_provider"
            | "agent.ask"
            | "surface.open"
            | "surface.resize"
            | "surface.close"
    )
}

/// Refuse what nobody would look at. Somebody who misspells an argument would get something else
/// than they meant, and not hear of it.
fn knows(params: &Value, known: &[&str]) -> Result<(), SeiError> {
    let given = params.as_object().into_iter().flatten();
    let mut other = given.filter(|(name, value)| !value.is_null() && !known.contains(&&***name));
    match other.next() {
        None => Ok(()),
        Some((name, _)) => Err(error(
            ErrorCode::InvalidParams,
            &format!(
                "there is no argument {name}; there are {}",
                known.join(", ")
            ),
        )),
    }
}

/// Whether a device and all that let it in have this right for anything at all.
fn somewhere(chain: &[Vec<sei_types::schema::DeviceGrant>], permission: Permission) -> bool {
    let has = |grants: &Vec<sei_types::schema::DeviceGrant>| {
        grants.iter().any(|grant| grant.permission == permission)
    };
    !chain.is_empty() && chain.iter().all(has)
}

/// Let one request in, with the store as its caller may use it.
async fn view(
    shared: &Arc<Shared>,
    caller: Caller,
    method: &str,
    params: &mut Value,
) -> Result<View, SeiError> {
    use sei_store::{DeviceStore, QueueStore};
    let view = |store| View {
        shared: shared.clone(),
        store,
        caller,
    };
    if let Some(held) = shared.held.as_ref().filter(|_| !harmless(method)) {
        return Err(is_held(held));
    }
    let Caller::Device(device) = caller else {
        if !shared.copied.is_empty()
            && let Some(name) = of_a_copy(method)
            && let Some(session) = (params[name].as_str()).and_then(|id| id.parse().ok())
            && let Some(copy) = copy_with(shared, session).await?
        {
            // Nothing in it runs, and `sei -c` could not go on with it.
            params["follow"] = json!(false);
            return Ok(view(copy));
        }
        return Ok(view(shared.store.clone()));
    };
    let forbidden = |message: &str| error(ErrorCode::ScopeForbidden, message);
    let (permission, about) = remote_right(method).ok_or_else(|| {
        forbidden("this can only be done on the Space's own machine, not from a paired device")
    })?;
    // Neither its folders nor its environment mean anything here.
    if let Some(params) = params.as_object_mut() {
        params.remove("cwd");
        params.remove("interactive");
    }
    if params["pass_env"]
        .as_array()
        .is_some_and(|names| !names.is_empty())
        || (method == "agent.fork" && params["code"] == true)
    {
        return Err(forbidden(
            "this uses credentials or folders of the Space's own machine, so it is only done there",
        ));
    }
    let about = match about {
        // Without a Session it is about all of them.
        About::Session(key)
            if params[key].is_null() && matches!(method, "diary.search" | "usage.get") =>
        {
            About::Space
        }
        about => about,
    };
    let target = match about {
        About::Each => {
            // Refuses a device without any access left. What it asks about is checked one by one.
            shared.store.readable(device, Vec::new()).await?;
            let access = shared.store.access(device).await?.unwrap_or_default();
            if !somewhere(&access, permission) {
                return Err(forbidden("this device may not do that anywhere"));
            }
            return Ok(view(shared.store.clone()));
        }
        About::Space => GrantTarget::Space(shared.store.space_id().await?),
        About::Session(key) => {
            let target = params[key].as_str().unwrap_or_default().to_owned();
            let id = match (target.parse::<AgentId>().map(SessionId::from)).or(target.parse()) {
                Ok(id) => id,
                Err(_) if target.is_empty() => {
                    return Err(error(
                        ErrorCode::InvalidParams,
                        &format!("{key} is required"),
                    ));
                }
                // The device hears the same of a name that it may not see as of one that nobody has.
                Err(_) => match listener(&shared.store, &target).await {
                    Ok(found) => found.session_id,
                    Err(_) => NOBODY.parse().expect("a Session ID"),
                },
            };
            // The ID of an Agent does not do where that of a Session is asked for.
            match key {
                "session_id" if target.starts_with("agt_") => {}
                _ => params[key] = json!(id),
            }
            GrantTarget::Agent(id.agent())
        }
        About::Input => {
            let item = (params["queue_item_id"].as_str()).and_then(|id| id.parse().ok());
            let item =
                item.ok_or_else(|| error(ErrorCode::InvalidParams, "a queue item ID is required"))?;
            let found = shared.store.queue_item(item).await;
            // The same as for one it may not see.
            let found = found.map_err(|_| forbidden("this device has no access to that input"))?;
            GrantTarget::Agent(found.session_id.agent())
        }
        About::Workspace => {
            let project = terminal::project(shared, params).await;
            let project = project.map_err(|e| match e.code {
                ErrorCode::InvalidParams => e,
                // The same as for one it may not see.
                _ => forbidden("this device has no access to that workspace"),
            })?;
            GrantTarget::Project(project)
        }
    };
    let runs = runs(method, permission);
    let view = view(shared.store.acting(device, permission, target, runs));
    let named = json!(permission);
    view.still_allowed().await.map_err(|e| match e.code {
        ErrorCode::ScopeForbidden if matches!(about, About::Space) => forbidden(&format!(
            "this device was not given {} for the whole Space. `sei device access` on the \
             Space's machine shows and changes what it may do",
            named.as_str().unwrap_or_default()
        )),
        // The same for a Session that it may read and one that it may not.
        ErrorCode::ScopeForbidden if runs => forbidden(
            "a device with access to only part of this Space may not have a Session run anything, \
             nor use a terminal, because neither is confined to its project yet. It can read, stop \
             and recall",
        ),
        ErrorCode::ScopeForbidden if matches!(about, About::Session(_)) => {
            forbidden("there is no such Session, or this device may not do that with it")
        }
        _ => e,
    })?;
    Ok(view)
}

/// The copied history that has this Session, if the Space itself does not.
async fn copy_with(shared: &Shared, session: SessionId) -> Result<Option<StorePool>, SeiError> {
    for store in std::iter::once(&shared.store).chain(&shared.copied) {
        let sessions = store.list_sessions().await?;
        if sessions.iter().any(|s| s.session_id == session) {
            return Ok((!std::ptr::eq(store, &shared.store)).then(|| store.clone()));
        }
    }
    Ok(None)
}

impl View {
    /// For what does not go through the store: whether its caller may still have it.
    async fn still_allowed(&self) -> Result<(), SeiError> {
        use sei_store::DeviceStore;
        match self.caller {
            Caller::Local(_) => Ok(()),
            Caller::Device(id) => {
                (self.store.readable(id, Vec::new()).await).map_err(|e| match e.code {
                    ErrorCode::ScopeForbidden => error(e.code, "this device may not do that here"),
                    _ => e,
                })?;
                Ok(())
            }
        }
    }
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut Life)) {
        f(&mut self.life.lock().unwrap());
        self.changed.notify_one();
    }

    /// Put this daemon's endpoint back if a successor that gave up had replaced it.
    fn keep_endpoint(&self) {
        let mut ours = self.endpoint.lock().unwrap();
        if uds::endpoint(&self.path).is_ok_and(|now| now == *ours) {
            return;
        }
        let back = uds::take_over(&self.path).and_then(|listener| {
            listener.set_nonblocking(true)?;
            *ours = uds::endpoint(&self.path)?;
            sei_os::net::UnixListener::from_std(listener)
        });
        match back {
            Ok(listener) => {
                *self.relisten.lock().unwrap() = Some(listener);
                self.changed.notify_one();
            }
            Err(e) => crate::log!("sei: the endpoint was not put back: {e}"),
        }
    }
}

/// Whether this version can serve the database at `home`. Reads only.
pub fn check_database(home: &Path) -> Result<(), SeiError> {
    crate::transfer::check_start(home)?;
    Ok(StorePool::inspect(home)?)
}

/// Whether this version can take the Space at `home` over, found out while another one may still
/// serve it.
pub fn check_upgrade(home: &Path) -> Result<(), DaemonError> {
    crate::provider::Config::read(home).map_err(DaemonError::Config)?;
    let scratch = sei_os::fs::below(home, TMP).map_err(DaemonError::Io)?;
    StorePool::rehearse_upgrade(home, &scratch).map_err(DaemonError::Store)
}

pub use updates::{mend, mend_every};

/// End here as a program does that fails, if a test wants that of this very build.
fn crash(ambient: &std::collections::HashMap<String, String>, at: &str) {
    if meant(ambient.get(CRASH).map(String::as_str), at) {
        std::process::exit(99);
    }
}

pub(crate) const CRASH: &str = "SEI_TEST_CRASH";

/// Whether a test wants something of this very build at this point.
pub(crate) fn meant(wanted: Option<&str>, at: &str) -> bool {
    let wanted = wanted.filter(|_| cfg!(debug_assertions));
    wanted.and_then(|wanted| wanted.split_once(' '))
        == crate::programs::own_build().map(|build| (at, build))
        && wanted.is_some()
}

/// Open the store. A successor waits for the daemon before it to let go of the writer lock;
/// meanwhile requests queue at the endpoint.
async fn open(home: &Path, succeeds: bool) -> Result<StorePool, DaemonError> {
    let deadline = tokio::time::Instant::now() + crate::worker::STOP_GRACE * 4;
    loop {
        match StorePool::open(home) {
            Err(sei_store::sqlite::StoreError::WriterActive)
                if succeeds && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(sei_store::sqlite::StoreError::WriterActive) => return Err(DaemonError::Incumbent),
            opened => return opened.map_err(DaemonError::Store),
        }
    }
}

/// Serve the Space at `home` until stopped. `explicit` marks a daemon the user started on purpose.
/// `replaces` is the launch of the daemon this one takes over from, which has agreed to it.
/// `ambient` is the launching environment less the base variables. It stays in memory: only
/// the names an Owner approved for a project reach that project's Worker.
/// `offline` keeps it off the public network, whatever the configuration says. The devices `revoke` are
/// revoked before any device can connect.
pub async fn run(
    home: &Path,
    explicit: bool,
    offline: bool,
    replaces: Option<String>,
    revoke: &[DeviceId],
    ambient: std::collections::HashMap<String, String>,
) -> Result<(), DaemonError> {
    let config = crate::provider::Config::read(home).map_err(DaemonError::Config)?;
    crate::transfer::check_start(home).map_err(DaemonError::Init)?;
    if let Err(e) = crate::programs::enter(home, replaces.as_deref()) {
        return Err(match replaces.is_none() && crate::programs::held(home) {
            true => DaemonError::Incumbent,
            false => DaemonError::Init(e),
        });
    }
    let taken = match &replaces {
        Some(generation) => Some(
            sei_link::local::take_over(home, generation)
                .await
                .map_err(|e| DaemonError::Io(io::Error::other(e.to_string())))?,
        ),
        None => None,
    };
    crash(&ambient, "begun");
    let store = open(home, taken.is_some()).await?;
    crash(&ambient, "opened");
    // Every Space has its `@sei` from the start.
    let begun_ms = telemetry::now_ms();
    let space = store.init_space().await.map_err(DaemonError::Init)?;
    crate::programs::entered(home, &store).map_err(DaemonError::Init)?;
    use sei_store::DeviceStore as _;
    for device in (store.devices().await).map_err(DaemonError::Init)? {
        // Whoever asked is told of one that is not there once this runs.
        if revoke.contains(&device.id) && device.revoked_at.is_none() {
            let done = store.revoke_device(device.id, RevocationReason::ManualRevoke);
            done.await.map_err(DaemonError::Init)?;
        }
    }
    // A direct launch also removes stale Worker records before it empties the temporary folder.
    let home = sei_link::local::prepare_home(home).map_err(DaemonError::Io)?;
    sei_worker::sandbox::share(&home, &config.sandbox.read).map_err(DaemonError::Io)?;
    let held = crate::transfer::held(&home, &store).map_err(DaemonError::Init)?;
    // Turns that their Workers still have go on. Every other one that the previous daemon left
    // running is settled as lost, before anyone can connect.
    let proxying = !config.credentials.is_empty();
    let offline = Arc::new(AtomicBool::new(offline || config.offline));
    let proxy = proxy::Proxy::new(config.credentials.clone(), &ambient, offline.clone())
        .map_err(DaemonError::Io)?;
    if let Err(e) = crate::log::keep(&home, proxy.known(&ambient).await) {
        crate::log!("sei: no log is kept: {e}");
    }
    let keeps = config.accounts.keep_percent;
    store.set_accounts(proxy.lanes(), (keeps > 0).then_some(keeps.min(100)));
    let mut joined = Vec::new();
    let secs = |name: &str, usual: Duration| {
        (ambient.get(name).and_then(|s| s.parse().ok())).map_or(usual, Duration::from_secs)
    };
    let window = secs("SEI_ORPHAN_SECS", sei_worker::link::WINDOW);
    let floor = ambient.get(FLOOR).cloned();
    let hosts = Arc::<crate::remote::Hosts>::default();
    for (mut loaded, leases) in crate::worker::rejoin(&home, &hosts, window * 5).await {
        let of = loaded.runtime.session.session_id;
        loaded.runtime.leases = proxy.resume(of.agent(), loaded.runtime.project, leases);
        match serde_json::from_value::<Kept>(loaded.runtime.context.clone()) {
            Ok(kept) => joined.push((loaded, kept)),
            Err(e) => {
                crate::log!("sei: a Worker's turn was not taken over: {e}");
                loaded.runtime.shutdown().await;
            }
        }
    }
    let turns: Vec<_> = (joined.iter())
        .map(|(loaded, _)| loaded.runtime.session.physical_session_id)
        .collect();
    let generation = ulid::Ulid::generate().to_string();
    {
        use sei_store::HostStore;
        // Each says so itself when it connects.
        store.host_down(None).await.map_err(DaemonError::Init)?;
    }
    // How the turns in a copy ended is not known here.
    if !matches!(held, Some(Held::Copy)) {
        use sei_store::TaskStore;
        let broken = (store.recover_steps(&generation, &turns).await).map_err(DaemonError::Init)?;
        sei_store::PluginStore::lose_plugin_calls(&store)
            .await
            .map_err(DaemonError::Init)?;
        for (loaded, _) in joined.extract_if(.., |(loaded, _)| {
            broken.contains(&loaded.runtime.session.physical_session_id)
        }) {
            loaded.runtime.shutdown().await;
        }
        store
            .reconcile_sessions(&turns)
            .await
            .map_err(DaemonError::Init)?;
    }
    // Nobody reads yet, so this usually finishes at once. A large Space goes on with it while the
    // daemon answers already: what was purged is out of reach since it was confirmed.
    let _ = tokio::time::timeout(Duration::from_secs(2), finish_purges(&home, &store)).await;
    // This daemon alone holds the Space now, so what no Worker uses was left by a dead one.
    let scratch = sei_os::fs::below(&home, TMP).map_err(DaemonError::Io)?;
    for file in std::fs::read_dir(scratch).into_iter().flatten().flatten() {
        let path = file.path();
        if joined.iter().any(|(l, _)| l.runtime.tmp() == Some(&path)) {
            continue;
        }
        let cleared = sei_worker::process::clear(&path).await;
        if let Err(e) = cleared.or_else(|_| std::fs::remove_file(&path)) {
            crate::log!("sei: old temporary files were not removed: {e}");
        }
    }
    let listener = match taken {
        Some(listener) => listener,
        None => match uds::publish(&home) {
            Ok(listener) => listener,
            Err(uds::PublishError::Incumbent) => return Err(DaemonError::Incumbent),
            Err(uds::PublishError::Io(e)) => return Err(DaemonError::Io(e)),
        },
    };
    let endpoint = uds::endpoint(&home).map_err(DaemonError::Io)?;
    listener.set_nonblocking(true).map_err(DaemonError::Io)?;
    let mut listener = sei_os::net::UnixListener::from_std(listener).map_err(DaemonError::Io)?;
    let (dev, ino) = sei_os::fs::id(&home).map_err(DaemonError::Io)?;
    let idle = secs("SEI_IDLE_UNLOAD_SECS", sei_worker::session::IDLE);
    let days = config.archive_after_days.map_or(30, |days| days.get());
    let archive_after = secs("SEI_ARCHIVE_SECS", DAY * days);
    let (admitted, mut devices) = tokio::sync::mpsc::unbounded_channel();
    let mut network = network::Network::new(&config, admitted);
    let loopback = cfg!(debug_assertions) && ambient.contains_key("SEI_TEST_LOOPBACK");
    let official = ambient.get("SEI_TEST_OFFICIAL").filter(|_| loopback);
    if let Some((service, relay)) = official.and_then(|both| both.split_once(' ')) {
        network.service = service.into();
        network.official = relay.split(' ').map(Into::into).collect();
    }
    let stun = ambient.get("SEI_TEST_STUN").filter(|_| loopback);
    network.stun = stun.map(Into::into);
    network.behind = secs("SEI_OLD_RELAY_SECS", network.behind);
    let page = ambient.get("SEI_TEST_WEB_PAGE").filter(|_| loopback);
    network.page = page.map(Into::into);
    let push = (config.push.as_ref())
        .map(|of| push::Push::new(&of.gateway, offline.clone(), loopback))
        .transpose()
        .map_err(DaemonError::Io)?;
    let mut workspaces = crate::workspace::Workspaces::new(home.clone(), store.clone());
    workspaces.terminals.window = window;
    // Looked at before anybody can connect: a daemon that has nothing to wake leaves with its
    // first client, and one that has does not.
    let (left, next) = match held {
        None => tasks::left(&store).await.map_err(DaemonError::Init)?,
        Some(_) => Default::default(),
    };
    let looks = match held {
        None => {
            let races = sei_store::RaceStore::races_due(&store).await;
            let reviews = sei_store::ReviewStore::reviews_due(&store).await;
            !races.map_err(DaemonError::Init)?.is_empty()
                || !reviews.map_err(DaemonError::Init)?.is_empty()
                || checks::left(&store).await.map_err(DaemonError::Init)?
        }
        Some(_) => false,
    };
    let copied = crate::transfer::histories(&home);
    let telemetry = telemetry::Telemetry::new(&home, &store, &copied, &ambient, begun_ms);
    let updates = updates::Updates::new(
        &home,
        Some(&store),
        &ambient,
        offline.clone(),
        held.is_some(),
    );
    let updates = Arc::new(updates.map_err(DaemonError::Init)?);
    let shared = Arc::new(Shared {
        life: Mutex::new(Life {
            resident: explicit,
            resting: !left.is_empty() || next.is_some() || looks,
            ..Life::default()
        }),
        changed: Notify::new(),
        leaving: Default::default(),
        seen: Default::default(),
        brake: Default::default(),
        closing: Default::default(),
        stops: Default::default(),
        folder: Default::default(),
        endpoint: Mutex::new(endpoint),
        relisten: Mutex::default(),
        generation,
        home: json!({ "dev": dev, "ino": ino }),
        path: home.clone(),
        hosts,
        store: store.clone(),
        host: space.host_id,
        trust: tokio::sync::Mutex::new(()),
        providers: crate::provider::Providers::new(home.clone(), offline),
        context_limit: config.context_limit_tokens.map(i64::from),
        derived: crate::derived::Derived::new(
            store.clone(),
            config.time_zone.unwrap_or_else(crate::derived::system_zone),
        ),
        workspaces,
        checkpoints: crate::checkpoint::Checkpoints::new(
            home.clone(),
            store.clone(),
            space.host_id,
        ),
        unclean: Default::default(),
        slots: Default::default(),
        idle,
        archive_after,
        turn_limits: config.turn_limits,
        daily: config.api_usd_per_day,
        window,
        turns: Mutex::default(),
        live: crate::live::Registry::default(),
        looks: Mutex::default(),
        asked: Mutex::default(),
        reviewers: config.review,
        feed: config.feed,
        races: Mutex::default(),
        comparing: Arc::default(),
        alarm: Notify::new(),
        queues: Default::default(),
        drafts: Default::default(),
        ambient,
        recent: Mutex::default(),
        network,
        push,
        proxy,
        channels: Default::default(),
        loans: Default::default(),
        parts: Default::default(),
        files: Default::default(),
        typing: Default::default(),
        lasting: Default::default(),
        tools: Default::default(),
        plugins: Default::default(),
        protocols: Default::default(),
        flows: Default::default(),
        guards: Default::default(),
        requests: Default::default(),
        trying: Default::default(),
        webhooks: config.webhooks,
        funnel: config.funnel,
        observe: config.observe,
        telemetry,
        updates,
        held,
        copied,
    });
    let sent = observe::prepare(&shared).await?;
    // Started by hand or by the system, with an output that somebody reads or keeps.
    if explicit && let Some(notice) = shared.telemetry.notice(&shared) {
        eprintln!("{notice}");
        (shared.telemetry.told(&shared)).map_err(DaemonError::Init)?;
    }
    if explicit && let Some(notice) = shared.updates.notice() {
        eprintln!("{notice}");
        (shared.updates.told()).map_err(DaemonError::Init)?;
    }
    let remote = network::wanted(&shared).await.map_err(DaemonError::Init)?;
    let channels = channels::wanted(&shared).await.map_err(DaemonError::Init)?;
    shared.update(|life| (life.remote, life.channels) = (remote, channels));
    // Nobody can create a workspace yet, so every directory without a record was left behind.
    if shared.held.is_none()
        && let Err(e) = deliveries::recover(&shared).await
    {
        crate::log!("sei: earlier deliveries were not looked up: {}", e.message);
    }
    if let Err(e) = shared.workspaces.quarantine_orphans().await {
        crate::log!("sei: leftover worktrees were not listed: {}", e.message);
    }
    let held = estop::at_work(&shared).await.map_err(DaemonError::Init)?;
    for (loaded, kept) in joined {
        let held = held.contains(&loaded.runtime.session.session_id.agent());
        adopt(&shared, loaded, kept, held)
            .await
            .map_err(DaemonError::Init)?;
    }
    if shared.held.is_none() {
        lose_commands(&shared, None, shared.slots.keys()).await;
        (shared.workspaces.terminals.adopt().await).map_err(DaemonError::Init)?;
        let (_, _logged) = estop::enforce(&shared).await.map_err(DaemonError::Init)?;
    }
    let mut terminals = shared.workspaces.terminals.count.subscribe();
    let mut terminate = sei_os::signal::Terminate::new().map_err(DaemonError::Io)?;
    let grace = tokio::time::sleep(FIRST_CLIENT);
    tokio::pin!(grace);
    let sweeping = tokio::spawn(sweep(shared.clone()));
    let braking = tokio::spawn(brake(shared.clone(), floor));
    let looking = tokio::spawn(bot_files::watch(shared.clone()));
    let observing = tokio::spawn(observe::run(shared.clone(), sent));
    let telling = tokio::spawn(push::run(shared.clone()));
    let counting = tokio::spawn(telemetry::run(shared.clone()));
    let renewing = tokio::spawn(updates::run(shared.clone()));
    let waking = tokio::spawn(tasks::wake(shared.clone(), left));
    let tests = shared.ambient.contains_key("SEI_TEST_PROTOCOLS");
    (shared.protocols.start(&shared.path, tests).await).map_err(DaemonError::Io)?;
    let mut reachable = tokio::spawn(peers::run(shared.clone()));
    let requests = match proxying {
        true => Some(proxy::listen(&home).map_err(DaemonError::Io)?),
        false => None,
    };
    let mut connections = tokio::task::JoinSet::new();
    // Dropped with everything under way in it when the daemon ends.
    let mut proxied = tokio::task::JoinSet::new();
    proxied.spawn(proxy::run(shared.clone(), requests));
    loop {
        tokio::select! {
            accepted = uds::accept(&listener) => {
                // Only this user's come this far.
                if let Ok(Some(stream)) = accepted {
                    let caller = Caller::Local(sei_store::sqlite::local_user());
                    connections.spawn(serve(stream, shared.clone(), caller));
                }
            }
            Some((stream, device)) = devices.recv() => {
                connections.spawn(serve(stream, shared.clone(), Caller::Device(device)));
            }
            _ = shared.changed.notified() => {}
            _ = terminals.changed() => {}
            // Once over, it would be ready again on every pass.
            _ = &mut grace, if !grace.is_elapsed() => shared.update(|life| life.seen_client = true),
            () = terminate.recv() => shared.update(|life| life.phase = Phase::Stopping),
            Some(_) = connections.join_next() => {}
        }
        if let Some(back) = shared.relisten.lock().unwrap().take() {
            listener = back;
        }
        let mut life = shared.life.lock().unwrap();
        life.stop_if_unused(*terminals.borrow());
        if life.phase == Phase::Stopping {
            break;
        }
    }
    // Refuse new connections, answer who waits on the open ones, then flush the single writer.
    drop(listener);
    let leaving = *shared.leaving.borrow();
    // Without a successor, Workers never outlive the daemon that stops, and repository services
    // never do. A cancelled turn keeps what it streamed, stops its harness and settles before the
    // store closes. A turn left to the successor is only let go of, between two of its requests.
    sweeping.abort();
    braking.abort();
    looking.abort();
    observing.abort();
    let _ = observing.await;
    telling.abort();
    counting.abort();
    renewing.abort();
    waking.abort();
    let settled = tokio::time::timeout(crate::worker::STOP_GRACE * 2, async {
        loop {
            // A queued input may just have started another one.
            for turn in shared.live.lock().unwrap().values() {
                if !leaving {
                    turn.stop();
                    turn.hold.send_replace(false);
                }
            }
            let mut turns = std::mem::take(&mut *shared.turns.lock().unwrap());
            if turns.is_empty() {
                break;
            }
            while turns.join_next().await.is_some() {}
        }
    })
    .await
    .is_ok();
    // Whoever watched a turn is told how it ended or where it went on. A client that only lost
    // its connection would start the next daemon.
    shared.queues.send_replace(());
    let told = async {
        while shared.life.lock().unwrap().watching > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(1), told).await;
    shared.closing.send_replace(true);
    let told = async { while connections.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(Duration::from_secs(1), told).await;
    connections.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), channels::stop_all(&shared)).await;
    tools::stop_all(&shared).await;
    plugins::stop_all(&shared).await;
    // What devices were told last still has to get out, and then that this one leaves: who does not hear
    // that goes on waiting for it, also when the next one is there.
    let farewell = peers::LEAVING + Duration::from_secs(1);
    if tokio::time::timeout(farewell, &mut reachable)
        .await
        .is_err()
    {
        reachable.abort();
    }
    if leaving {
        for session in shared.slots.keys() {
            if let Some(mut lease) = shared.slots.try_acquire(&session)
                && (lease.loaded().as_ref()).is_some_and(|l| l.hold.count() > 0)
                && let Some(loaded) = lease.loaded().take()
            {
                loaded.runtime.leave();
            }
        }
    }
    release(&shared, |_| true).await;
    shared.workspaces.running.stop_all().await;
    if !leaving {
        observe::last(&shared).await;
        if let Err(e) = shared.workspaces.terminals.stop(|_| true).await {
            crate::log!("sei: {}", e.message);
        }
    }
    shared.workspaces.terminals.leave();
    drop(store);
    // The public endpoint is left in place. A successor replaces it; it is never unlinked here.
    if !settled || shared.unclean.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(DaemonError::Cleanup);
    }
    Ok(())
}

/// What the next daemon needs, besides the Session, to go on with a turn.
#[derive(serde::Deserialize)]
struct Kept {
    request: sei_types::id::PhysicalSessionId,
    foreground: bool,
    place: Place,
    gate: Option<crate::verify::Gate>,
    candidate: Option<sei_types::id::CheckpointId>,
}

/// How long the client of a foreground turn may take to come back after a change of daemon, if
/// a Worker may be alone for that long.
const RETURN: Duration = Duration::from_secs(10);

/// Go on with what a Worker from an earlier daemon does.
/// One that an emergency stop still holds stays suspended.
async fn adopt(
    shared: &Arc<Shared>,
    loaded: Loaded,
    kept: Kept,
    held: bool,
) -> Result<(), SeiError> {
    use sei_store::QueueStore;
    let session = loaded.runtime.session.clone();
    let id = session.session_id;
    let running = shared.store.progress(id.agent()).await?;
    // The daemon before this one may have died right after its plugin was taken away.
    let gone = match &loaded.runtime.engine {
        Some(engine) => !plugins::stands(shared, engine).await?,
        None => false,
    };
    let hold = shared.hold(&kept.place)?;
    if running.is_none_or(|now| now.turn != session.physical_session_id) {
        // Its turn is settled. Only work that went on after it is worth keeping.
        if loaded.hold.count() == 0 || gone {
            unload(shared, loaded).await;
        } else {
            loaded.hold.keep(hold);
            *shared.slots.acquire(id.agent()).await.loaded() = Some(loaded);
        }
        return Ok(());
    }
    let turn = crate::live::Turn::new(id.agent(), kept.request, kept.foreground);
    (turn.engine.lock().unwrap()).clone_from(&loaded.runtime.engine);
    if gone {
        turn.stop();
    }
    match held {
        true => estop::hold(&turn),
        false => loaded.runtime.thaw().await,
    }
    if let Ok(tools) = serde_json::from_value(loaded.runtime.tools.clone()) {
        *turn.tools.lock().unwrap() = tools;
    }
    let mut lease = shared.slots.acquire(id.agent()).await;
    *lease.loaded() = Some(loaded);
    let mut gate = kept.gate;
    if let Some(gate) = &mut gate {
        let asked = json!({ "pass_env": kept.place.requested });
        if let Ok((_, redactor)) = approved_env(shared, kept.place.project, &asked).await {
            gate.redactor = redactor;
        }
    }
    let launch = Launch {
        session,
        prompt: String::new(),
        hold,
        gate,
        place: kept.place,
        joined: Some((lease, kept.candidate)),
    };
    start_turn(shared, launch, turn.clone());
    if turn.foreground {
        let wait = RETURN.min(shared.window);
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            if !turn.followed() {
                turn.stop();
            }
        });
    }
    Ok(())
}

/// Answer one connection. `caller` comes from the kernel or a proven key; nothing a client says
/// about itself counts.
async fn serve(mut stream: UnixStream, shared: Arc<Shared>, caller: Caller) {
    let mut start = [0; 4];
    let first = async {
        tokio::io::AsyncReadExt::read_exact(&mut stream, &mut start).await?;
        if interaction::starts(start[0]) {
            return Ok(None);
        }
        let mut whole = tokio::io::AsyncReadExt::chain(&start[..], &mut stream);
        frame::read(&mut whole).await.map(Some)
    };
    let first: Result<io::Result<_>, _> = tokio::time::timeout(HELLO, first).await;
    if let Ok(Ok(None)) = first {
        let (read, write) = stream.into_split();
        let read = tokio::io::AsyncReadExt::chain(io::Cursor::new(start), read);
        interaction::serve(tokio::io::join(read, write), shared, caller).await;
        return;
    }
    let Ok(Ok(Some(Some(Envelope::Request {
        id, method, params, ..
    })))) = first
    else {
        return;
    };
    if method == "daemon.yield" && matches!(caller, Caller::Local(_)) {
        yielded(&mut stream, &shared, id, &params).await;
        return;
    }
    if method != "session.hello" {
        let _ = reply(
            &mut stream,
            id,
            Err(error(ErrorCode::Unauthorized, "send session.hello first")),
        )
        .await;
        return;
    }
    if let Err(e) = sei_link::rpc::admits(&params) {
        let _ = reply(&mut stream, id, Err(e)).await;
        return;
    }
    // Being paired keeps the daemon up for a device, whether it is connected or not.
    let keep_alive =
        params["keep_alive"].as_bool().unwrap_or(false) && matches!(caller, Caller::Local(_));
    let admitted = {
        let mut life = shared.life.lock().unwrap();
        let open = life.phase < Phase::Closed;
        if open && keep_alive {
            life.clients += 1;
            life.seen_client = true;
        }
        open
    };
    if !admitted {
        let _ = reply(&mut stream, id, Err(shutting_down())).await;
        return;
    }
    let _guard = keep_alive.then(|| Departure(shared.clone()));
    // Somebody outside of this process gets at it, and it serves: only that shows that it works.
    if matches!(caller, Caller::Local(_)) && !shared.seen.load(std::sync::atomic::Ordering::Relaxed)
    {
        crash(&shared.ambient, "seen");
        match crate::handover::over(&shared.path) {
            Ok(()) => shared
                .seen
                .store(true, std::sync::atomic::Ordering::Relaxed),
            Err(e) => crate::log!("sei: the change of version is not written down as over: {e}"),
        }
    }
    if params["telemetry"] == false {
        shared.telemetry.unwanted();
    }
    let by_person = params["automation"] != true;
    let space = match sei_store::DeviceStore::space_id(&shared.store).await {
        Ok(space) => space,
        Err(e) => {
            let _ = reply(&mut stream, id, Err(e)).await;
            return;
        }
    };
    let mut ready = json!({
        "protocol_version": PROTOCOL_VERSION,
        "daemon_version": env!("CARGO_PKG_VERSION"),
        "launch_generation": shared.generation,
        "home": shared.home,
        "space_id": space,
        "server_capabilities": [sei_link::rpc::STOP_TURN],
    });
    if let (Caller::Local(_), Some(notice)) = (caller, shared.telemetry.notice(&shared)) {
        ready["telemetry_notice"] = json!(notice);
    }
    if let (Caller::Local(_), Some(notice)) = (caller, shared.updates.notice()) {
        ready["update_notice"] = json!(notice);
    }
    let ready = match caller {
        Caller::Local(_) => Ok(ready),
        Caller::Device(device) => network::greeting(&shared, device).await.map(|more| {
            for (key, value) in more.as_object().into_iter().flatten() {
                ready[key] = value.clone();
            }
            ready
        }),
    };
    if reply(&mut stream, id, ready).await.is_err() {
        return;
    }
    let mut closing = shared.closing.subscribe();
    loop {
        let asked = tokio::select! {
            biased;
            asked = frame::read(&mut stream) => asked,
            () = async { let _ = closing.wait_for(|c| *c).await; } => {
                // It names no request: whatever this client still sends was not run.
                let _ = reply(&mut stream, String::new(), Err(shutting_down())).await;
                return;
            }
        };
        let Ok(Some(Envelope::Request {
            id,
            method,
            mut params,
            idempotency_key,
            ..
        })) = asked
        else {
            return;
        };
        let idempotency_key = own_id(caller, &method, idempotency_key);
        // Watching changes nothing, so it holds nothing up.
        let watching = matches!(
            method.as_str(),
            "session.attach"
                | "diary.event_body"
                | "surface.attach"
                | "surface.follow"
                | "agent.ask"
                | "feed.watch"
                | "relay.collect"
        ) || params["wait"] == true;
        let admitted = match admit(&shared, &method) {
            Ok(request) => {
                (view(&shared, caller, &method, &mut params).await).map(|v| (request, v))
            }
            Err(e) => Err(e),
        };
        let (mut request, view) = match admitted {
            Ok((mut request, view)) => {
                if watching {
                    request.watch();
                }
                (request, view)
            }
            Err(e) => {
                if reply(&mut stream, id, Err(e)).await.is_err() {
                    return;
                }
                continue;
            }
        };
        request.by = by_person.then_some(caller);
        let streamed = match method.as_str() {
            "daemon.drain" => Some(drain(&mut stream, &shared, id.clone(), &params).await),
            "session.exec" | "session.resume" | "work_item.run_again" | "run.retry" => Some(
                exec_turn(
                    &mut stream,
                    &shared,
                    id.clone(),
                    &method,
                    params.clone(),
                    idempotency_key.clone(),
                    &mut request,
                )
                .await,
            ),
            "session.attach" => Some(attach(&mut stream, &view, id.clone(), &params).await),
            "web.open" => Some(web::open(&mut stream, &view, id.clone(), &params).await),
            "feed.watch" => Some(notices::watch(&mut stream, &view, id.clone(), &params).await),
            "plugin.call" => Some(plugins::call(&mut stream, &shared, id.clone(), &params).await),
            "agent.ask" => Some(aside::ask(&mut stream, &view, id.clone(), &params).await),
            "diary.event_body" => Some(body(&mut stream, &view, id.clone(), &params).await),
            "surface.follow" => {
                Some(terminal::follow(&mut stream, &view, id.clone(), &params).await)
            }
            "surface.attach" => {
                terminal::attach(&mut stream, &view, id, &params).await;
                return;
            }
            "agent.queue_list" if params["wait"] == true => {
                Some(queue::wait(&mut stream, &view, id.clone(), &params).await)
            }
            _ => None,
        };
        match streamed {
            Some(true) => continue,
            Some(false) => return,
            None => {}
        }
        let before = match by_person {
            true => telemetry::before(&shared, &method, &params).await,
            false => Value::Null,
        };
        let result = carry_out(&view, &method, &params, idempotency_key.clone()).await;
        if by_person {
            let asked = (method.as_str(), &params, idempotency_key.as_deref());
            telemetry::saw(&shared, caller, asked, result.as_ref(), &before);
        }
        let stop = method == "daemon.stop" && result.is_ok();
        if reply(&mut stream, id, result).await.is_err() {
            return;
        }
        if stop {
            shared.update(|life| life.phase = Phase::Stopping);
        }
    }
}

/// A request being carried out, counted until it is done.
struct Request {
    shared: Arc<Shared>,
    watching: bool,
    /// Who asked for it, unless an agent did.
    by: Option<Caller>,
}

impl Request {
    /// From now on it only watches a turn.
    fn watch(&mut self) {
        if !std::mem::replace(&mut self.watching, true) {
            let mut life = self.shared.life.lock().unwrap();
            life.requests -= 1;
            life.watching += 1;
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        let mut life = self.shared.life.lock().unwrap();
        match self.watching {
            true => life.watching -= 1,
            false => life.requests -= 1,
        }
    }
}

fn admit(shared: &Arc<Shared>, method: &str) -> Result<Request, SeiError> {
    let mut life = shared.life.lock().unwrap();
    match life.phase {
        Phase::Closed | Phase::Stopping => {
            return Err(shutting_down());
        }
        Phase::Draining
            if matches!(
                method,
                "session.exec"
                    | "session.resume"
                    | "work_item.run_again"
                    | "run.retry"
                    | "race.start"
                    | "agent.ask"
            ) =>
        {
            return Err(draining());
        }
        _ => {}
    }
    life.requests += 1;
    Ok(Request {
        shared: shared.clone(),
        watching: false,
        by: None,
    })
}

/// How long commands under way may take once an upgrade refuses new ones.
const FINISH: Duration = Duration::from_secs(5);

fn draining() -> SeiError {
    error(
        ErrorCode::DaemonDraining,
        "an upgrade is under way, so no new turn starts now; \
         try again soon, or let the input wait with `sei session send`",
    )
}

/// Nothing is wrong with what was asked for: this daemon, or the next one, does it later.
fn put_off(e: &SeiError) -> bool {
    matches!(
        e.code,
        ErrorCode::DaemonDraining | ErrorCode::DaemonShuttingDown
    )
}

/// Something goes out of this machine as long as this is there.
struct Outward(Arc<Shared>);

impl Drop for Outward {
    fn drop(&mut self) {
        self.0.update(|life| life.outward -= 1);
    }
}

/// Wait until something may be sent. Nothing is any more once a successor is about to take over, since
/// that one could not tell whether it arrived. `None`: this daemon leaves, and the next one sends it.
async fn outward(shared: &Arc<Shared>) -> Option<Outward> {
    loop {
        {
            let mut life = shared.life.lock().unwrap();
            match life.phase {
                Phase::Serving | Phase::Draining => {
                    life.outward += 1;
                    return Some(Outward(shared.clone()));
                }
                Phase::Stopping => return None,
                Phase::Closed => {}
            }
        }
        // shortcut: polls, because this lasts for some seconds at most and hardly ever happens.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn shutting_down() -> SeiError {
    error(ErrorCode::DaemonShuttingDown, "the daemon is shutting down")
}

/// Wait until this daemon stops, and say so to whoever only waits: the next one can be asked if it
/// took over, and else none is to be started for that.
async fn stopping(shared: &Shared) -> SeiError {
    let mut told = shared.queues.subscribe();
    let stops = |_: &()| shared.life.lock().unwrap().phase == Phase::Stopping;
    let _ = told.wait_for(stops).await;
    match *shared.leaving.borrow() {
        true => moved_on(),
        false => error(ErrorCode::HostUnreachable, "the daemon was stopped"),
    }
}

fn moved_on() -> SeiError {
    error(
        ErrorCode::DaemonShuttingDown,
        "a new version took over; ask it",
    )
}

/// The successor has put its own endpoint in place of this one: leave the Space to it.
async fn yielded(stream: &mut UnixStream, shared: &Shared, id: String, params: &Value) {
    let agreed = params["generation"].as_str() == Some(shared.generation.as_str())
        && shared.life.lock().unwrap().phase == Phase::Closed;
    if !agreed {
        shared.keep_endpoint();
        let why = "this daemon has not agreed to leave";
        let _ = reply(stream, id, Err(error(ErrorCode::Conflict, why))).await;
        return;
    }
    // From here on this version may be needed again, by whoever finds that the next one does not work.
    if let Err(e) = crate::handover::begin(&shared.path, &shared.generation) {
        shared.keep_endpoint();
        let _ = reply(stream, id, Err(e)).await;
        return;
    }
    if reply(stream, id, Ok(json!({}))).await.is_ok() {
        shared.leaving.send_replace(true);
        shared.update(|life| life.phase = Phase::Stopping);
    } else if let Err(e) = crate::handover::over(&shared.path) {
        crate::log!("sei: the change of version is not written down as over: {e}");
    }
}

/// Let what runs end for as long as the caller waits, then close, so that the caller can start a
/// successor. What still runs then goes on under that one. If it cannot, or the caller leaves
/// before the successor is there, everything goes on as before. Returns `false` when the
/// connection is gone.
async fn drain(stream: &mut UnixStream, shared: &Arc<Shared>, id: String, params: &Value) -> bool {
    let refused = {
        let mut life = shared.life.lock().unwrap();
        if params["generation"].as_str() != Some(shared.generation.as_str()) {
            Some("the daemon was restarted; check its status again")
        } else if life.phase != Phase::Serving {
            Some("another upgrade already waits for this daemon")
        } else {
            life.phase = Phase::Draining;
            None
        }
    };
    if let Some(why) = refused {
        return reply(stream, id, Err(error(ErrorCode::Conflict, why)))
            .await
            .is_ok();
    }
    let wait = Duration::from_secs(params["wait_secs"].as_u64().unwrap_or(0));
    // Nobody is there who agreed to lose anything: then time that is over allows nothing more.
    let by_itself = params["by_itself"] == true;
    let deadline = tokio::time::Instant::now() + wait;
    let (read, mut write) = stream.split();
    let result = loop {
        // Counted first: once it is 0 no turn can start, so none can leave work behind unseen.
        let turns = shared.life.lock().unwrap().turns;
        release(shared, |loaded| loaded.hold.count() == 0).await;
        let (mut background, mut pinned) = (0, 0);
        for session in shared.slots.keys() {
            if let Some(mut lease) = shared.slots.try_acquire(&session)
                && let Some(loaded) = lease.loaded()
            {
                background += loaded.hold.count();
                pinned += usize::from(loaded.hold.count() > 0 && loaded.runtime.pinned);
            }
        }
        pinned += (shared.live.lock().unwrap().values())
            .filter(|turn| turn.pinned.load(std::sync::atomic::Ordering::Relaxed))
            .count();
        let over = tokio::time::Instant::now() >= deadline;
        let live = shared.live.lock().unwrap().len();
        let requests = {
            let mut life = shared.life.lock().unwrap();
            let done = turns + life.turns + background == 0;
            if by_itself {
                // Beside the turns themselves, which the next version goes on with, only what can end.
                pinned += life.outward + life.turns.max(turns).saturating_sub(live);
            }
            let done = done && (!by_itself || pinned == 0);
            if (done || over && pinned == 0) && life.phase == Phase::Draining {
                life.phase = Phase::Closed;
            }
            // This request is one of them.
            if life.phase == Phase::Closed && life.requests == 1 {
                break Some(Ok(json!({ "launch_generation": shared.generation })));
            }
            life.requests - 1
        };
        if over && pinned > 0 && by_itself {
            break Some(Err(error(
                ErrorCode::Conflict,
                "something runs or is being sent that another version could not go on with",
            )));
        }
        if over && pinned > 0 {
            break Some(Err(error(
                ErrorCode::Conflict,
                &format!(
                    "{pinned} of the turns or background jobs that run cannot go on under another \
                     version, because {}. Nothing was stopped, and this version goes on. `sei \
                     agents` lists what runs; wait longer with `--wait`, or end it with `sei stop`",
                    match cfg!(windows) {
                        true => "on Windows itself they end with the version that started them",
                        false => "this Space's path is too long or cannot be written",
                    }
                ),
            )));
        }
        if tokio::time::Instant::now() >= deadline + FINISH {
            break Some(Err(error(
                ErrorCode::Conflict,
                &format!(
                    "{requests} commands are still being carried out. Nothing was stopped, and \
                     this version goes on; try again when they are done"
                ),
            )));
        }
        // shortcut: polls, because background jobs have no event to wait for; use one if they do.
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
            () = closed(&read) => break None,
        }
    };
    let done = matches!(result, Some(Ok(_)));
    let told = match result {
        Some(result) => reply(&mut write, id, result).await.is_ok(),
        None => false,
    };
    if done && told {
        // The successor speaks for itself, see `yielded`. If it does not come, the caller leaves.
        closed(&read).await;
    }
    let goes_on = {
        let mut life = shared.life.lock().unwrap();
        let goes_on = life.phase < Phase::Stopping;
        if goes_on {
            life.phase = Phase::Serving;
        }
        goes_on
    };
    if goes_on {
        shared.keep_endpoint();
    }
    // What came due meanwhile did not go out.
    shared.alarm.notify_one();
    queue::pump_all(shared).await;
    told && !done
}

/// Accept a turn, then either reply at once (background, or a retried key whose turn is over) or
/// stream its live text and committed facts until it settles. A foreground client that goes away
/// cancels its turn; a background turn goes on. Returns `false` when the connection is gone.
async fn exec_turn(
    stream: &mut UnixStream,
    shared: &Arc<Shared>,
    id: String,
    method: &str,
    params: Value,
    key: Option<String>,
    request: &mut Request,
) -> bool {
    let asked = key.clone();
    let accepted = match method {
        "session.resume" => accept_resume(shared, &params, key).await,
        "work_item.run_again" => tasks::accept_run(shared, &params, key, false).await,
        "run.retry" => tasks::accept_retry(shared, &params, key).await,
        _ => accept_exec(shared, &params, key).await,
    };
    if let Some(by) = request.by {
        let result = accepted.as_ref().map(|(result, _)| result);
        let asked = (method, &params, asked.as_deref());
        telemetry::saw(shared, by, asked, result, &Value::Null);
    }
    let (mut result, launch) = match accepted {
        Ok(accepted) => accepted,
        Err(e) => return reply(stream, id, Err(e)).await.is_ok(),
    };
    let background = params["background"] == true;
    let turn = match &launch {
        Some(launch) => crate::live::Turn::new(
            launch.session.session_id.agent(),
            launch.session.physical_session_id,
            !background,
        ),
        // Asked again, such as after an upgrade: what it started may still run.
        None => {
            let asked = &result["session"];
            let live = (asked["session_id"].as_str())
                .and_then(|id| id.parse().ok())
                .and_then(|id: SessionId| shared.live.lock().unwrap().get(&id.agent()).cloned())
                .filter(|turn| !background && asked["physical_session_id"] == json!(turn.request));
            match live {
                Some(turn) => turn,
                None => return reply(stream, id, Ok(result)).await.is_ok(),
            }
        }
    };
    // What it hears of starts here: its own prompt is stored already.
    let session = turn.session;
    let mut last = match shared.store.stream_head(session).await {
        Ok(head) => Some((head.head_segment_id, head.stream_seq)),
        Err(e) => return reply(stream, id, Err(e)).await.is_ok(),
    };
    let (mut news, _) = turn.subscribe();
    if let Some(launch) = launch {
        // Somebody who sees how it goes starts it, or says that they looked.
        if (attended(&params) || params["reviewed"] == true)
            && let Err(e) = shared.store.close_circuit(session).await
        {
            crate::log!("sei: {session} still waits for somebody to look at it: {e}");
        }
        start_turn(shared, launch, turn.clone());
    }
    if background {
        result["accepted"] = json!(true);
        return reply(stream, id, Ok(result)).await.is_ok();
    }
    request.watch();
    let mut done = turn.done.subscribe();
    let (read, mut write) = stream.split();
    loop {
        let told = tokio::select! {
            biased;
            told = news.recv() => told,
            () = async { let _ = done.wait_for(Option::is_some).await; } => break,
            () = closed(&read) => {
                turn.stop();
                return false;
            }
        };
        let sent = match told {
            Ok(News::Text(data)) => write_frame(&mut write, &id, crate::live::text(data)).await,
            // Only live text was missed.
            Ok(News::Committed) | Err(RecvError::Lagged(_)) => {
                match history(&mut write, &shared.store, &id, session, last, false).await {
                    Ok(new) => {
                        last = new.map(|c| (c.segment, c.seq)).or(last);
                        Ok(())
                    }
                    Err(e) => Err(io::Error::other(e)),
                }
            }
            Err(RecvError::Closed) => break,
        };
        if sent.is_err() {
            turn.stop();
            return false;
        }
    }
    // The rest, up to how it was settled.
    if (history(&mut write, &shared.store, &id, session, last, false).await).is_err() {
        return false;
    }
    let settled = turn.done.borrow().clone().expect("settled");
    let result = settled.map(|settled| {
        for (key, value) in settled.as_object().into_iter().flatten() {
            result[key] = value.clone();
        }
        result
    });
    reply(&mut write, id, result).await.is_ok()
}

async fn write_frame(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    sub_id: &str,
    frame: crate::live::Frame,
) -> io::Result<()> {
    frame::write(
        stream,
        &Envelope::Event {
            sub_id: sub_id.to_owned(),
            topic: frame.topic.into(),
            position: frame.position,
            data: frame.data,
        },
    )
    .await
}

/// A turn ready to start: its Session, the Worker's activity and the approved values.
struct Launch {
    session: sei_types::store::DelegatedSession,
    prompt: String,
    /// The turn's share of the checkout lock; a rollback waits for every turn to release it.
    /// `None` for a Bot, which has no files.
    hold: Option<crate::checkpoint::TurnHold>,
    gate: Option<crate::verify::Gate>,
    place: Place,
    /// The Worker that has the turn already, and the code captured before its check ran.
    joined: Option<(
        sei_worker::session::Lease<crate::worker::Runtime>,
        Option<sei_types::id::CheckpointId>,
    )>,
}

/// Where a Session's turns run and with what. The same for every turn of one request.
#[derive(serde::Serialize, serde::Deserialize)]
struct Place {
    /// `None`, as is the checkout, for a Bot: it works through others.
    project: Option<ProjectId>,
    checkout: Option<sei_types::id::CheckoutId>,
    cwd: String,
    /// Names of the approved variables the turn was given.
    requested: Vec<String>,
    choice: Choice,
    /// The vendor CLI, checked when the request was accepted.
    program: std::path::PathBuf,
    /// The project's `AGENTS.local.md`, or what a Bot is told about itself.
    instructions: Option<String>,
    #[serde(default)]
    told: Option<sei_types::memory::Told>,
    /// Digests of what somebody approved for the next turn only.
    #[serde(default)]
    allow: Vec<String>,
    /// Set for work that only reads the code of this commit.
    #[serde(default)]
    reads: Option<String>,
    /// And the repository that has it, if it is not the project's own.
    #[serde(default)]
    repo: Option<String>,
}

impl Place {
    /// Its harness gets no tools but Sei's.
    fn bare(&self) -> bool {
        self.project.is_none() || self.reads.is_some()
    }
}

/// Start the turn in its own task. It holds a keep-alive slot until it is settled, and it
/// is reachable by Session until then.
fn start_turn(shared: &Arc<Shared>, launch: Launch, turn: Arc<crate::live::Turn>) {
    shared.update(|life| life.turns += 1);
    shared
        .live
        .lock()
        .unwrap()
        .insert(launch.session.session_id.agent(), turn.clone());
    shared
        .turns
        .lock()
        .unwrap()
        .spawn(drive_turn(shared.clone(), launch, turn));
}

async fn drive_turn(shared: Arc<Shared>, launch: Launch, turn: Arc<crate::live::Turn>) {
    let Launch {
        mut session,
        mut prompt,
        hold,
        mut gate,
        mut place,
        mut joined,
    } = launch;
    // A series starts with a snapshot before the agent's first change here.
    if joined.is_none()
        && let Some(workspace) = session.workspace_id
    {
        let start = shared
            .checkpoints
            .baseline(workspace, session.session_id.agent())
            .await;
        match (start, &mut gate) {
            // A step that went on later was checked against the same start before.
            (Ok(start), Some(gate)) => drop(gate.start.get_or_insert(start)),
            (Ok(_), None) => {}
            (Err(e), _) => {
                crate::log!("sei: no baseline checkpoint for {workspace}: {}", e.message)
            }
        }
    }
    let mut stopped = None;
    let mut run = None;
    let outcome = loop {
        let joined = joined.take();
        let ended = one_turn(&shared, &session, &place, &prompt, &turn, &mut gate, joined).await;
        place.allow.clear();
        let outcome = match ended {
            Ok((outcome, of)) => {
                run = of;
                Ok(outcome)
            }
            Err(e) => break Err(e),
        };
        let repairs = gate.as_ref().and_then(|g| g.repair());
        let open = run.as_ref().filter(|run| run.outcome.is_none());
        let waits = open.is_some_and(|run| run.wakes_at.is_some() || run.gate_id.is_some());
        // Its next step goes on at once with another account, or repairs what the check found.
        if waits || (open.is_none() && repairs.is_none()) {
            break outcome;
        }
        let cancelled = *turn.cancel.borrow();
        let resumed = if cancelled {
            Err("cancelled before the next repair".to_owned())
        } else if run.is_some() {
            tasks::next_step(&shared, &session, &place).await
        } else {
            let (attempt, next) = repairs.expect("due");
            let resumed = repair(&shared, &session, &place, attempt, &next).await;
            (resumed.map(|session| (session, next))).map_err(|e| e.message)
        };
        match resumed {
            Ok(resumed) => (session, prompt) = resumed,
            Err(why) => {
                if let Some(ended) = tasks::drop_step(&shared, &session, cancelled, &why).await {
                    run = Some(ended);
                }
                stopped = Some(why);
                break outcome;
            }
        }
        turn.committed([]);
    };
    drop(hold);
    let parked = matches!(&outcome, Err(e) if e.code == ErrorCode::DaemonShuttingDown);
    if place.project.is_none() && !parked {
        // While the turn still counts as live, so that nobody hears of its end before this.
        bots::settled(&shared, &session).await;
    }
    if !parked && place.project.is_some() {
        use sei_store::LinkStore;
        // What its agent told others waits in their queues.
        let linked = shared
            .store
            .linked_sessions(session.session_id.agent())
            .await;
        for other in linked.unwrap_or_default() {
            queue::pump(&shared, other.session_id.agent());
        }
    }
    let result = outcome.map(|outcome| {
        let mut result = json!({ "outcome": outcome });
        if let Some(gate) = &gate {
            result["verification"] = gate.result(stopped);
        }
        if let Some(run) = &run {
            result["run"] = json!(run);
        }
        result
    });
    if !parked {
        // It may rest, or something came back to a lead, or a race has to be looked at, or what
        // happened meanwhile waited for the end of this. Before this turn is counted out, or
        // nothing would keep the daemon up.
        shared.update(|life| life.resting = true);
        shared.alarm.notify_one();
    }
    {
        let mut live = shared.live.lock().unwrap();
        // Once it was settled, the next turn may already have taken its place.
        if (live.get(&session.session_id.agent())).is_some_and(|now| Arc::ptr_eq(now, &turn)) {
            live.remove(&session.session_id.agent());
        }
    }
    turn.done.send_replace(Some(result));
    if !parked {
        queue::pump(&shared, session.session_id.agent());
    }
    shared.update(|life| life.turns -= 1);
}

/// Run one turn on the Session's Worker, settle it with its check in one transaction, and
/// leave a checkpoint of the code. The Session's gate is held throughout, so an unload, a stop
/// or another turn waits. A turn left to a successor is not settled, and says so as an error.
/// Says too how that leaves the run the turn is of, if any.
async fn one_turn(
    shared: &Arc<Shared>,
    session: &sei_types::store::DelegatedSession,
    place: &Place,
    prompt: &str,
    turn: &Arc<crate::live::Turn>,
    gate: &mut Option<crate::verify::Gate>,
    joined: Option<(
        sei_worker::session::Lease<crate::worker::Runtime>,
        Option<sei_types::id::CheckpointId>,
    )>,
) -> Result<(Value, Option<sei_types::store::RunState>), SeiError> {
    use sei_store::TaskStore;
    let checkpoints = gate.is_some().then_some(&shared.checkpoints);
    let mut host = crate::worker::TurnHost::new(
        &shared.store,
        session,
        turn.clone(),
        &shared.queues,
        checkpoints,
        shared.leaving.subscribe(),
        &shared.derived.zone,
    );
    host.brake = Some(shared.brake.subscribe());
    host.home = Some(&shared.path);
    host.alarm = Some(&shared.alarm);
    host.daily = shared.daily;
    host.derived = Some(&shared.derived);
    host.desk = place
        .project
        .map(|project| tools::Desk::new(shared, session, project));
    if place.choice.provider.starts_with(sei_types::policy::AGENT) {
        host.panels = Some(Taker::new(shared, session));
    }
    let there = shared.elsewhere(session, &place.cwd).await?;
    host.there = there.as_ref();
    if place.project.is_none() {
        host.bot = Some(approved_env(shared, None, &Value::Null).await?.1);
    } else {
        host.clean = Some(approved_env(shared, place.project, &Value::Null).await?.1);
    }
    if let (Some(project), Some(commit)) = (place.project, &place.reads) {
        let root = match &place.repo {
            Some(repo) => repo.clone(),
            None => shared.store.project(project).await?.root_path,
        };
        host.code = Some((root.into(), commit.clone()));
    }
    // Those can be given a folder more than they began with.
    if ["codex", "claude"].contains(&place.choice.provider.as_str()) && host.there.is_none() {
        host.reach = Some((&shared.workspaces, shared.host));
    }
    // The Session is running, so facts an older process leaves wait until it is settled.
    let mut left = Vec::new();
    let (mut lease, report) = match joined {
        Some((mut lease, candidate)) => {
            host.candidate = candidate;
            let loaded = lease.loaded().as_mut().expect("joined");
            let ended = loaded.runtime.turn(None, &mut host, &mut false).await;
            (lease, ended.map_err(internal))
        }
        None => {
            let mut lease = shared.slots.acquire(session.session_id.agent()).await;
            let slot = lease.loaded();
            let ended = run_turn(shared, slot, place, prompt, gate, &mut host, &mut left).await;
            (lease, ended)
        }
    };
    let candidate = host.candidate;
    let away = matches!(report, Ok(crate::worker::Ended::Lost));
    let full = matches!(report, Ok(crate::worker::Ended::Full));
    if matches!(report, Ok(crate::worker::Ended::Parked)) {
        let mut loaded = lease.loaded().take().expect("still loaded");
        loaded.runtime.context["candidate"] = json!(candidate);
        loaded.runtime.note(session);
        loaded.runtime.leave();
        if let Err(e) = shared.store.park_step(session).await {
            crate::log!("sei: a step was not left in order: {}", e.message);
        }
        return Err(moved_on());
    }
    let report = report.map(|ended| match ended {
        crate::worker::Ended::Reported(report) => Some(report),
        _ => None,
    });
    let reported = report.as_ref().ok().and_then(Option::as_ref);
    // The host settles every turn exactly once, whether the Worker reported, failed or died.
    let mut settlement = crate::worker::settlement(reported, session);
    if let (Some(usage), Some(calls)) = (&mut settlement.usage, host.turn.calls.get()) {
        usage.calls = Some(*calls.lock().unwrap());
    }
    let limit = {
        use sei_store::LimitStore;
        let said = reported.map(|r| &r["outcome"]);
        let of = |name: &str| said.map(|said| said[name].clone()).unwrap_or_default();
        let limit = serde_json::from_value(of("reached")).unwrap_or_default();
        let windows: Vec<_> = serde_json::from_value(of("windows")).unwrap_or_default();
        let worked = settlement.outcome == sei_types::event::Outcome::Succeeded;
        let turn = session.physical_session_id;
        let kept = (shared.store).account_said(turn, host.account.take(), limit, &windows, worked);
        // It is settled either way.
        let kept = kept.await.unwrap_or_else(|e| {
            crate::log!(
                "sei: what was said of an account was not kept: {}",
                e.message
            );
            Default::default()
        });
        limit.map(|_| kept)
    };
    if away && let Some(there) = &there {
        // It may have done something, and whatever comes of that still counts for nothing.
        settlement.outcome = sei_types::event::Outcome::Interrupted;
        settlement.reason = format!(
            "{} was away for too long; what the turn did there is not used",
            there.name
        );
    }
    if full {
        settlement.outcome = sei_types::event::Outcome::Interrupted;
        settlement.reason = "the disk is nearly full, so the turn was ended; what it changed is \
                             kept, and it is not tried again by itself"
            .into();
    }
    // The check has not judged a turn that only stopped at a limit.
    let rest = limit.and_then(|limit| tasks::rest(limit, place, gate));
    let rest = rest.or_else(|| away.then(|| tasks::again(place, gate)));
    // Nor one that stopped to ask for something.
    let rest = rest.or_else(|| tasks::hold(reported.map(|r| &r["outcome"]), place, gate));
    settlement.verification = gate.as_mut().map(|gate| {
        gate.record(
            reported,
            candidate,
            &session.physical_session_id.to_string(),
            there.as_ref().map(|there| there.copy.remote.host),
        )
    });
    if settlement.outcome == sei_types::event::Outcome::Cancelled
        && shared.life.lock().unwrap().phase == Phase::Stopping
    {
        // Nobody asked for this turn to end, so it must not read as a user's cancel.
        settlement.outcome = sei_types::event::Outcome::Interrupted;
        settlement.reason = "the daemon was stopped during the turn".into();
    }
    let lost = settlement.outcome == sei_types::event::Outcome::Unknown;
    let next = match rest {
        // Nobody can repair anything with an account that is used up.
        None if limit.is_none()
            && tasks::repair(place, gate).is_some()
            && !*turn.cancel.borrow() =>
        {
            // For a candidate of a race this may take as long as the check does.
            let may = race::may_repair(shared, session).await;
            if !may.unwrap_or(false)
                && let Some(gate) = gate
            {
                gate.no_repair();
            }
            tasks::repair(place, gate)
        }
        rest => rest,
    };
    let next = next.filter(|_| !*turn.cancel.borrow());
    // Whoever sees that it ended also finds what it left.
    let here = match &there {
        Some(there) if candidate.is_none() && !away => {
            let back = there.bring_back(&shared.store, session).await;
            back.inspect_err(|e| crate::log!("sei: {}", e.message))
                .is_ok()
        }
        _ => !away,
    };
    if candidate.is_none()
        && here
        && let Some(workspace) = session.workspace_id
        && let Err(e) = shared
            .checkpoints
            .capture(
                workspace,
                session.session_id.agent(),
                sei_types::schema::CheckpointKind::TurnEnd,
                settlement.turn_id.clone(),
            )
            .await
    {
        crate::log!(
            "sei: no checkpoint after the turn in {workspace}: {}",
            e.message
        );
    }
    // With no room at all it waits for some: later nobody could say how the turn ended.
    let finished = loop {
        let end = settlement.clone();
        let stored = shared.store.finish_step(session, end, next.clone()).await;
        let again = stored.as_ref().is_err_and(|e| e.retryable);
        if !again || shared.life.lock().unwrap().phase == Phase::Stopping {
            break stored;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    store_late(shared, session, left).await;
    let stays = finished.is_ok() && reported.is_some_and(|r| r["stays"] == true);
    if let Some(mut loaded) = lease.loaded().take() {
        // An approval withdrawn during the turn also ends the process that was given it.
        let approved = json!({ "pass_env": place.requested });
        if stays
            && !shared.idle.is_zero()
            && approved_env(shared, place.project, &approved).await.is_ok()
            && loaded.runtime.settle(&shared.store).await.unwrap_or(false)
        {
            // Work that goes on may still change files, so it keeps the turn's share.
            if let Ok(hold) = shared.hold(place) {
                loaded.hold.keep(hold);
            }
            *lease.loaded() = Some(loaded);
        } else {
            unload(shared, loaded).await;
        }
    } else {
        lose_commands(shared, Some(session.session_id.agent()), Vec::new()).await;
    }
    let run = finished?;
    let report = report?;
    if lost {
        return Err(error(ErrorCode::Internal, &settlement.reason));
    }
    let mut outcome = report.map_or(Value::Null, |r| r["outcome"].clone());
    if let Some(outcome) = outcome.as_object_mut() {
        // Shown by the gate, if one was opened.
        if let Some(asked) = outcome.remove("approvable")
            && asked[0]["tool"] == sei_types::store::QUESTION
        {
            outcome.insert("question".into(), json!(true));
        }
        // A second turn in a row that the model took too long in.
        if settlement.cause == Some(sei_types::store::Cause::TimedOut)
            && shared
                .store
                .circuit_open(session.session_id.agent())
                .await?
        {
            outcome.insert("circuit_open".into(), json!(true));
        }
    }
    Ok((outcome, run))
}

type Loaded = sei_worker::session::Loaded<crate::worker::Runtime>;

/// Give the turn to the Session's Worker, starting one when none fits.
async fn run_turn(
    shared: &Shared,
    slot: &mut Option<Loaded>,
    place: &Place,
    prompt: &str,
    gate: &Option<crate::verify::Gate>,
    host: &mut crate::worker::TurnHost<'_>,
    left: &mut Vec<sei_types::store::NewEvent>,
) -> Result<crate::worker::Ended, SeiError> {
    let session = host.session;
    let not_sent = |reason: &str| {
        let end = json!({ "status": "failed", "reason": reason });
        Ok(crate::worker::Ended::Reported(
            json!({ "outcome": { "not_sent": "unavailable", "end": end } }),
        ))
    };
    if let Some(why) = shared.updates.barred(&place.choice.provider) {
        return not_sent(&why);
    }
    let mut claimed = false;
    let mut told = prompt.to_owned();
    // It is told what the user says, and nothing of Sei's own.
    let elsewhere = place.choice.provider.starts_with(sei_types::policy::AGENT);
    if place.project.is_none() && !elsewhere {
        use sei_store::BotStore;
        match (shared.store.remind(session.physical_session_id, prompt)).await {
            Ok(Some(open)) => told = format!("{open}\n\n{prompt}"),
            Ok(None) => {}
            Err(e) => return not_sent(&e.message),
        }
    }
    let mut instructions = place.instructions.clone();
    let mut to_tell = place.told.clone();
    let brief = match place.project.is_some() && !elsewhere {
        true => {
            use sei_store::BriefStore;
            (shared.store.brief(session.physical_session_id)).await?
        }
        false => None,
    };
    if let Some(brief) = &brief {
        to_tell = Some(brief.told.clone());
        let all = instructions.into_iter().chain(memory::brief(brief));
        let all: Vec<String> = all.collect();
        instructions = (!all.is_empty()).then(|| all.join("\n\n"));
    }
    // Most vendors read instructions only when a conversation begins.
    let mut changed = false;
    if let Some(now) = &to_tell {
        let native_session = session.resume_native_session_id.clone();
        let turn = session.physical_session_id;
        match sei_store::MemoryStore::tell(&shared.store, turn, native_session, now.clone(), prompt)
            .await
        {
            Ok(Some(news)) => {
                changed = true;
                let news = match &brief {
                    Some(brief) => memory::changed(&news, brief),
                    None => memory::news(&news, instructions.as_deref().filter(|_| news.role)),
                };
                told = format!("{news}\n\n{told}");
            }
            Ok(None) => {}
            Err(e) => return not_sent(&e.message),
        }
    }
    if !elsewhere {
        match sei_store::TalkStore::team_news(&shared.store, session.physical_session_id, true)
            .await
        {
            Ok(Some(news)) => told = format!("{}\n\n{told}", crate::talk::news(&news)),
            Ok(None) => {}
            Err(e) => return not_sent(&e.message),
        }
    }
    let attached = match session.prompt_event_id {
        Some(event) => attachments::of(shared, event).await,
        None => Ok(Vec::new()),
    };
    let mut attached = match attached {
        Ok(attached) => attached,
        Err(e) => return not_sent(&e.message),
    };
    match shown::along(shared, &mut attached).await {
        Ok(Some(list)) => told = format!("{list}\n\n{told}"),
        Ok(None) => {}
        Err(e) => return not_sent(&e.message),
    }
    if place.choice.provider.starts_with(sei_types::policy::AGENT)
        && let Err(e) = panels::along(shared, session.session_id.agent(), &mut attached).await
    {
        return not_sent(&e.message);
    }
    // A Bot runs on the harness's own login. A project's credentials are for work in it.
    let mut grants = match place.project {
        Some(project) => shared.store.outbound(project).await?,
        None => Vec::new(),
    };
    let looks = sei_store::TaskStore::way(&shared.store, session.session_id.agent()).await?;
    let seat = sei_store::RaceStore::seat_of(&shared.store, session.session_id.agent()).await?;
    // Through a service of the project one of several could see what another one left there.
    if looks.is_some() || seat.is_some_and(|(_, seat)| seat.alone) {
        grants.retain(|grant| grant.as_str().starts_with("llm:"));
    }
    let mut wanted = shared.proxy.wanted(&place.choice.provider, &grants);
    // Before the end of the history is read: it may say there who pays.
    let account = match place.project.is_some() && !shared.proxy.lanes().is_empty() {
        true => {
            use sei_store::LimitStore;
            let pick = shared.store.pick_account(session.physical_session_id);
            pick.await?.account
        }
        false => None,
    };
    wanted.retain(|c| c.harness.is_none() || Some(&c.name) == account.as_ref());
    host.account = Some(account.clone());
    host.to = (account.as_ref()).and_then(|name| shared.proxy.destination(name));
    if elsewhere {
        match shared.proxy.agent(&place.choice.provider) {
            Some(agent) => {
                host.to = shared.proxy.destination(&agent.name);
                wanted.push(agent);
            }
            None => return not_sent("config.toml has no such agent any more"),
        }
    }
    if cfg!(windows) && host.there.is_none() && !wanted.is_empty() {
        return not_sent(
            "a credential of config.toml cannot be used in a Space on Windows itself yet: nothing \
             there keeps it from the other programs",
        );
    }
    wanted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut cwd = place.cwd.clone();
    let also = match session.workspace_id {
        Some(id) if host.there.is_none() && place.reads.is_none() => {
            crate::reach::beyond(&shared.store.workspace(id).await?, Path::new(&cwd))
        }
        _ => Vec::new(),
    };
    let mut program = place.program.to_string_lossy().into_owned();
    if let Some(there) = host.there {
        let ready = async {
            let found = there.copy.remote.program(&place.choice.provider);
            program = found.map_err(|e| e.to_string())?;
            cwd = there.prepare(shared, session).await?;
            Ok::<_, String>(())
        };
        if let Err(why) = ready.await {
            return not_sent(&why);
        }
    } else if !place.program.is_absolute() {
        return not_sent(&format!("{} is not on this machine", place.choice.provider));
    }
    let provider = &place.choice.provider;
    let hold = match host.there {
        Some(there) => Hold::There(there.copy.remote.clone(), there.name.clone()),
        None => {
            let apart = sei_types::sandbox::place(Path::new(&cwd)).is_some();
            Hold::of(place.project.filter(|_| !place.bare()), apart)
        }
    };
    // Whoever is signed in counts only where the harness has a login of its own.
    let signed_in = matches!(hold, Hold::Own | Hold::Bare);
    let mut brought = Brought::new(&place.requested, Some(cwd.clone().into()));
    if let (Hold::Sandbox, Some(native)) = (&hold, &session.resume_native_session_id) {
        use sei_store::PluginStore;
        brought.was = Some(shared.store.engine_of(provider, native).await?);
    }
    // As it is now, which can be another one than when this was asked for.
    let ready = || harnesses::ready(shared, place.project, provider, hold.clone(), &brought);
    // It does no work here, so there is nothing to try out.
    let chain = match elsewhere {
        true => None,
        false => match ready().await {
            Ok(chain) => Some(chain),
            Err(why) => return not_sent(&why),
        },
    };
    if let Some(chain) = &chain {
        use sei_store::PluginStore;
        program = chain.program.to_string_lossy().into_owned();
        let (turn, engine) = (session.physical_session_id, chain.engine.as_deref());
        shared.store.keep_engine(turn, engine).await?;
    }
    let print = chain.as_ref().map(|chain| chain.print.clone());
    let plugin = chain.as_ref().and_then(|chain| chain.plugin.clone());
    host.turn.engine.lock().unwrap().clone_from(&plugin);
    // Whoever takes the plugin away finds this turn from here on. If that was before, it shows here.
    if let Some(plugin) = &plugin
        && !plugins::stands(shared, plugin).await?
    {
        return not_sent("the plugin that its harness comes from was just taken away");
    }
    host.tried = (print.clone().filter(|_| signed_in)).map(|print| crate::worker::Tried {
        harness: provider.clone(),
        print,
    });
    let launch = (chain.as_ref())
        .filter(|_| provider.starts_with(harnesses::PLUGIN))
        .map(|chain| &chain.launch);
    let engine = match launch {
        Some(_) => "acp",
        None if elsewhere => "ag_ui",
        None => provider.as_str(),
    };
    let mut again = false;
    let mut answered = false;
    loop {
        if let Some(mut loaded) = slot.take() {
            // A loaded process keeps the variables it was started with and its own native session.
            let runtime = &loaded.runtime;
            let fits = !changed
                && runtime.host() == host.there.map(|there| there.copy.remote.host)
                && runtime.env == place.requested
                && shared.proxy.serves(&runtime.leases, &wanted)
                && runtime.harness == place.choice.provider
                && runtime.context["place"]["choice"]["effort"].as_str()
                    == place.choice.effort.as_deref()
                && runtime.context["also"] == json!(also)
                && runtime.print == print
                && session.resume_native_session_id.is_some()
                && runtime.native_session == session.resume_native_session_id;
            if fits && loaded.runtime.alive() {
                *slot = Some(loaded);
            } else {
                left.extend(shut(shared, loaded).await);
            }
        }
        let reused = slot.is_some();
        if slot.is_none() {
            let mut values = match shared.values(&place.requested) {
                Ok(values) => values,
                Err(reason) => return not_sent(&reason),
            };
            let (leases, given) = (shared.proxy).lease(
                &shared.path,
                session.session_id.agent(),
                place.project,
                &wanted,
            )?;
            let provider = place.choice.provider.clone();
            let mut started = match host.there {
                Some(there) => {
                    let given = given.and_then(|(_, given)| given.into_string().ok());
                    let given = given.and_then(|given| serde_json::from_str(&given).ok());
                    let started = crate::worker::Runtime::start_there(
                        session,
                        place.project,
                        provider,
                        given,
                        &shared.path,
                        there.copy.remote.clone(),
                        shared.away(),
                    );
                    match started.await {
                        Ok(started) => started,
                        Err(e) => return not_sent(&format!("{}: {e}", there.name)),
                    }
                }
                None => {
                    values.extend(given);
                    crate::worker::Runtime::start(
                        session,
                        place.project,
                        provider,
                        place.requested.clone(),
                        values,
                        &shared.path,
                        shared.window,
                        None,
                    )
                    .map_err(internal)?
                }
            };
            started.runtime.leases = leases;
            started.runtime.print.clone_from(&print);
            started.runtime.engine.clone_from(&plugin);
            *slot = Some(started);
        }
        let loaded = slot.as_mut().expect("just loaded");
        if let Some(calls) = shared.proxy.pay_with(&loaded.runtime.leases, &account) {
            let _ = host.turn.calls.set(calls);
        }
        // Read last: the turn's `message.user` is already on the stream.
        let head = shared.store.stream_head(session.session_id.agent()).await?;
        let rollover = match session.resume_native_session_id {
            Some(_) => {
                shared
                    .store
                    .over_context(session, shared.context_limit)
                    .await?
            }
            None => None,
        };
        let lent = host
            .turn
            .lent
            .get()
            .filter(|lent| lent.over.has_changed().is_ok());
        let servers = lent.map(|lent| lent.servers.as_slice()).unwrap_or_default();
        if !servers.is_empty() {
            let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
            told = format!(
                "Sei: for this one message the user's editor lends you tools ({}). \
                 `sei_editor_tool` lists and uses them.\n\n{told}",
                names.join(", ")
            );
        }
        // They are given once, so this is the last that is asked before the agent gets them.
        if elsewhere && !std::mem::replace(&mut answered, true) {
            let turn = (session.session_id.agent(), session.physical_session_id);
            let along = calls::along(shared, turn, &mut attached).await;
            if let Err(e) = along {
                return not_sent(&e.message);
            }
        }
        // Names travel over the link; the values only in the Worker's environment, or for a
        // server that an editor lends, in the Worker's memory.
        let activity = json!({
            "cwd": cwd, "also": also, "prompt": told, "attached": attached, "pass_env": place.requested,
            "resume_native_session_id": session.resume_native_session_id,
            "last_turn_id": session.last_turn_id,
            "returning_to": session.returning_to, "rollover": rollover, "model": session.model,
            "effort": place.choice.effort,
            "engine": engine, "launch": launch,
            "instructions": instructions,
            "delegates": place.bare(), "reads": place.reads.is_some(), "lent": servers,
            "program": program, "allow": place.allow,
            "run_marker": session.physical_session_id, "limits": shared.turn_limits,
            "head": { "segment_id": head.head_segment_id, "path_version": head.path_version,
                      "expected_end_seq": head.stream_seq },
            "capture": sei_types::event::CapturePolicy::default(),
            "verify": gate.as_ref().map(|g| g.check()),
        });
        // Before it has the turn: from then on this daemon may go at any time.
        loaded.runtime.context = json!({ "request": host.turn.request,
            "foreground": host.turn.foreground, "place": place, "gate": gate, "print": print,
            "plugin": plugin, "also": also });
        loaded.runtime.note(session);
        (host.turn.pinned).store(loaded.runtime.pinned, std::sync::atomic::Ordering::Relaxed);
        // On record before the Worker can have it, so that no other daemon sends it again.
        if !claimed {
            use sei_store::TaskStore;
            if let Err(e) = (shared.store.claim_step(session, &shared.generation)).await {
                return not_sent(&e.message);
            }
            claimed = true;
        }
        let mut given = false;
        let ended = loaded.runtime.turn(Some(activity), host, &mut given).await;
        // Somebody else is signed in than when it was tried out. Try it for them, and begin anew.
        if host
            .another
            .swap(false, std::sync::atomic::Ordering::Relaxed)
            && !again
        {
            again = true;
            if let Some(loaded) = slot.take() {
                left.extend(shut(shared, loaded).await);
            }
            match ready().await {
                Ok(_) => continue,
                Err(why) => return not_sent(&why),
            }
        }
        // A Worker that had left before it got the turn did nothing; a new one can take it.
        if reused && !given && matches!(ended, Ok(crate::worker::Ended::Gone)) {
            continue;
        }
        if !given && let Some(there) = host.there {
            return not_sent(&format!("{} went away before it had the turn", there.name));
        }
        return ended.map_err(internal);
    }
}

/// Stop a Session's processes, storing what they still had to say.
async fn unload(shared: &Shared, loaded: Loaded) {
    let session = loaded.runtime.session.clone();
    let left = shut(shared, loaded).await;
    store_late(shared, &session, left).await;
    lose_commands(shared, Some(session.session_id.agent()), Vec::new()).await;
}

/// Nothing is left that would say how the commands ended that a turn had left running.
async fn lose_commands(shared: &Shared, of: Option<AgentId>, kept: Vec<AgentId>) {
    if let Err(e) = shared.store.lose_commands(of, kept).await {
        crate::log!("sei: commands whose process is gone still count as running: {e}");
    }
}

async fn shut(shared: &Shared, loaded: Loaded) -> Vec<sei_types::store::NewEvent> {
    let (left, clean) = loaded.runtime.shutdown().await;
    if !clean {
        shared
            .unclean
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    left
}

/// Store facts about work that ended without a turn.
async fn store_late(
    shared: &Shared,
    session: &sei_types::store::DelegatedSession,
    events: Vec<sei_types::store::NewEvent>,
) {
    if !events.is_empty()
        && let Err(e) = shared.store.append_late(session, events).await
    {
        crate::log!(
            "sei: facts of {} after its last turn were not stored: {e}",
            session.session_id
        );
    }
}

/// Stop the idle processes `matches` picks. One in a turn is left; it is checked again when
/// that turn ends.
async fn release(shared: &Shared, matches: impl Fn(&Loaded) -> bool) {
    for session in shared.slots.keys() {
        if let Some(mut lease) = shared.slots.try_acquire(&session)
            && lease.loaded().as_ref().is_some_and(&matches)
            && let Some(loaded) = lease.loaded().take()
        {
            unload(shared, loaded).await;
        }
    }
}

/// History stays closed until every copy of purged text is gone, so keep trying: a reader or an
/// attachment's grace period can hold it up.
async fn finish_purges(home: &Path, store: &StorePool) -> Result<bool, SeiError> {
    use sei_store::PurgeStore;
    let done = match crate::checkpoint::forget_purged(home, store).await {
        Ok(()) => store.collect_purges().await,
        Err(e) => Err(e),
    };
    if let Err(e) = &done {
        crate::log!("sei: a purge is not finished yet: {}", e.message);
    }
    done
}

/// Files that one check reads.
const SAMPLE: usize = 500;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

async fn back_up(store: &StorePool) {
    let store = store.clone();
    let made = tokio::task::spawn_blocking(move || store.back_up_if_due(DAY / 24)).await;
    if let Ok(Err(e)) = made {
        crate::log!("sei: no automatic backup was made: {e}");
    }
}

/// Archive the history of Sessions that nothing has gone on in for long. Says when to look again.
async fn archive(shared: &Shared) -> tokio::time::Instant {
    // A long backlog is worked off between the other rounds.
    for _ in 0..16 {
        let loaded = shared.slots.keys();
        match (shared.store.archive_next(shared.archive_after, loaded)).await {
            Ok(Some(_)) => {}
            Ok(None) => return tokio::time::Instant::now() + (DAY / 24).min(shared.archive_after),
            Err(e) => {
                crate::log!("sei: some history is not archived yet: {}", e.message);
                return tokio::time::Instant::now() + DAY / 24;
            }
        }
    }
    tokio::time::Instant::now()
}

/// How often the room on the disk is looked at.
pub(crate) const BRAKE: Duration = Duration::from_secs(2);
/// Names a file that says how much has to be free there.
pub(crate) const FLOOR: &str = "SEI_DISK_FLOOR_FILE";

/// Have all that agents run stand still while the disk is nearly full: one command that writes
/// without an end would otherwise take the room that Sei needs to store what happened. On Windows
/// it is ended, as nothing there can make it stand still.
async fn brake(shared: Arc<Shared>, floor: Option<String>) {
    let mut low = false;
    // Held as long as the work in them stands still, so that no turn begins there.
    let mut left = Vec::new();
    loop {
        tokio::time::sleep(BRAKE).await;
        let was = low;
        (shared.store).set_floor(sei_store::sqlite::floor(floor.as_deref()));
        low = matches!(shared.store.short_of_space(was), Ok(Some(_)));
        shared
            .brake
            .send_if_modified(|on| std::mem::replace(on, low) != low);
        if low {
            for session in shared.slots.keys() {
                if let Some(mut lease) = shared.slots.try_acquire(&session)
                    && let Some(loaded) = lease.loaded()
                    && loaded.hold.count() > 0
                {
                    if loaded.runtime.pause(true).await {
                        left.push((session, lease));
                    } else if let Some(loaded) = lease.loaded().take() {
                        unload(&shared, loaded).await;
                    }
                }
            }
        }
        for (session, mut lease) in if low {
            Vec::new()
        } else {
            std::mem::take(&mut left)
        } {
            // A stop that came meanwhile could not reach it.
            match sei_store::StopStore::stopped(&shared.store, session).await {
                Ok(false) => {
                    if let Some(loaded) = lease.loaded() {
                        loaded.runtime.pause(false).await;
                    }
                }
                _ => {
                    if let Some(loaded) = lease.loaded().take() {
                        unload(&shared, loaded).await;
                    }
                }
            }
        }
        if low != was {
            let now = match low {
                true if cfg!(windows) => "was ended",
                true => "stands still",
                false => "goes on",
            };
            crate::log!("sei: what agents run here {now}, for the room that the disk has");
        }
    }
}

/// Release Sessions that have been idle for long enough, for as long as the daemon runs.
async fn sweep(shared: Arc<Shared>) {
    let mut archiving = tokio::time::Instant::now();
    let mut sweeping = archiving;
    let every =
        sei_worker::session::SWEEP.min(shared.idle.max(std::time::Duration::from_millis(100)));
    loop {
        queue::pump_all(&shared).await;
        shared.derived.catch_up().await;
        tools::rest(&shared).await;
        plugins::rest(&shared).await;
        back_up(&shared.store).await;
        tokio::time::sleep(every).await;
        if shared.life.lock().unwrap().phase == Phase::Serving {
            shared.keep_endpoint();
        }
        let _ = finish_purges(&shared.path, &shared.store).await;
        if archiving <= tokio::time::Instant::now() {
            archiving = archive(&shared).await;
        }
        if sweeping <= tokio::time::Instant::now() {
            sweeping += DAY;
            let store = shared.store.clone();
            let swept = tokio::task::spawn_blocking(move || store.sweep_objects(DAY)).await;
            if let Ok(Err(e)) = swept {
                crate::log!("sei: unused files were not removed: {e}");
            }
        }
        // Store what ended in the background; not only once the Session is idle for long.
        for session in shared.slots.keys() {
            let Some(mut lease) = shared.slots.try_acquire(&session) else {
                continue;
            };
            let Some(loaded) = lease.loaded() else {
                continue;
            };
            match loaded.runtime.settle(&shared.store).await {
                Ok(true) => {}
                // The Worker left by itself.
                Ok(false) => {
                    if let Some(loaded) = lease.loaded().take() {
                        unload(&shared, loaded).await;
                    }
                }
                Err(e) => crate::log!("sei: facts of {session} are not stored yet: {}", e.message),
            }
        }
        shared
            .slots
            .sweep(shared.idle, |session, mut loaded| {
                let shared = shared.clone();
                async move {
                    // What it said must be stored before it goes. Its native session was when its turn settled.
                    if let Err(e) = loaded.runtime.settle(&shared.store).await {
                        crate::log!("sei: {session} stays loaded: {}", e.message);
                        return Err(loaded);
                    }
                    unload(&shared, loaded).await;
                    Ok(())
                }
            })
            .await;
    }
}

/// Give the failed check's output back to the same Session. The project's approvals are read
/// again, so one withdrawn since the last turn stops the repairs.
async fn repair(
    shared: &Shared,
    session: &sei_types::store::DelegatedSession,
    place: &Place,
    attempt: usize,
    prompt: &str,
) -> Result<sei_types::store::DelegatedSession, SeiError> {
    approved_env(
        shared,
        place.project,
        &json!({ "pass_env": place.requested }),
    )
    .await?;
    let request = sei_types::store::SessionResumption {
        attach: Vec::new(),
        idempotency_key: format!("{}/repair-{attempt}", session.physical_session_id),
        session_id: session.session_id,
        provider: place.choice.provider.clone(),
        model: place.choice.model.clone(),
        effort: place.choice.effort.clone(),
        switch: false,
        prompt: Some(prompt.to_owned()),
        author: sei_types::schema::ActorKind::System,
        rebuild: false,
    };
    shared
        .store
        .resume_session(&StoreCaller::Host, &request)
        .await
}

/// A Session as a copy shows it. A turn that ran then has ended since, and nobody here saw how.
fn as_copied(mut row: Value) -> Value {
    if row["status"] == "running" {
        row["status"] = json!("unknown");
    }
    row
}

/// Counts a keep-alive client out when its connection ends, however it ends.
struct Departure(Arc<Shared>);

impl Drop for Departure {
    fn drop(&mut self) {
        // Decided before this client sees its connection close, so that its next command gets a
        // new daemon and not this one on its way out.
        self.0.update(|life| {
            life.clients -= 1;
            life.stop_if_unused(*self.0.workspaces.terminals.count.borrow());
        });
    }
}

/// The ID of a command as Sei notes it. Two devices may count from the same number, so the same ID of
/// another device is another one. A panel tells their edits apart itself, and a view its input.
fn own_id(caller: Caller, method: &str, key: Option<String>) -> Option<String> {
    match caller {
        Caller::Device(id) if !matches!(method, "panel.edit" | "surface.input") => {
            key.map(|key| format!("{id}/{key}"))
        }
        _ => key,
    }
}

/// Do what is asked, and a command with an ID only once: sent again, it gets the first answer. A
/// daemon that ended in the middle cannot say how far it came, so it says that.
async fn carry_out(
    view: &View,
    method: &str,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    use sei_types::store::{Begun, CommandStore};
    let key = match key {
        Some(key) if crate::interaction::is_noted(method) => key,
        key => return handle(view, method, params, key).await,
    };
    // Where the commands that note it themselves do.
    let by = "host";
    let refused = |why: &str| Err(error(ErrorCode::Conflict, why));
    let store = &view.shared.store;
    match (store.begin(by, &key, method, params, &view.generation)).await? {
        Begun::New => {}
        Begun::Done(Some(told)) => return Ok(told),
        Begun::Done(None) => {
            return refused("this was done already, and its answer was only given once");
        }
        Begun::Going => return refused("this is being done right now"),
        Begun::Lost => {
            return refused(
                "Sei ended while it did this, so nobody knows how far it came; look at how it \
                 stands, and send it with a new ID if it still has to be done",
            );
        }
    }
    let result = handle(view, method, params, Some(key.clone())).await;
    let told = match &result {
        // Two let somebody in, and the other gives back a text that is kept nowhere any more.
        Ok(_)
            if matches!(
                method,
                "device.pair_create" | "relay.login" | "agent.queue_recall"
            ) =>
        {
            Some(None)
        }
        Ok(told) => Some(Some(told)),
        // Nobody knows what came of these.
        Err(e)
            if matches!(
                e.code,
                ErrorCode::Internal | ErrorCode::StorageOutcomeUnknown
            ) =>
        {
            return result;
        }
        Err(_) => None,
    };
    if let Err(e) = store.ended(by, &key, told).await {
        crate::log!("sei: what came of a command was not kept: {}", e.message);
    }
    result
}

async fn handle(
    shared: &View,
    method: &str,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    // Explicit start and stop apply only to the launch the caller observed.
    let current = || params["generation"].as_str() == Some(shared.generation.as_str());
    match method {
        "session.ping" => Ok(json!({})),
        "session.list" => {
            if params["copied"] == true && matches!(shared.caller, Caller::Local(_)) {
                let mut found = Vec::new();
                for copy in &shared.copied {
                    let space = copy.facts()?.space_id;
                    for session in copy.list_sessions().await? {
                        let mut row = as_copied(json!(session));
                        row["space_id"] = json!(space);
                        found.push(row);
                    }
                }
                return Ok(json!(found));
            }
            let copy = matches!(shared.held, Some(Held::Copy));
            let mut sessions = shared.store.list_sessions().await?;
            if let Caller::Device(device) = shared.caller {
                use sei_store::DeviceStore;
                let ids = sessions.iter().map(|s| s.session_id.agent()).collect();
                let readable = shared.store.readable(device, ids).await?;
                sessions.retain(|s| readable.contains(&s.session_id.agent()));
            }
            let live = shared.live.lock().unwrap();
            Ok(json!(
                sessions
                    .into_iter()
                    .map(|s| {
                        let running = live.contains_key(&s.session_id.agent());
                        let mut row = json!(s);
                        if copy {
                            row = as_copied(row);
                        }
                        row["live"] = json!(running);
                        // Work that went on after its turn: the Session is not finished.
                        row["background"] = json!(
                            shared.slots.try_acquire(&s.session_id.agent()).map_or(
                                0,
                                |mut lease| lease.loaded().as_ref().map_or(0, |l| l.hold.count())
                            )
                        );
                        row
                    })
                    .collect::<Vec<_>>()
            ))
        }
        "diary.read" => {
            let (reader, zone) = (sei_types::store::SliceReader::Owner, &shared.derived.zone);
            crate::diary::read(&shared.store, reader, None, zone, params).await
        }
        "diary.event_payload" => {
            let reader = sei_types::store::SliceReader::Owner;
            crate::diary::event_payload(&shared.store, reader, None, params).await
        }
        "diary.search" => {
            let text = |key: &str| params[key].as_str().map(str::to_owned);
            let day = |key: &str| {
                crate::diary::day(params, key).map(|day| day.map(|day| day.to_string()))
            };
            let agent = text("session_id")
                .map(|id| {
                    (id.parse().map(SessionId::agent))
                        .map_err(|_| error(ErrorCode::InvalidParams, "session_id"))
                })
                .transpose()?;
            let search = sei_types::store::DiarySearch {
                query: text("query")
                    .filter(|q| !q.trim().is_empty())
                    .ok_or_else(|| error(ErrorCode::InvalidParams, "query is required"))?,
                agent,
                from: day("from")?,
                to: day("to")?,
                limit: params["limit"].as_u64().unwrap_or(20).clamp(1, 100) as u32,
            };
            Ok(json!(shared.derived.search(&search).await?))
        }
        "trace.inspect" => {
            let of = params["of"].as_str().unwrap_or_default();
            // A run and a Task are named by ID alone.
            let of = match of.starts_with("run_") || of.starts_with("wrk_") {
                true => of.to_owned(),
                false => (listener(&shared.store, of).await?.session_id.agent()).to_string(),
            };
            let limit = params["limit"].as_u64().unwrap_or(1).clamp(1, 100) as u32;
            use sei_store::TraceStore;
            Ok(json!({ "traces": shared.store.traces(&of, limit).await? }))
        }
        "debug.replay" => {
            use sei_store::ReplayStore;
            let of = params["target"].as_str().unwrap_or_default();
            let of = listener(&shared.store, of).await?.session_id;
            Ok(json!(shared.store.replay(of.agent()).await?))
        }
        "usage.get" => {
            let agent = match params["target"].as_str() {
                Some(target) => Some(listener(&shared.store, target).await?.session_id.agent()),
                None => None,
            };
            let by = match &params["by"] {
                Value::Null => Default::default(),
                by => serde_json::from_value(by.clone()).map_err(|_| {
                    error(
                        ErrorCode::InvalidParams,
                        "`by` is model, day, project, goal, task or purpose",
                    )
                })?,
            };
            let project = match &params["project_id"] {
                Value::Null => None,
                _ => Some(project_id(params)?),
            };
            let query = sei_types::store::UsageQuery {
                project,
                since: params["since"].as_str().map(str::to_owned),
                agent,
                provider: params["provider"].as_str().map(str::to_owned),
                by,
                zone: shared.derived.zone.clone(),
            };
            Ok(json!({ "models": shared.store.usage(query).await? }))
        }
        "agent.get" => {
            let summary =
                listener(&shared.store, params["target"].as_str().unwrap_or_default()).await?;
            use sei_store::QueueStore;
            let session = summary.session_id;
            let mut found = json!(summary);
            found["turn"] = json!(shared.store.progress(session.agent()).await?);
            found["context"] = json!(shared.store.context_use(session.agent()).await?);
            found["inputs"] = json!(shared.store.queue(session.agent()).await?);
            found["operations"] =
                json!(sei_store::BranchStore::operations(&shared.store, session.agent()).await?);
            // Most Sessions have no Task that could be taken over.
            let held = shared.store.takeover(&session.agent().to_string()).await;
            found["takeover"] = json!(held.ok().flatten().filter(|held| held.held));
            // Whether this daemon still has the Worker that would report more.
            let live = shared.live.lock().unwrap().get(&session.agent()).cloned();
            found["live"] = json!(live.is_some());
            if let Some(live) = live.filter(|_| found["turn"].is_object()) {
                found["turn"]["tools"] = json!(*live.tools.lock().unwrap());
            }
            Ok(found)
        }
        "agent.holder" => {
            let of = held_target(shared, params).await?;
            Ok(json!(shared.store.takeover(&of).await?))
        }
        "agent.takeover" => {
            let of = held_target(shared, params).await?;
            Ok(json!(shared.store.hold_task(&of).await?))
        }
        "agent.hand_back" => {
            let of = held_target(shared, params).await?;
            let held = params["held_ref"].as_str().ok_or_else(|| {
                error(
                    ErrorCode::InvalidParams,
                    "name the takeover that ends, by its held_ref",
                )
            })?;
            let done = shared.store.hand_back(&of, held).await?;
            shared.update(|life| life.resting = true);
            shared.alarm.notify_one();
            Ok(json!(done))
        }
        "agent.send" => queue::send(shared, params, key).await,
        "attachment.put" => attachments::put(shared, params).await,
        "file.open" => files::open(shared, "file.open", params).await,
        "workspace.previews" => {
            let previews = shared.workspaces.previews(workspace_id(params)?).await?;
            Ok(json!({ "previews": previews }))
        }
        "workspace.open_file" => files::open(shared, files::IN_WORKSPACE, params).await,
        "workspace.list_files" => files::list(shared, params).await,
        "file.start" => files::start(shared, params),
        "file.status" => files::status(shared, params),
        "file.commit" => files::commit(shared, params).await,
        "file.cancel" => files::cancel(shared, params),
        "mcp_temporary.attach" => lent::attach(shared, params),
        "mcp_temporary.renew" => lent::renew(shared, params),
        "mcp_temporary.detach" => Ok(lent::detach(shared, params)),
        "agent.queue_list" => queue::list(shared, params).await,
        "agent.queue_recall" => queue::recall(shared, params).await,
        "agent.queue_move" => queue::reorder(shared, params).await,
        "agent.steer" => queue::steer(shared, params).await,
        "agent.queue_send" => queue::send_draft(shared, params).await,
        "agent.queue_resume" => queue::resume(shared, params).await,
        "agent.switch_provider" => switch(shared, params, key).await,
        "agent.fork" => branch::fork(shared, params, key).await,
        "agent.rewind" => branch::rewind(shared, params, key).await,
        "corpus.export" => corpus::export(shared, params).await,
        "agent.export_native" => native::export(shared, params).await,
        "agent.import_native" => native::import(shared, params, key).await,
        "session.link" => {
            use sei_store::LinkStore;
            let id = |name: &str| {
                let id = params[name].as_str().and_then(|id| id.parse().ok());
                id.ok_or_else(|| error(ErrorCode::InvalidParams, "a link needs full Session IDs"))
            };
            let id = |name: &str| id(name).map(SessionId::agent);
            let session = id("session_id")?;
            if !params["other"].is_null() {
                let on = params["on"] == true;
                (shared.store.link_sessions(session, id("other")?, on)).await?;
            }
            Ok(json!(shared.store.linked_sessions(session).await?))
        }
        "talk.allow" | "talk.end" | "talk.list" => {
            let done = crate::talk::command(&shared.store, method, params).await?;
            // Some wait for what was just taken back.
            shared.alarm.notify_one();
            Ok(done)
        }
        // Only a full ID stops work; a name could match the wrong Session.
        "session.stop" => stop(shared, params).await,
        "space.address" => network::address(shared).await,
        "space.set_relay" => peers::set_relay(shared, params).await,
        "relay.login" => relay::login(shared).await,
        "relay.collect" => relay::collect(shared, params).await,
        "relay.logout" => relay::logout(shared),
        "relay.status" => relay::status(shared).await,
        "telemetry.status" => telemetry::status(shared),
        "telemetry.preview" => telemetry::preview(shared),
        "telemetry.set" => telemetry::set(shared, params),
        "telemetry.told" => telemetry::told(shared),
        "update.status" => updates::status(shared),
        "update.check" => updates::check(shared).await,
        "update.prepare" => updates::prepare(shared, params).await,
        "update.approve" => updates::approve(shared, params).await,
        "update.set" => updates::set(shared, params),
        "update.told" => updates::told(shared),
        "device.pair_create" => network::invite(shared, params, None).await,
        "device.list" => network::list(shared).await,
        "worker.list" => hosts::list(shared).await,
        "worker.drain" => hosts::drain(shared, params).await,
        "worker.update" => hosts::update(shared, params).await,
        "worker.remove" => hosts::remove(shared, params).await,
        "session.move" => hosts::move_session(shared, params).await,
        "surface.open" => terminal::open(shared, params).await,
        "surface.list" => terminal::list(shared).await,
        "surface.input" => terminal::input(shared, params).await,
        "surface.resize" => terminal::resize(shared, params).await,
        "surface.close" => terminal::close(shared, params).await,
        "device.revoke" => network::revoke(shared, params).await,
        "device.set_access" => network::set_access(shared, params).await,
        "session.recent" => {
            let cwd = params["cwd"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "cwd is required"))?;
            Ok(json!({ "session_id": recent(shared, cwd) }))
        }
        "daemon.status" => {
            let life = shared.life.lock().unwrap();
            Ok(
                json!({ "launch_generation": shared.generation, "resident": life.resident, "clients": life.clients,
                        "remote": life.remote, "offline": shared.providers.offline(), "program": crate::programs::about(),
                        "draining": life.phase == Phase::Draining, "storage": shared.store.problems() }),
            )
        }
        "daemon.start" if current() => {
            if params["offline"] == true && !shared.providers.offline() {
                shared.providers.go_offline();
                shared.network.changed.send_replace(());
                channels::stop_all(shared).await;
                channels::start_all(shared).await;
            }
            shared.update(|life| life.resident = true);
            Ok(json!({ "launch_generation": shared.generation, "resident": true }))
        }
        // Shutdown begins once the reply is sent, in `serve`.
        "daemon.stop" if current() => Ok(json!({ "launch_generation": shared.generation })),
        "daemon.start" | "daemon.stop" => Err(error(
            ErrorCode::Conflict,
            "the daemon was restarted; check its status again",
        )),
        "daemon.db_backup" => {
            let to = params["path"].as_str().map(std::path::PathBuf::from);
            let to = to.filter(|path| path.is_absolute()).ok_or_else(|| {
                error(ErrorCode::InvalidParams, "a backup needs an absolute path")
            })?;
            let (store, at) = (shared.store.clone(), to.clone());
            let made = tokio::task::spawn_blocking(move || store.backup(&at)).await;
            made.map_err(internal)??;
            Ok(json!({ "path": to }))
        }
        "daemon.db_verify" => {
            let store = shared.store.clone();
            let found = tokio::task::spawn_blocking(move || store.examine(SAMPLE)).await;
            let found = found.map_err(internal)??;
            let backup = found.backup.map(|(at, sound)| {
                let age = at.elapsed().unwrap_or_default().as_secs();
                json!({ "seconds_old": age, "sound": sound })
            });
            Ok(
                json!({ "sound": found.sound, "files": found.files, "looked_at": found.looked_at,
                "damaged": found.damaged, "backup": backup, "storage": shared.store.problems() }),
            )
        }
        "provider.list" | "provider.check_updates" => {
            let latest = method == "provider.check_updates";
            let mut listed = shared.providers.list(latest).await?;
            updates::engines::along(shared, &mut listed);
            Ok(listed)
        }
        "provider.manage" => updates::engines::manage(shared, params).await,
        "provider.install" => shared.providers.install(name(params)?).await,
        "provider.update" => shared.providers.update(name(params)?).await,
        "provider.check" => harnesses::check(shared, params).await,
        "bot.create" => bots::create(shared, params, key).await,
        "bot.list" => bots::list(shared, params).await,
        "bot.change" => bots::change(shared, params, key).await,
        "bot.reset_context" => bots::reset_context(shared, params, key).await,
        "bot.files" => bot_files::get(shared, params).await,
        "bot.change_files" => bot_files::change(shared, params, key).await,
        "bot.memory" => memory::get(shared, params).await,
        "bot.change_memory" => memory::change(shared, params, key).await,
        "bot.tidy_memory" => memory::tidy(shared, params).await,
        "estop.trigger" => estop::trigger(shared, params, key).await,
        "estop.release" => estop::release(shared, params, key).await,
        "estop.status" => estop::status(shared).await,
        "work_item.create" => tasks::create(shared, params, key).await,
        "work_item.copy" => tasks::copy(shared, params, key).await,
        "session.continue" => tasks::go_on_from(shared, params, key).await,
        "work_item.submit" => tasks::submit(shared, params, key).await,
        "work_item.submitted" => tasks::submitted(shared, params).await,
        "work_item.board" => tasks::board(shared, params).await,
        "work_item.goals" => tasks::goals(shared).await,
        "session.outcomes" => {
            use sei_types::store::OutcomeStore;
            let target = params["target"].as_str().unwrap_or_default();
            let session = listener(&shared.store, target).await?.session_id;
            let led_to = sei_store::TaskStore::led_to(&shared.store, session.agent()).await?;
            Ok(
                json!({ "outcomes": shared.store.outcomes(session.agent()).await?, "led_to": led_to }),
            )
        }
        "work_item.deliver" => deliveries::deliver(shared, &shared.store, params, key).await,
        "work_item.failures" => tasks::failures(shared, params).await,
        "work_item.note_failure" => tasks::note_failure(shared, params).await,
        "race.start" => race::start(shared, params, key).await,
        "race.get" => race::get(shared, params).await,
        "review.start" => review::start(shared, params).await,
        "review.get" => review::get(shared, params).await,
        "race.pick" => race::picked(shared, params, key).await,
        "race.unpick" => race::unpick(shared, params, key).await,
        "race.auto_pick" => race::auto_pick(shared, params).await,
        "project.apply" => deliveries::apply(shared, params).await,
        "work_item.schedule" => tasks::schedule(shared, params, key).await,
        "work_item.unwatch" => tasks::unwatch(shared, params, key).await,
        "work_item.follow_pull" => tasks::follow(shared, params).await,
        "work_item.approve" | "work_item.complete" | "work_item.cancel" | "work_item.update"
        | "work_item.look" | "work_item.allow" | "work_item.end" | "work_item.lead"
        | "work_item.promote" | "work_item.resume" | "work_item.edit" => {
            tasks::change(shared, method, params, key).await
        }
        "feed.list" => feed::list(shared, params).await,
        "feed.guesses" => attention::guesses(shared).await,
        "account.list" => accounts::list(shared).await,
        "account.rotate" => accounts::rotate(shared, params).await,
        "account.reopen" => accounts::reopen(shared, params).await,
        "attention.get" => attention::get(shared).await,
        "attention.set_mode" => attention::set(shared, params).await,
        "feed.respond" => feed::respond(shared, params, key).await,
        "push.register" => push::register(shared, params).await,
        "push.confirm" => push::confirm(shared, params).await,
        "push.status" => push::status(shared).await,
        "push.unregister" => push::unregister(shared, params).await,
        "tools.add" => tools::add(shared, params).await,
        "tools.list" => Ok(json!({ "servers": tools::all(shared).await? })),
        "tools.look" => tools::look(shared, params).await,
        "tools.approve" => tools::approve(shared, params).await,
        "tools.remove" => tools::remove(shared, params).await,
        "protocol.list" => Ok(protocols::list(shared)),
        "protocol.use" => protocols::choose(shared, params).await,
        "protocol.stop" => protocols::stop(shared, params).await,
        "protocol.withdraw" => protocols::withdraw(shared, params).await,
        "protocol.restore" => protocols::restore(shared, params).await,
        "plugin.look" => plugins::look(shared, params).await,
        "plugin.decide" => plugins::decide(shared, params).await,
        "plugin.update" => plugins::update(shared, params).await,
        "plugin.follow" => plugins::follow(shared, params).await,
        "plugin.refuse" => plugins::refuse(shared, params).await,
        "plugin.list" => plugins::list(shared, params).await,
        "plugin.remove" => plugins::remove(shared, params).await,
        "plugin.bind" => plugins::bind(shared, params).await,
        "plugin.unbind" => plugins::unbind(shared, params).await,
        "plugin.calls" => plugins::calls(shared, params).await,
        "plugin.on" => flows::add(shared, params).await,
        "plugin.off" => flows::end(shared, params).await,
        "plugin.flows" => flows::list(shared, params).await,
        "plugin.hook" => guards::add(shared, params).await,
        "plugin.unhook" => guards::end(shared, params).await,
        "plugin.hooks" => guards::list(shared, params).await,
        "plugin.allow" => requests::allow(shared, params).await,
        "plugin.disallow" => requests::end(shared, params).await,
        "plugin.requests" => requests::list(shared, params).await,
        "plugin.kept" => plugins::kept(shared, params).await,
        "plugin.panels" => panels::list(shared).await,
        "plugin.panel" => panels::open(shared, params).await,
        "plugin.press" => panels::press(shared, params).await,
        "panel.list" => drafts::list(shared, params).await,
        "panel.draft" => drafts::read(shared, params).await,
        "panel.edit" => drafts::edit(shared, params, key).await,
        "panel.clear" => drafts::clear(shared, params).await,
        "panel.close" => drafts::close(shared, params).await,
        "panel.move" => drafts::change(shared, params).await,
        "panel.allow" => drafts::allow(shared, params).await,
        "tool.list" => calls::list(shared, params).await,
        "tool.take" => calls::take(shared, params).await,
        "tool.answer" => calls::answer(shared, params).await,
        "tool.allow" => calls::allow(shared, params).await,
        "tool.settle" => calls::settle(shared, params).await,
        "plugin.restore" => plugins::restore(shared, params).await,
        "plugin.clear" => plugins::clear(shared, params).await,
        "channel.connect" => channels::connect(shared, params).await,
        "channel.remove" => channels::remove(shared, params).await,
        "channel.list" => channels::list(shared).await,
        "channel.messages" => channels::messages(shared, params).await,
        "channel.events" => channels::events(shared, params).await,
        "channel.reply" => channels::reply(shared, params, key).await,
        "channel.cancel" => channels::cancel(shared, params).await,
        "gate.list" => tasks::gates(shared, params).await,
        "gate.resolve" => tasks::answer(shared, params, key).await,
        "diary.erase_event" | "agent.purge" | "bot.erase_file" | "project.erase_file" => {
            purge::ask(shared, method, params).await
        }
        "project.register" => {
            let path = params["path"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "path is required"))?;
            let (path, host) = (std::path::PathBuf::from(path), shared.host);
            let identity =
                tokio::task::spawn_blocking(move || crate::project::identify(&path, host))
                    .await
                    .map_err(internal)?
                    .map_err(|e| error(ErrorCode::InvalidParams, &e.to_string()))?;
            let request = ProjectRegistration {
                // Without a key the call cannot be retried safely; it still registers once.
                idempotency_key: key.unwrap_or_else(|| ulid::Ulid::generate().to_string()),
                canonical_key: identity.canonical_key,
                kind: identity.kind,
                title: identity.title,
                root_path: identity.root_path,
            };
            let project = shared
                .store
                .register_project(&StoreCaller::Host, &request)
                .await?;
            Ok(serde_json::to_value(project).map_err(internal)?)
        }
        // Both are state changes, so a retry converges without a receipt.
        "project.remove" => {
            let id = project_id(params)?;
            shared.store.remove_project(&StoreCaller::Host, id).await?;
            Ok(json!({ "project_id": id, "removed": true }))
        }
        "project.adopt" => give_project(shared, params).await,
        "project.archive" => {
            let id = project_id(params)?;
            // What runs ends first. A project that is archived already stays as it is.
            let all = shared.store.projects().await?;
            let archived =
                (all.iter()).any(|(p, state)| p.project_id == id && state.archived_at.is_some());
            if !archived {
                let stop = json!({ "project_id": id });
                // The key of the request is taken by the request itself.
                let key = ulid::Ulid::generate().to_string();
                estop::trigger(shared, &stop, Some(key)).await?;
            }
            (shared.store.archive_project(&StoreCaller::Host, id)).await?;
            Ok(json!({ "project_id": id, "archived": true }))
        }
        "project.restore" => {
            let project = shared
                .store
                .restore_project(&StoreCaller::Host, project_id(params)?)
                .await?;
            Ok(serde_json::to_value(project).map_err(internal)?)
        }
        "project.harness_env" => {
            let id = project_id(params)?;
            let names = match params.get("allow") {
                Some(allow) => {
                    let names: Vec<String> =
                        serde_json::from_value(allow.clone()).map_err(|_| {
                            error(ErrorCode::InvalidParams, "allow must be a list of names")
                        })?;
                    shared
                        .store
                        .set_harness_env(&StoreCaller::Host, id, names)
                        .await?;
                    // A process still holding a value whose approval was withdrawn must go.
                    let allowed = shared.store.harness_env(id).await?;
                    release(shared, |loaded| {
                        loaded.runtime.project == Some(id)
                            && !loaded.runtime.env.iter().all(|n| allowed.contains(n))
                    })
                    .await;
                    allowed
                }
                None => shared.store.harness_env(id).await?,
            };
            Ok(json!({ "project_id": id, "harness_env": names }))
        }
        "project.outbound" => {
            let id = project_id(params)?;
            let grants = match params.get("allow") {
                Some(allow) => {
                    let grants: Vec<sei_types::policy::OutboundGrant> =
                        serde_json::from_value(allow.clone())
                            .map_err(|e| error(ErrorCode::InvalidParams, &e.to_string()))?;
                    shared.proxy.check(&grants)?;
                    (shared.store.set_outbound(&StoreCaller::Host, id, grants)).await?
                }
                None => shared.store.outbound(id).await?,
            };
            Ok(json!({ "project_id": id, "outbound": grants }))
        }
        "project.settings" => settings(shared, params).await,
        "project.context" => memory::context(shared, params).await,
        "project.files" => library::list(shared, params).await,
        "project.put_file" => library::put(shared, params).await,
        "project.read_file" => library::read(shared, params).await,
        "project.remove_file" => library::remove(shared, params).await,
        "project.results" => {
            let id = project_id(params)?;
            let to = (params["share"].as_bool(), params["read"].as_bool());
            let is = match to {
                (None, None) => shared.store.sharing(id).await?,
                to => shared.store.set_sharing(&StoreCaller::Host, id, to).await?,
            };
            Ok(json!({ "project_id": id, "share": is.share, "read": is.read }))
        }
        "result.list" => Ok(json!(shared.store.results(project_id(params)?).await?)),
        "result.judge" => {
            let (Some(result), Some(holds)) =
                (params["result"].as_str(), params["holds"].as_bool())
            else {
                return Err(error(
                    ErrorCode::InvalidParams,
                    "result and holds are required",
                ));
            };
            (shared.store.judge_result(&StoreCaller::Host, result, holds)).await?;
            shared.alarm.notify_one();
            Ok(json!({ "result": result, "holds": holds }))
        }
        "outbound.list" => {
            let open = shared.store.open_effects().await?;
            Ok(json!({ "outbound": open }))
        }
        "outbound.settle" => {
            let (Some(id), Some(arrived)) =
                (params["operation_id"].as_str(), params["arrived"].as_bool())
            else {
                return Err(error(
                    ErrorCode::InvalidParams,
                    "operation_id and arrived are required",
                ));
            };
            Ok(json!(proxy::git::settle(shared, id, arrived).await?))
        }
        "project.list" => {
            let mut all = Vec::new();
            for (project, more) in shared.store.projects().await? {
                if project.canonical_key == LOOSE {
                    continue;
                }
                let target = GrantTarget::Project(project.project_id);
                if let Caller::Device(device) = shared.caller
                    && !terminal::sees(shared, device, target).await?
                {
                    continue;
                }
                all.push((project, more));
            }
            let all = all.into_iter();
            let shown = all.map(|(p, state)| {
                let mut shown = json!(state);
                shown["project_id"] = json!(p.project_id);
                shown["path"] = json!(p.root_path);
                shown
            });
            Ok(shown.collect())
        }
        "project.inspect" => {
            let project = shared.store.project(project_id(params)?).await?;
            let path = shared.path.clone();
            let root = std::path::PathBuf::from(&project.root_path);
            let (review, approved) = tokio::task::spawn_blocking(move || {
                Ok::<_, io::Error>((
                    crate::trust::review(&root)?,
                    crate::trust::approved(&path, &project)?.is_some(),
                ))
            })
            .await
            .map_err(internal)?
            .map_err(refusal)?;
            Ok(json!({ "config": review, "config_approved": approved }))
        }
        "project.approve_config" => {
            let project = shared.store.project(project_id(params)?).await?;
            let reviewed = params["config_sha256"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "config_sha256 is required"))?
                .to_owned();
            let _serial = shared.trust.lock().await;
            let path = shared.path.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::trust::approve(&path, &project, &reviewed)
            })
            .await
            .map_err(internal)?;
            match outcome {
                Ok(review) => Ok(json!({ "config": review, "config_approved": true })),
                Err(crate::trust::TrustError::Changed(review)) => Err(SeiError {
                    details: Some(json!({ "config": review })),
                    ..error(
                        ErrorCode::Conflict,
                        "the configuration changed; review it again",
                    )
                }),
                Err(crate::trust::TrustError::SelfGranting) => Err(error(
                    ErrorCode::ScopeForbidden,
                    "the Space directory is inside this project; a repository cannot approve itself",
                )),
                Err(crate::trust::TrustError::Io(e)) => Err(refusal(e)),
            }
        }
        "workspace.create" => {
            let kind = match params["checkout"].as_str().unwrap_or("local") {
                "local" => CheckoutKind::LocalCheckout,
                "worktree" | "sandbox" => CheckoutKind::Worktree,
                "dir" => CheckoutKind::Directory,
                "task_folder" => CheckoutKind::TaskFolder,
                _ => {
                    return Err(error(
                        ErrorCode::InvalidParams,
                        "checkout must be local, worktree, sandbox, dir or task_folder",
                    ));
                }
            };
            let repos = params["repos"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| r.as_str().and_then(|r| r.parse().ok()))
                .collect::<Option<Vec<ProjectId>>>()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "repos must be project IDs"))?;
            let mut sources = Vec::new();
            for id in repos.iter().filter(|_| kind == CheckoutKind::TaskFolder) {
                sources.push(shared.workspaces.own(&shared.store.project(*id).await?));
            }
            let worker = hosts::chosen(shared, params).await?;
            let opened = shared
                .workspaces
                .create(
                    &StoreCaller::Host,
                    project_id(params)?,
                    params["title"].as_str().map(str::to_owned),
                    kind,
                    params["checkout"] == "sandbox",
                    params["base"].as_str().map(str::to_owned),
                    sources,
                    key.unwrap_or_else(|| ulid::Ulid::generate().to_string()),
                )
                .await?;
            if let Some(worker) = worker {
                use sei_store::HostStore;
                (shared.store.put_on(opened.workspace.workspace_id, worker)).await?;
            }
            serde_json::to_value(opened).map_err(internal)
        }
        "workspace.sandbox" => shared.workspaces.sandbox(workspace_id(params)?).await,
        "workspace.inspect_hooks" => shared.workspaces.hooks_review(workspace_id(params)?).await,
        "workspace.approve_hooks" => {
            let reviewed = params["config_sha256"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::InvalidParams, "config_sha256 is required"))?;
            shared
                .workspaces
                .approve_hooks(workspace_id(params)?, reviewed.to_owned())
                .await
        }
        "workspace.settle" => shared.workspaces.settle(workspace_id(params)?).await,
        "workspace.archive" => {
            let reason = params["reason"].as_str().unwrap_or_default();
            let force = params["force"] == true;
            remove_workspace(shared, workspace_id(params)?, reason, force).await
        }
        "checkpoint.list" => {
            let list = shared.store.checkpoints(workspace_id(params)?).await?;
            serde_json::to_value(list).map_err(internal)
        }
        "checkpoint.create" => {
            let workspace = workspace_id(params)?;
            let agent = match params["session_id"].as_str() {
                Some(id) => (id.parse().map(SessionId::agent)).map_err(|_| {
                    error(ErrorCode::InvalidParams, "session_id is not a Session ID")
                })?,
                // The agent whose series the workspace last added to.
                None => shared
                    .store
                    .checkpoints(workspace)
                    .await?
                    .last()
                    .map(|c| c.agent_id)
                    .ok_or_else(|| {
                        error(
                            ErrorCode::InvalidParams,
                            "no agent has worked here yet; pass --agent",
                        )
                    })?,
            };
            let note = params["note"]
                .as_str()
                .map(|n| n.chars().take(1_000).collect());
            let made = shared
                .checkpoints
                .capture_noted(
                    workspace,
                    agent,
                    sei_types::schema::CheckpointKind::Manual,
                    None,
                    note,
                )
                .await?;
            serde_json::to_value(made).map_err(internal)
        }
        "checkpoint.diff" => {
            let id = |key: &str| {
                params[key].as_str().map(|id| {
                    id.parse()
                        .map_err(|_| error(ErrorCode::InvalidParams, "not a checkpoint ID"))
                })
            };
            let from =
                id("from").ok_or_else(|| error(ErrorCode::InvalidParams, "from is required"))??;
            shared.checkpoints.diff(from, id("to").transpose()?).await
        }
        "checkpoint.rollback" => {
            let id = params["checkpoint_id"]
                .as_str()
                .and_then(|id| id.parse().ok())
                .ok_or_else(|| error(ErrorCode::InvalidParams, "checkpoint_id is required"))?;
            let result = shared.checkpoints.rollback(id).await;
            // Inputs that came free meanwhile had to wait for it.
            queue::pump_all(shared).await;
            result
        }
        _ => Err(error(ErrorCode::InvalidParams, "unknown method")),
    }
}

/// The actor recorded for cleanup requested over the local, same-user socket.
const LOCAL_OWNER: &str = "owner@local";

fn workspace_id(params: &Value) -> Result<WorkspaceId, SeiError> {
    params["workspace_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| {
            error(
                ErrorCode::InvalidParams,
                "workspace_id has to be the full ID of a workspace",
            )
        })
}

/// The project's approved names among `requested`, refused before anything is created, and
/// the redactor for this project's known secrets. Without a project it is for a Bot: it gets no
/// variable, and the secrets of every project are known.
async fn approved_env(
    shared: &Shared,
    project: impl Into<Option<ProjectId>>,
    params: &Value,
) -> Result<(Vec<String>, Arc<sei_worker::stream::Redactor>), SeiError> {
    let requested: Vec<String> = params["pass_env"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| {
            n.as_str()
                .map(str::to_owned)
                .ok_or_else(|| error(ErrorCode::InvalidParams, "pass_env must be names"))
        })
        .collect::<Result<_, _>>()?;
    if let Some(kept) = requested.iter().find(|n| shared.proxy.keeps(n)) {
        return Err(error(
            ErrorCode::ScopeForbidden,
            &format!(
                "{kept} is a credential in config.toml, so no harness gets it; allow what it may \
                 be used for with `sei project outbound`"
            ),
        ));
    }
    let approved = match project.into() {
        Some(project) => shared.store.harness_env(project).await?,
        None if !requested.is_empty() => {
            return Err(error(
                ErrorCode::ScopeForbidden,
                "a Bot gets no environment variables; what it starts gets those of its project",
            ));
        }
        None => bots::every_name(shared).await?,
    };
    let refused: Vec<&str> = requested
        .iter()
        .filter(|n| !approved.contains(n))
        .map(String::as_str)
        .collect();
    if !refused.is_empty() {
        return Err(error(
            ErrorCode::ScopeForbidden,
            &format!(
                "not approved for this project: {}; an Owner can allow them with `sei project env`",
                refused.join(", ")
            ),
        ));
    }
    let secrets = (approved.iter())
        .filter_map(|n| shared.ambient.get(n).cloned())
        .chain(shared.proxy.known(&shared.ambient).await);
    Ok((requested, sei_worker::stream::Redactor::new(secrets)))
}

/// The prompt as it may be stored: the whole input redacted, before any part is persisted.
fn clean_prompt(prompt: &str, redactor: &Arc<sei_worker::stream::Redactor>) -> String {
    redactor.all(prompt).text.trim().to_owned()
}

/// Whether somebody waits for it at a terminal. That is the local client's word, and every local
/// client is this user. A device's request never gets here saying so.
fn attended(params: &Value) -> bool {
    params["interactive"] == true && params["background"] != true
}

/// The CLI to run and the project's own instructions for it, before anything about the
/// request is stored.
async fn prepare(
    shared: &Shared,
    project: impl Into<Option<ProjectId>>,
    harness: &str,
    sandboxed: bool,
    params: &Value,
) -> Result<(std::path::PathBuf, Option<String>), SeiError> {
    if harness == "pi" && !sandboxed && !attended(params) {
        return Err(error(
            ErrorCode::ScopeForbidden,
            "Pi has no sandbox of its own, so outside one of Sei's it runs only while you wait for \
             it at a terminal, not in the background, from a script or for another agent",
        ));
    }
    if harness == "opencode" && !sandboxed {
        return Err(error(
            ErrorCode::ScopeForbidden,
            "OpenCode runs its own tools without asking Sei, so it runs only in a workspace that \
             is a sandbox",
        ));
    }
    if program_name(harness).is_none() && !harness.starts_with(harnesses::PLUGIN) {
        return Err(match shared.providers.uncontained(harness) {
            Some(why) => error(ErrorCode::ScopeForbidden, &why),
            None => error(
                ErrorCode::InvalidParams,
                &format!("no turn can run on {harness}; use codex, claude, pi or opencode"),
            ),
        });
    }
    let project = project.into();
    let instructions = instructions(shared, project).await?;
    if sandboxed && shared.hosts.has(harness) {
        // It may run there, and what is to be known of it is asked once the turn has its place.
        let told = program_name(harness).and_then(|told| shared.ambient.get(told));
        let kept = updates::engines::choose(shared, harness, &Brought::default()).await;
        let here = match harness {
            _ if let Ok(Some((_, at))) = kept => Ok(at),
            "opencode" => shared.providers.opencode(told),
            _ => shared.providers.ready(harness, told).await,
        };
        return Ok((here.unwrap_or_else(|_| harness.into()), instructions));
    }
    let at = match project {
        Some(project) => Some(shared.store.project(project).await?.root_path.into()),
        None => None,
    };
    let env: Vec<String> = serde_json::from_value(params["pass_env"].clone()).unwrap_or_default();
    let (hold, brought) = (Hold::of(project, sandboxed), Brought::new(&env, at));
    let ready = harnesses::ready(shared, project, harness, hold, &brought).await;
    let chain = ready.map_err(|why| error(ErrorCode::ProviderPreflightFailed, &why))?;
    Ok((chain.program, instructions))
}

async fn instructions(
    shared: &Shared,
    project: Option<ProjectId>,
) -> Result<Option<String>, SeiError> {
    let Some(project) = project else {
        return Ok(None);
    };
    let root = shared.store.project(project).await?.root_path;
    crate::project::local_instructions(Path::new(&root))
        .map_err(|e| error(ErrorCode::InvalidParams, &format!("AGENTS.local.md: {e}")))
}

impl Shared {
    /// [`Self::hold`] for a new turn, whoever wants it. None starts while a successor waits.
    fn begin(&self, place: &Place) -> Result<Option<crate::checkpoint::TurnHold>, SeiError> {
        match self.life.lock().unwrap().phase {
            Phase::Serving => {}
            Phase::Draining => return Err(draining()),
            Phase::Closed | Phase::Stopping => return Err(shutting_down()),
        }
        self.hold(place)
    }

    /// A turn's share of the lock on its files, if it has any.
    fn hold(&self, place: &Place) -> Result<Option<crate::checkpoint::TurnHold>, SeiError> {
        let hold = |checkout| self.checkpoints.hold(checkout);
        place.checkout.map(hold).transpose()
    }

    /// The values of approved variables, or why some are not there.
    fn values(&self, names: &[String]) -> Result<Vec<Variable>, String> {
        let missing: Vec<&str> = (names.iter().map(String::as_str))
            .filter(|n| !self.ambient.contains_key(*n))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "the running daemon was started without {}. Run `sei daemon stop`, then try again \
                 from where that is set",
                missing.join(", ")
            ));
        }
        let values = names.iter().filter_map(|n| Some((n, self.ambient.get(n)?)));
        Ok(values.map(|(n, v)| (n.into(), v.into())).collect())
    }
}

/// An environment variable and its value.
type Variable = (std::ffi::OsString, std::ffi::OsString);

fn sandboxed(workspace: &sei_types::store::WorkspaceView) -> bool {
    sei_types::sandbox::place(Path::new(&workspace.root_path)).is_some()
}

/// The variable that names another program for this harness.
pub(crate) fn program_name(harness: &str) -> Option<&'static str> {
    Some(match harness {
        "codex" => "SEI_CODEX_BIN",
        "claude" => "SEI_CLAUDE_BIN",
        "pi" => "SEI_PI_BIN",
        "opencode" => "SEI_OPENCODE_BIN",
        _ => return None,
    })
}

/// Remove a workspace, and its folder where Sei made that and nothing would be lost with it.
async fn remove_workspace(
    shared: &Arc<Shared>,
    workspace: sei_types::id::WorkspaceId,
    reason: &str,
    force: bool,
) -> Result<Value, SeiError> {
    let here = |loaded: &Loaded| loaded.runtime.session.workspace_id == Some(workspace);
    for session in shared.slots.keys() {
        if !force
            && let Some(mut lease) = shared.slots.try_acquire(&session)
            && let Some(loaded) = lease.loaded()
            && here(loaded)
            && loaded.hold.count() > 0
        {
            return Err(error(
                ErrorCode::Conflict,
                &format!("Session {session} still has background work here; stop it first"),
            ));
        }
    }
    release(shared, here).await;
    // Every local connection passed the same-user check at accept.
    let archived = (shared.workspaces)
        .archive(
            &StoreCaller::Host,
            workspace,
            Some(LOCAL_OWNER),
            reason,
            force,
        )
        .await?;
    serde_json::to_value(archived).map_err(internal)
}

/// Show how a project works, after changing what the request names.
async fn settings(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let known = [
        "project_id",
        "title",
        "harness",
        "model",
        "effort",
        "any_harness",
        "goes_on_after_limit",
        "quiet",
        "follows_pulls",
        "add_repository",
        "drop_repository",
        "instructions",
        "no_instructions",
    ];
    knows(params, &known)?;
    let id = project_id(params)?;
    let before = shared.store.project_settings(id).await?;
    let mut to = before.clone();
    let wrong = |what: &str| error(ErrorCode::InvalidParams, what);
    if let Some(title) = params["title"].as_str() {
        let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
        to.title = clean_prompt(title, &redactor);
    }
    if params["any_harness"] == true {
        to.works_on = None;
    }
    let (model, effort) = (model(params)?, effort(params)?);
    match params["harness"].as_str() {
        Some(harness) => {
            if program_name(harness).is_none() && !harness.starts_with(harnesses::PLUGIN) {
                return Err(wrong("work runs on codex, claude, pi or opencode"));
            }
            to.works_on = Some(Choice {
                provider: harness.to_owned(),
                model,
                effort,
            });
        }
        None if model.is_some() || effort.is_some() => {
            return Err(wrong("a model or an effort needs the harness it is for"));
        }
        None => {}
    }
    for (name, to) in [
        ("goes_on_after_limit", &mut to.goes_on_after_limit),
        ("quiet", &mut to.quiet),
        ("follows_pulls", &mut to.follows_pulls),
    ] {
        if !params[name].is_null() {
            let said = params[name].as_bool();
            *to = said.ok_or_else(|| wrong("it is either on or off"))?;
        }
    }
    if params["no_instructions"] == true {
        to.instructions = None;
    }
    if let Some(text) = params["instructions"].as_str() {
        let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
        to.instructions = Some(clean_prompt(text, &redactor));
    }
    if let Some(path) = params["add_repository"].as_str() {
        let (path, host) = (std::path::PathBuf::from(path), shared.host);
        let found = tokio::task::spawn_blocking(move || crate::reach::repository(&path, host));
        let found = found.await.map_err(internal)??;
        if !to.repositories.contains(&found) {
            to.repositories.push(found);
        }
    }
    if let Some(name) = params["drop_repository"].as_str() {
        let left = to.repositories.len();
        to.repositories.retain(|one| one.name != name);
        if to.repositories.len() == left {
            return Err(wrong(
                "the project has no other repository of that name; its own folder always stays",
            ));
        }
    }
    if to != before {
        let done = shared
            .store
            .set_project_settings(&StoreCaller::Host, id, &to);
        done.await?;
        shared.alarm.notify_one();
    }
    let lead = shared.store.project(id).await?.coordinator_id;
    let lead = bots::one(shared, &lead.to_string()).await?;
    Ok(json!({ "project_id": id, "settings": to,
        "coordinator": { "slug": lead.slug, "choice": lead.choice } }))
}

/// Accept one turn on a new Session of the project's coordinator.
async fn accept_exec(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<(Value, Option<Launch>), SeiError> {
    let key = key.ok_or_else(|| {
        error(
            ErrorCode::InvalidParams,
            "session.exec needs an idempotency key",
        )
    })?;
    let prompt = params["prompt"]
        .as_str()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "prompt is required"))?;
    let existing = match params["workspace_id"].as_str() {
        Some(_) => Some(shared.store.workspace(workspace_id(params)?).await?),
        None => None,
    };
    let project = match &existing {
        Some(workspace) => workspace.project_id,
        None if params["project_id"].is_null() => loose(shared).await?,
        None => project_id(params)?,
    };
    let (requested, redactor) = approved_env(shared, project, params).await?;
    // Nothing of the raw input is stored: the title, history and receipt see only this.
    let stored = clean_prompt(prompt, &redactor);
    if stored.is_empty() {
        return Err(error(ErrorCode::InvalidParams, "prompt is required"));
    }
    let title: String = stored.chars().take(60).collect();
    let choice = picks(shared, project, params).await?;
    let sandboxed = existing.as_ref().is_some_and(sandboxed);
    let (program, instructions) =
        prepare(shared, project, &choice.provider, sandboxed, params).await?;
    let workspace = match existing {
        Some(workspace) => workspace,
        None if params["project_id"].is_null() => {
            // The same for the same request, and nothing of what it says.
            let name = &format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&key))[..12];
            let at = shared.path.join("loose").join(name);
            sei_os::fs::home(&at).map_err(internal)?;
            tasks::folder(shared, project, at, format!("{key}/workspace"), &title).await?
        }
        None => own_checkout(shared, project, &[], (false, None), &title, &key).await?,
    };
    // Refused while a rollback is changing the checkout, before the input is accepted.
    let hold = shared.checkpoints.hold(workspace.checkout_id)?;
    let gate = crate::verify::Gate::requested(params, &workspace.root_path, &redactor).await?;
    let session = shared
        .store
        .delegate_session(
            &StoreCaller::Host,
            &SessionDelegation {
                attach: attachments::asked(params)?,
                idempotency_key: key,
                workspace_id: workspace.workspace_id,
                title,
                provider: choice.provider.clone(),
                model: choice.model.clone(),
                effort: choice.effort.clone(),
                prompt: stored,
                verify: gate.as_ref().map(crate::verify::Gate::request),
            },
        )
        .await?;
    remember(shared, params, session.session_id.agent());
    let result = json!({ "session": session, "workspace_id": workspace.workspace_id,
        "harness": choice.provider });
    if !session.fresh {
        // A retry never runs or sends anything again; the original outcome is where it ran.
        return Ok((result, None));
    }
    Ok((
        result,
        Some(Launch {
            session,
            prompt: shared.proxy.without(prompt, &shared.ambient).await,
            hold: Some(hold),
            gate,
            place: Place {
                project: Some(project),
                checkout: Some(workspace.checkout_id),
                cwd: workspace.root_path,
                requested,
                choice,
                program,
                instructions,
                told: None,
                allow: Vec::new(),
                reads: None,
                repo: None,
            },
            joined: None,
        }),
    ))
}

/// The project that keeps what belongs to none, made when it is first needed.
async fn loose(shared: &Shared) -> Result<ProjectId, SeiError> {
    let known = shared.store.projects().await?;
    if let Some((project, _)) = known.iter().find(|(p, _)| p.canonical_key == LOOSE) {
        return Ok(project.project_id);
    }
    let root = shared.path.join("loose");
    sei_os::fs::home(&root).map_err(internal)?;
    let request = ProjectRegistration {
        idempotency_key: LOOSE.into(),
        canonical_key: LOOSE.into(),
        kind: sei_types::schema::ProjectKind::Folder,
        title: "No project".into(),
        root_path: root.to_string_lossy().into_owned(),
    };
    let made = (shared.store.register_project(&StoreCaller::Host, &request)).await?;
    Ok(made.project_id)
}

/// Give what belongs to no project one: a new one in the folder that it worked in, or one that is there.
async fn give_project(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    knows(params, &["target", "project_id", "title"])?;
    let target = params["target"].as_str().unwrap_or_default();
    let session = resolve(&shared.store, target).await?;
    let to = match (
        params["title"].as_str().map(str::trim),
        &params["project_id"],
    ) {
        (None, Value::String(_)) => Adopt::Into(project_id(params)?),
        (Some(title), Value::Null) if !title.is_empty() => {
            let workspace = session.workspace_id.ok_or_else(|| {
                error(ErrorCode::InvalidParams, "only a Session can get a project")
            })?;
            let at = shared.store.workspace(workspace).await?.root_path;
            let (at, host) = (std::path::PathBuf::from(at), shared.host);
            let found = tokio::task::spawn_blocking(move || crate::project::identify(&at, host));
            let found = found.await.map_err(internal)?;
            let found = found.map_err(|e| error(ErrorCode::InvalidParams, &e.to_string()))?;
            Adopt::New(ProjectRegistration {
                idempotency_key: ulid::Ulid::generate().to_string(),
                canonical_key: found.canonical_key,
                kind: found.kind,
                title: title.into(),
                root_path: found.root_path,
            })
        }
        _ => {
            return Err(error(
                ErrorCode::InvalidParams,
                "name either a project that is there or a new one",
            ));
        }
    };
    let project = (shared
        .store
        .adopt(&StoreCaller::Host, session.session_id.agent(), &to))
    .await?;
    shared.alarm.notify_one();
    Ok(json!({ "session_id": session.session_id, "project": project }))
}

/// The project's own checkout, the default local isolation, or a sandbox of its own. `named` are
/// the repositories to work in: of another than the project's own there is always a copy.
async fn own_checkout(
    shared: &Shared,
    project: ProjectId,
    named: &[sei_types::store::Repository],
    (sandbox, base): (bool, Option<String>),
    title: &str,
    key: &str,
) -> Result<sei_types::store::WorkspaceView, SeiError> {
    let own = shared.store.project(project).await?;
    if named.len() > 1 && (sandbox || base.is_some()) {
        return Err(error(
            ErrorCode::InvalidParams,
            "work in several repositories gets a copy of each as it is now, and no sandbox",
        ));
    }
    let sources: Vec<_> = (named.iter())
        .map(|one| shared.workspaces.source(&own, one))
        .collect();
    let opened = shared.workspaces.create(
        &StoreCaller::Host,
        project,
        Some(title.to_owned()),
        match named {
            [_, _, ..] => CheckoutKind::TaskFolder,
            [one] if one.path != own.root_path => CheckoutKind::Worktree,
            _ if sandbox || base.is_some() => CheckoutKind::Worktree,
            _ => CheckoutKind::LocalCheckout,
        },
        sandbox,
        base,
        sources,
        format!("{key}/workspace"),
    );
    Ok(opened.await?.workspace)
}

/// Accept another turn on an existing Session. Its prompt, if any, is sent only after the
/// native session resumed.
async fn accept_resume(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<(Value, Option<Launch>), SeiError> {
    let key = key.ok_or_else(|| {
        error(
            ErrorCode::InvalidParams,
            "session.resume needs an idempotency key",
        )
    })?;
    let summary = resolve(&shared.store, params["target"].as_str().unwrap_or_default()).await?;
    let session_id = summary.session_id;
    let asked = asked(params, &summary)?;
    let switch = asked.is_some();
    let Ready {
        place,
        redactor,
        workspace,
    } = continuation(shared, summary, asked, params).await?;
    let hold = shared.begin(&place)?;
    // Resuming only to watch is `attach`; a resumed turn always has something to send.
    let prompt = params["prompt"]
        .as_str()
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "prompt is required"))?;
    let stored = Some(clean_prompt(prompt, &redactor)).filter(|p| !p.is_empty());
    let rebuild = params["rebuild"] == true;
    let session = shared
        .store
        .resume_session(
            &StoreCaller::Host,
            &sei_types::store::SessionResumption {
                attach: attachments::asked(params)?,
                idempotency_key: key,
                session_id,
                provider: place.choice.provider.clone(),
                model: place.choice.model.clone(),
                effort: place.choice.effort.clone(),
                switch,
                prompt: stored,
                author: sei_types::schema::ActorKind::User,
                rebuild,
            },
        )
        .await
        .map_err(|e| match rebuild {
            true => explain(
                e,
                "the Session is running, or its last vendor session can still be continued; \
                 resume it without a rebuild",
            ),
            false => explain(e, CANNOT_CONTINUE),
        })?;
    remember(shared, params, session.session_id.agent());
    let result = json!({ "session": session, "workspace_id": workspace,
        "harness": place.choice.provider });
    if !session.fresh {
        return Ok((result, None));
    }
    Ok((
        result,
        Some(Launch {
            session,
            prompt: shared.proxy.without(prompt, &shared.ambient).await,
            hold,
            gate: None,
            place,
            joined: None,
        }),
    ))
}

fn model(params: &Value) -> Result<Option<String>, SeiError> {
    known_to_harness(params, "model")
}

/// How much the model is to think. Whether it can is known only once the harness runs.
fn effort(params: &Value) -> Result<Option<String>, SeiError> {
    known_to_harness(params, "effort")
}

fn known_to_harness(params: &Value, what: &str) -> Result<Option<String>, SeiError> {
    let named = params[what].as_str().map(str::trim);
    match named {
        // It becomes an argument of the harness's own command.
        Some(named) if named.is_empty() || named.starts_with('-') => Err(error(
            ErrorCode::InvalidParams,
            &format!("{what} must be a name the harness knows"),
        )),
        named => Ok(named.map(str::to_owned)),
    }
}

/// What a new Session of the project runs on: what the request names, and else what is usual there.
/// Another harness or model than the usual one gets nothing of what was chosen for that.
async fn picks(shared: &Shared, project: ProjectId, params: &Value) -> Result<Choice, SeiError> {
    let usual = shared.store.project_settings(project).await?.works_on;
    let usual = usual.unwrap_or_else(|| Choice {
        provider: "codex".into(),
        model: None,
        effort: None,
    });
    let (model, effort) = (model(params)?, effort(params)?);
    let named = params["harness"].as_str().map(str::to_owned);
    Ok(match (named, model) {
        (None, None) => Choice {
            effort: effort.or(usual.effort),
            ..usual
        },
        (named, model) => Choice {
            provider: named.unwrap_or(usual.provider),
            model,
            effort,
        },
    })
}

/// What a request wants the Session to run on, if it says so. A model alone is for the harness
/// the Session is on, an effort alone for its model too; a harness alone chooses its own model.
fn asked(
    params: &Value,
    summary: &sei_types::store::SessionSummary,
) -> Result<Option<Choice>, SeiError> {
    let (harness, model, effort) = (params["harness"].as_str(), model(params)?, effort(params)?);
    if harness.is_none() && model.is_none() {
        return Ok(effort.map(|effort| Choice {
            effort: Some(effort),
            ..summary.next.clone()
        }));
    }
    let provider = harness.unwrap_or(&summary.next.provider).to_owned();
    Ok(Some(Choice {
        provider,
        model,
        effort,
    }))
}

/// End the turn that a Session has, and whatever it left running.
async fn stop(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let session: SessionId = params["session_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| {
            error(
                ErrorCode::InvalidParams,
                "stop needs a full Session ID; names never stop work",
            )
        })?;
    let session = session.agent();
    let expected = queue::turn_id(&params["expected_turn_id"])?;
    let only = |running: Option<sei_types::id::PhysicalSessionId>| match expected {
        Some(turn) if running != Some(turn) => Err(SeiError {
            details: Some(json!({ "current_turn_id": running })),
            ..error(
                ErrorCode::Conflict,
                "nothing was stopped: that turn is over",
            )
        }),
        _ => Ok(()),
    };
    // First, or the next input would start as soon as this turn ends.
    {
        use sei_store::QueueStore;
        only(shared.store.pause_queue(session, expected).await?)?;
        shared.queues.send_replace(());
    }
    let mut summary = listener(&shared.store, &session.to_string()).await?;
    let deadline = tokio::time::Instant::now() + crate::worker::STOP_GRACE;
    let turn = loop {
        let turn = shared.live.lock().unwrap().get(&session).cloned();
        // Accepted a moment ago, and about to be live.
        if turn.is_some() || summary.status != "running" || tokio::time::Instant::now() > deadline {
            break turn;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        summary = listener(&shared.store, &session.to_string()).await?;
    };
    let Some(turn) = turn else {
        use sei_store::TaskStore;
        // Between two steps a run has no turn.
        let run = (shared.store.drop_step(session, true, "it was stopped")).await?;
        if run.is_some() {
            shared.alarm.notify_one();
        }
        // No turn, but its process may still be running background work.
        let mut background = 0;
        // The gate is free or being settled; only a turn started just now holds it long.
        let Ok(mut lease) =
            tokio::time::timeout(crate::worker::STOP_GRACE, shared.slots.acquire(session)).await
        else {
            return Err(error(
                ErrorCode::Conflict,
                "a turn has just started; stop it again",
            ));
        };
        if let Some(loaded) = lease.loaded().take() {
            background = loaded.hold.count();
            unload(shared, loaded).await;
        }
        return Ok(
            json!({ "session_id": SessionId::from(session), "stopped": background > 0 || run.is_some(),
            "background_stopped": background, "status": summary.status, "run": run }),
        );
    };
    // It may have ended by itself, and somebody may have started another one.
    only(Some(turn.request))?;
    turn.stop();
    let mut done = turn.done.subscribe();
    let _ = done.wait_for(Option::is_some).await;
    let settled = done.borrow().clone().and_then(Result::ok);
    let outcome = settled.map(|settled| settled["outcome"].clone());
    Ok(json!({ "session_id": SessionId::from(session), "stopped": true, "outcome": outcome }))
}

/// Choose what the Session's next inputs run on. A harness that could not run now changes
/// nothing. The conversation moves with the next input, not before. With `now`, the turn that runs is
/// stopped first, and a Task goes on at once on the new one.
async fn switch(shared: &View, params: &Value, key: Option<String>) -> Result<Value, SeiError> {
    let invalid = |message| error(ErrorCode::InvalidParams, message);
    let key = key.ok_or_else(|| invalid("agent.switch_provider needs an idempotency key"))?;
    let summary = resolve(&shared.store, params["target"].as_str().unwrap_or_default()).await?;
    let choice =
        asked(params, &summary)?.ok_or_else(|| invalid("name a harness, a model or an effort"))?;
    let session = summary.session_id;
    continuation(shared, summary, Some(choice.clone()), params).await?;
    // Asked again, what runs now may be what this started.
    let now = params["now"] == true && !shared.store.chose(&key).await?;
    let switched = (shared.store).choose(&StoreCaller::Host, &key, session.agent(), &choice);
    let switched = switched.await?;
    let mut told = json!(switched);
    if !now || switched.status != "running" {
        return Ok(told);
    }
    let task = shared.store.works_on(session.agent()).await?;
    told["stopped"] = stop(shared, &json!({ "session_id": session })).await?["stopped"].take();
    if let Some(task) = task {
        use sei_store::TaskStore;
        let found = shared.store.work_items(Some(task)).await?.pop();
        let last = found.and_then(|task| task.runs.into_iter().next());
        let names = last.map(|run| run.definition["pass_env"].clone());
        // It is looked at there whether all that the turn did outside is known.
        let asked = json!({ "work_item_id": task, "pass_env": names, "background": true });
        match tasks::accept_run(shared, &asked, Some(format!("{key}/now")), false).await {
            Ok((accepted, launch)) => {
                bots::go(shared, launch);
                told["run"] = accepted["run"].clone();
            }
            Err(e) => told["not_started"] = json!(e.message),
        }
    }
    Ok(told)
}

/// What another turn of an existing Session runs with.
struct Ready {
    place: Place,
    redactor: Arc<sei_worker::stream::Redactor>,
    workspace: Option<WorkspaceId>,
}

/// Check that another turn may run on this Session, before anything about it is stored. It runs
/// on `choice`, or on what the Session's next inputs run on.
async fn continuation(
    shared: &Shared,
    summary: sei_types::store::SessionSummary,
    choice: Option<Choice>,
    params: &Value,
) -> Result<Ready, SeiError> {
    if summary.bot.is_some() {
        return bots::ready(shared, summary, choice, params, None).await;
    }
    let gone = |what| {
        error(
            ErrorCode::Conflict,
            &format!("the Session's {what} is gone"),
        )
    };
    let project = summary.project_id.ok_or_else(|| gone("project"))?;
    let workspace = summary.workspace_id.ok_or_else(|| gone("workspace"))?;
    let workspace = shared.store.workspace(workspace).await?;
    if !Path::new(&workspace.root_path).exists() {
        return Err(gone("folder, with the files that were in it,"));
    }
    let choice = choice.unwrap_or(summary.next);
    let way = sei_store::TaskStore::way(&shared.store, summary.session_id.agent()).await?;
    if way.is_some() {
        crate::ways::alone(params)?;
    }
    if let Some((sei_types::store::Way::Reads, commit, repo)) = way {
        let commit = commit.ok_or_else(|| gone("commit"))?;
        let repo = match repo {
            Some(repo) => repo,
            None => shared.store.project(project).await?.root_path,
        };
        return reads(shared, project, &workspace, choice, (commit, repo)).await;
    }
    let (requested, redactor) = approved_env(shared, project, params).await?;
    let sandboxed = sandboxed(&workspace);
    let (program, instructions) =
        prepare(shared, project, &choice.provider, sandboxed, params).await?;
    Ok(Ready {
        place: Place {
            project: Some(project),
            checkout: Some(workspace.checkout_id),
            cwd: workspace.root_path,
            requested,
            choice,
            program,
            instructions,
            told: None,
            allow: Vec::new(),
            reads: None,
            repo: None,
        },
        redactor,
        workspace: Some(workspace.workspace_id),
    })
}

/// What a turn runs with that only reads the code of `commit`: an empty folder, and no other tools
/// than Sei's.
async fn reads(
    shared: &Shared,
    project: ProjectId,
    workspace: &sei_types::store::WorkspaceView,
    choice: Choice,
    (commit, repo): (String, String),
) -> Result<Ready, SeiError> {
    crate::ways::reader(&choice.provider)?;
    let (_, redactor) = approved_env(shared, project, &Value::Null).await?;
    let (program, _) = prepare(shared, None, &choice.provider, false, &Value::Null).await?;
    let own = instructions(shared, Some(project)).await?;
    sei_os::fs::home(Path::new(&workspace.root_path)).map_err(internal)?;
    Ok(Ready {
        place: Place {
            project: Some(project),
            checkout: None,
            cwd: workspace.root_path.clone(),
            requested: Vec::new(),
            choice,
            program,
            instructions: Some(crate::ways::told(&commit, own)),
            told: None,
            allow: Vec::new(),
            reads: Some(commit),
            repo: Some(repo),
        },
        redactor,
        workspace: Some(workspace.workspace_id),
    })
}

/// A Task by its ID, or the Session it runs in.
async fn held_target(shared: &View, params: &Value) -> Result<String, SeiError> {
    let target = params["target"].as_str().unwrap_or_default();
    if target.parse::<sei_types::id::WorkItemId>().is_ok() {
        return Ok(target.to_owned());
    }
    let summary = resolve(&shared.store, target).await?;
    Ok(summary.session_id.agent().to_string())
}

/// Resolve a Session by its full ID or its exact, unique name. An ambiguous name never
/// picks by recency; the caller is shown the candidates.
async fn resolve(
    store: &StorePool,
    target: &str,
) -> Result<sei_types::store::SessionSummary, SeiError> {
    only(store.find(target, false).await?, target)
}

/// Like [`resolve`], and a Bot too, by its ID or as `@slug`.
async fn listener(
    store: &StorePool,
    target: &str,
) -> Result<sei_types::store::SessionSummary, SeiError> {
    only(store.find(target, true).await?, target)
}

fn only(
    mut found: Vec<sei_types::store::SessionSummary>,
    target: &str,
) -> Result<sei_types::store::SessionSummary, SeiError> {
    match found.len() {
        0 if target.parse::<SessionId>().is_ok() || target.parse::<AgentId>().is_ok() => {
            Err(error(ErrorCode::InvalidParams, "no such Session"))
        }
        0 => Err(error(
            ErrorCode::InvalidParams,
            "no Session has that ID or name",
        )),
        1 => Ok(found.remove(0)),
        _ => Err(SeiError {
            details: Some(json!({ "candidates": found })),
            ..error(
                ErrorCode::InvalidParams,
                "several Sessions have that name; use a full Session ID",
            )
        }),
    }
}

const CANNOT_CONTINUE: &str = "the Session is running, or its harness can no longer continue \
    its native session. Its history is kept. `sei resume --rebuild` goes on in a new one that starts \
    from the end of that history, 32 KiB at most; everything else the harness knew is lost";

/// Only a conflict the store could not name gets the general text; a named one says what to do.
fn explain(e: SeiError, general: &str) -> SeiError {
    if e.code == ErrorCode::Conflict && e.message == StoreError::Conflict.to_string() {
        return error(ErrorCode::Conflict, general);
    }
    e
}

/// The conversation `sei -c` continues from this directory: the last one the user started,
/// resumed or attached here. Background events never change it.
fn remember(shared: &Shared, params: &Value, session: AgentId) {
    let Some(cwd) = params["cwd"].as_str() else {
        return;
    };
    let _guard = shared.recent.lock().unwrap();
    let path = shared.path.join("recent.json");
    let mut recent: serde_json::Map<String, Value> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    recent.insert(cwd.to_owned(), json!(session));
    let staged = shared
        .path
        .join(format!("recent.json.{}", std::process::id()));
    // Best effort: losing it only means `-c` asks for a target.
    if std::fs::write(&staged, Value::Object(recent).to_string()).is_ok() {
        let _ = std::fs::rename(&staged, &path);
    }
}

fn recent(shared: &Shared, cwd: &str) -> Option<SessionId> {
    let _guard = shared.recent.lock().unwrap();
    let bytes = std::fs::read(shared.path.join("recent.json")).ok()?;
    let recent: Value = serde_json::from_slice(&bytes).ok()?;
    Some(recent[cwd].as_str()?.parse::<AgentId>().ok()?.into())
}

/// Stream a Session's history after `cursor`; with `follow`, then its live turn until it
/// settles. Leaving never stops the turn.
async fn attach(stream: &mut UnixStream, shared: &View, id: String, params: &Value) -> bool {
    let summary = match listener(&shared.store, params["target"].as_str().unwrap_or_default()).await
    {
        Ok(summary) => summary,
        Err(e) => return reply(stream, id, Err(e)).await.is_ok(),
    };
    let session = summary.session_id.agent();
    let follow = params["follow"] == true;
    if follow {
        remember(shared, params, session);
    }
    // Subscribe before reading history: whatever commits meanwhile arrives on both and the
    // durable position drops the repeat.
    let turn = shared.live.lock().unwrap().get(&session).cloned();
    let (mut news, open, mut done) = match &turn {
        Some(turn) if follow => {
            let (news, open) = turn.subscribe();
            (Some(news), open, Some(turn.done.subscribe()))
        }
        _ => (None, Vec::new(), None),
    };
    let after = match params["cursor"].as_str() {
        Some(cursor) => match check_cursor(&shared.store, session, cursor).await {
            Ok(cursor) => Some(cursor),
            Err(e) => return reply(stream, id, Err(e)).await.is_ok(),
        },
        None => None,
    };
    let (read, mut write) = stream.split();
    // A device far away gets what is large only when it asks for it.
    let bounded = matches!(shared.caller, Caller::Device(_));
    let from = after.as_ref().map(|c| (c.segment, c.seq));
    let mut last = match history(&mut write, &shared.store, &id, session, from, bounded).await {
        Ok(new) => new.or(after),
        Err(e) => return reply(&mut write, id, Err(e)).await.is_ok(),
    };
    if caught_up(&mut write, &id, session, last.as_ref())
        .await
        .is_err()
    {
        return false;
    }
    if texts(&mut write, &id, open).await.is_err() {
        return false;
    }
    if let (Some(turn), Some(news), Some(done)) = (&turn, news.as_mut(), done.as_mut()) {
        loop {
            let told = tokio::select! {
                biased;
                told = news.recv() => told,
                () = async { let _ = done.wait_for(Option::is_some).await; } => break,
                () = closed(&read) => return false,
            };
            // Live text does not come from the store.
            if let Err(e) = shared.still_allowed().await {
                return reply(&mut write, id, Err(e)).await.is_ok();
            }
            let open = match told {
                Ok(News::Text(data)) => {
                    if texts(&mut write, &id, vec![data]).await.is_err() {
                        return false;
                    }
                    continue;
                }
                Ok(News::Committed) => Vec::new(),
                // It fell behind, which costs it nothing but live text: that of the blocks still
                // open comes anew, after the facts that replace the others.
                Err(RecvError::Lagged(_)) => {
                    let open;
                    (*news, open) = turn.subscribe();
                    open
                }
                Err(RecvError::Closed) => break,
            };
            let from = last.as_ref().map(|c| (c.segment, c.seq));
            match history(&mut write, &shared.store, &id, session, from, bounded).await {
                Ok(new) => last = new.or(last),
                Err(e) => return reply(&mut write, id, Err(e)).await.is_ok(),
            }
            if texts(&mut write, &id, open).await.is_err() {
                return false;
            }
        }
        // Text after a commit belongs behind its facts, which the history read below has.
        while let Ok(News::Text(data)) = news.try_recv() {
            if texts(&mut write, &id, vec![data]).await.is_err() {
                return false;
            }
        }
        let parked =
            matches!(&*done.borrow(), Some(Err(e)) if e.code == ErrorCode::DaemonShuttingDown);
        if parked {
            return reply(&mut write, id, Err(moved_on())).await.is_ok();
        }
        // The host's settlement commits after the Worker's last batch; read it from history.
        let from = last.as_ref().map(|c| (c.segment, c.seq));
        match history(&mut write, &shared.store, &id, session, from, bounded).await {
            Ok(new) => last = new.or(last),
            Err(e) => return reply(&mut write, id, Err(e)).await.is_ok(),
        }
        if caught_up(&mut write, &id, session, last.as_ref())
            .await
            .is_err()
        {
            return false;
        }
    }
    let status = match listener(&shared.store, &session.to_string()).await {
        Ok(summary) => summary.status,
        Err(e) => return reply(&mut write, id, Err(e)).await.is_ok(),
    };
    let result = json!({ "session_id": summary.session_id, "title": summary.title, "status": status,
        "cursor": last.map(|c| c.encode()) });
    reply(&mut write, id, Ok(result)).await.is_ok()
}

async fn texts(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    id: &str,
    texts: Vec<Value>,
) -> io::Result<()> {
    for data in texts {
        write_frame(write, id, crate::live::text(data)).await?;
    }
    Ok(())
}

/// Send all of one event's text, as large as it is, from `offset` on.
async fn body(stream: &mut UnixStream, view: &View, id: String, params: &Value) -> bool {
    let mut closing = view.closing.subscribe();
    let mut sending = match crate::diary::event_body(&view.store, params).await {
        Ok(sending) => sending,
        Err(e) => return reply(stream, id, Err(e)).await.is_ok(),
    };
    let promise = crate::live::Frame {
        topic: "blob.open",
        position: sei_types::envelope::Position::Live {
            ephemeral: sei_types::envelope::Flag,
        },
        data: json!(sending.promise()),
    };
    if write_frame(stream, &id, promise).await.is_err() {
        return false;
    }
    loop {
        // It may have been erased, or the device revoked, since the last pieces.
        if let Err(e) = crate::diary::still_there(&view.store, params).await {
            return reply(stream, id, Err(e)).await.is_ok();
        }
        let pieces = match sending.window().await {
            Ok(Some(pieces)) => pieces,
            Ok(None) => return reply(stream, id, Ok(json!({}))).await.is_ok(),
            Err(e) => return reply(stream, id, Err(internal(e))).await.is_ok(),
        };
        for piece in pieces {
            if frame::write_body(stream, &piece).await.is_err() {
                return false;
            }
        }
        if sending.ended() {
            continue;
        }
        let answer = tokio::select! {
            answer = frame::read_body(stream) => answer,
            () = async { let _ = closing.wait_for(|c| *c).await; } => return false,
        };
        if !matches!(answer, Ok(Some(answer)) if sending.confirmed(&answer)) {
            return false;
        }
    }
}

async fn caught_up(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    id: &str,
    session: AgentId,
    last: Option<&crate::live::Cursor>,
) -> io::Result<()> {
    let data = json!({ "session_id": SessionId::from(session), "cursor": last.map(crate::live::Cursor::encode) });
    notice(write, id, "stream.caught_up", data).await
}

/// Something about the view itself. It has no position in the history.
async fn notice(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    id: &str,
    topic: &'static str,
    data: Value,
) -> io::Result<()> {
    let position = sei_types::envelope::Position::Live {
        ephemeral: sei_types::envelope::Flag,
    };
    let frame = crate::live::Frame {
        topic,
        position,
        data,
    };
    write_frame(write, id, frame).await
}

/// Send the Session's committed history after a position in a segment, one frozen page at a time.
/// Returns the cursor of the last complete batch sent, if there was any.
async fn history(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    store: &StorePool,
    id: &str,
    session: AgentId,
    after: Option<(i64, i64)>,
    bounded: bool,
) -> Result<Option<crate::live::Cursor>, SeiError> {
    use sei_store::TimelineStore;
    let mut last = None;
    let view = crate::live::view(store).await?;
    for segment in store.segments(session).await? {
        let segment_id = i64::try_from(segment.bounds.segment_id).map_err(internal)?;
        let mut from = 0;
        if let Some((at, seq)) = after {
            if segment_id < at {
                continue;
            }
            if segment_id == at {
                from = u64::try_from(seq).map_err(internal)?;
                if from >= segment.bounds.through_stream_seq {
                    continue;
                }
            }
        }
        if segment.bounds.after_stream_seq > from {
            let data = json!({ "session_id": SessionId::from(session) });
            let told = notice(write, id, "stream.purged", data).await;
            told.map_err(internal)?;
        }
        loop {
            // What it was sent so far may be purged by now.
            let (pool, seen) = (store.clone(), view.clone());
            let shown = tokio::task::spawn_blocking(move || pool.still_shown(session, &seen));
            if !shown.await.map_err(internal)?? {
                return Err(stale());
            }
            let page = store
                .read_page(
                    session,
                    &segment,
                    from,
                    std::num::NonZeroU32::new(256).expect("nonzero"),
                )
                .await?;
            if page.is_empty() {
                break;
            }
            let rows: Vec<Value> = page
                .iter()
                .map(|e| serde_json::to_value(e).map_err(internal))
                .collect::<Result<_, _>>()?;
            // Pages end on a batch boundary, so every batch's last event is in this page.
            let tails: std::collections::HashMap<i64, String> = rows
                .iter()
                .filter(|r| r["stream_seq"] == r["batch_end_stream_seq"])
                .filter_map(|r| {
                    Some((
                        r["batch_end_stream_seq"].as_i64()?,
                        r["id"].as_str()?.to_owned(),
                    ))
                })
                .collect();
            for row in &rows {
                let (Some(seq), Some(end)) = (
                    row["stream_seq"].as_i64(),
                    row["batch_end_stream_seq"].as_i64(),
                ) else {
                    return Err(internal("an event without a position"));
                };
                let cursor = crate::live::Cursor {
                    session,
                    segment: segment_id,
                    path_version: segment.path_version,
                    seq: end,
                    event: tails
                        .get(&end)
                        .and_then(|id| id.parse().ok())
                        .ok_or_else(|| internal("a batch without its last event"))?,
                    view: view.clone(),
                };
                let payload = match bounded {
                    true => crate::diary::bounded(&row["kind"], &row["payload_json"]),
                    false => row["payload_json"].clone(),
                };
                // Unlike the position in its segment, `seq` names a point across a fork.
                let event = json!({ "id": row["id"], "kind": row["kind"], "payload_json": payload,
                    "stream_seq": seq, "batch_end_stream_seq": end, "turn_id": row["turn_id"],
                    "raw_event_id": row["raw_event_id"], "seq": row["seq"] });
                let frame = crate::live::Frame {
                    topic: "agent.event",
                    position: sei_types::envelope::Position::Durable {
                        ephemeral: sei_types::envelope::Flag,
                        seq: std::num::NonZeroU64::new(u64::try_from(seq).map_err(internal)?)
                            .ok_or_else(|| internal("an event at position 0"))?,
                        cursor: cursor.encode(),
                    },
                    data: json!({ "session_id": SessionId::from(session), "event": event }),
                };
                write_frame(write, id, frame).await.map_err(internal)?;
                if seq == end {
                    from = u64::try_from(end).map_err(internal)?;
                    last = Some(cursor);
                }
            }
        }
    }
    Ok(last)
}

fn stale() -> SeiError {
    error(
        ErrorCode::ResyncRequired,
        "this view changed; subscribe again without a cursor",
    )
}

/// A cursor resumes only the view it was issued for: the same Session, path and batch. Any
/// change (another head, a rewind, a purge, a restored backup) needs a fresh snapshot.
async fn check_cursor(
    store: &StorePool,
    session: AgentId,
    text: &str,
) -> Result<crate::live::Cursor, SeiError> {
    use sei_store::TimelineStore;
    let cursor = crate::live::Cursor::decode(text).ok_or_else(stale)?;
    if cursor.session != session || cursor.view != crate::live::view(store).await? {
        return Err(stale());
    }
    let segments = store.segments(session).await?;
    let on_path = segments.iter().any(|s| {
        i64::try_from(s.bounds.segment_id).is_ok_and(|id| id == cursor.segment)
            && s.path_version == cursor.path_version
    });
    if !on_path {
        return Err(stale());
    }
    let (pool, event) = (store.clone(), cursor.event);
    let stored = tokio::task::spawn_blocking(move || pool.read_event(session, event))
        .await
        .map_err(internal)?
        .map_err(SeiError::from)?;
    let row = stored
        .map(|e| serde_json::to_value(e).map_err(internal))
        .transpose()?
        .ok_or_else(stale)?;
    let at = |field: &str| row[field].as_i64();
    if at("segment_id") != Some(cursor.segment)
        || at("stream_seq") != Some(cursor.seq)
        || at("batch_end_stream_seq") != Some(cursor.seq)
    {
        return Err(stale());
    }
    Ok(cursor)
}

fn name(params: &Value) -> Result<&str, SeiError> {
    params["name"]
        .as_str()
        .ok_or_else(|| error(ErrorCode::InvalidParams, "name is required"))
}

fn project_id(params: &Value) -> Result<ProjectId, SeiError> {
    params["project_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| error(ErrorCode::InvalidParams, "project_id is required"))
}

/// A repository the review refuses to read is the caller's problem to fix, not a daemon fault.
fn refusal(e: io::Error) -> SeiError {
    match e.kind() {
        io::ErrorKind::PermissionDenied => error(ErrorCode::ScopeForbidden, &e.to_string()),
        _ => internal(e),
    }
}

fn internal(e: impl std::fmt::Display) -> SeiError {
    error(ErrorCode::Internal, &e.to_string())
}

pub(crate) fn error(code: ErrorCode, message: &str) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: code == ErrorCode::DaemonShuttingDown,
        details: None,
    }
}

/// Resolves when the peer closes the connection. Clients wait for each reply, so any data
/// arriving meanwhile is a protocol error and also ends the call.
async fn closed(stream: &sei_os::net::ReadHalf<'_>) {
    let mut probe = [0u8; 1];
    loop {
        if stream.readable().await.is_err() {
            return;
        }
        match stream.try_read(&mut probe) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            _ => return,
        }
    }
}

async fn reply(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    id: String,
    result: Result<Value, SeiError>,
) -> io::Result<()> {
    let reply = match result {
        Ok(result) => Reply::Success { ok: Flag, result },
        Err(error) => Reply::Failure { ok: Flag, error },
    };
    frame::write(stream, &Envelope::Response { id, reply }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a Space that only can be read still answers.
    #[test]
    fn a_held_space_answers_every_query_that_only_reads() {
        let more = [
            // Goes to the network, or is about a way in.
            "provider.check_updates",
            "space.address",
            // Makes buttons, starts a program, tidies up, or is about an upload.
            "file.status",
            "panel.open",
            "plugin.panel",
            "surface.list",
            "workspace.sandbox",
        ];
        for query in crate::interaction::queries() {
            assert_eq!(harmless(query), !more.contains(&query), "{query}");
        }
    }

    /// A client that can do everything needs no other way in, and what is new to a device is not
    /// part of what it always had.
    #[test]
    fn every_operation_takes_a_right_of_its_own_kind() {
        for operation in crate::interaction::operations() {
            assert!(
                remote_right(crate::interaction::asks_for(operation)).is_some(),
                "{operation}"
            );
        }
        for (method, right) in [
            ("project.register", Permission::WorkspaceManage),
            ("work_item.create", Permission::AutomationManage),
            ("plugin.allow", Permission::PluginManage),
            ("tools.add", Permission::SystemControl),
            ("agent.purge", Permission::HistoryPurge),
            ("bot.erase_file", Permission::HistoryPurge),
            ("project.erase_file", Permission::HistoryPurge),
            ("project.put_file", Permission::AutomationManage),
            ("device.pair_create", Permission::AccessDelegate),
            ("surface.open", Permission::TerminalWrite),
        ] {
            assert_eq!(remote_right(method).unwrap().0, right, "{method}");
        }
        for method in ["mcp_temporary.attach", "nothing"] {
            assert!(remote_right(method).is_none(), "{method}");
        }
    }

    #[test]
    fn the_public_page_tells_what_right_each_operation_takes() {
        let page = include_str!("../../../docs/sdk/operations.md");
        let mut told = std::collections::BTreeMap::new();
        for line in page.lines() {
            let mut cells = line.split('|').map(str::trim).skip(1);
            let (name, kind, right) = (cells.next(), cells.next(), cells.next());
            if let (Some(name), Some("query" | "command" | "observe")) = (name, kind) {
                told.insert(name.trim_matches('`').to_owned(), right.unwrap_or_default());
            }
        }
        let mut wrong = Vec::new();
        for operation in crate::interaction::operations() {
            let method = crate::interaction::asks_for(operation);
            let (permission, about) = remote_right(method).unwrap();
            // What is of this seam alone is checked for each thing that it shows.
            let all = matches!(about, About::Space) && method == operation;
            let named = json!(permission);
            let star = if all || runs(method, permission) {
                " *"
            } else {
                ""
            };
            let right = format!("`{}`{star}", named.as_str().unwrap());
            if told.get(operation) != Some(&right.as_str()) {
                wrong.push(format!("{operation} = {right}"));
            }
        }
        assert!(
            wrong.is_empty(),
            "the page has to say:\n{}",
            wrong.join("\n")
        );
    }
}
