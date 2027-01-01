//! The `sei` command.
mod account;
mod acp;
mod aside;
mod attach;
mod bot;
mod channel;
mod doctor;
mod estop;
mod feed;
mod files;
mod library;
mod mcp;
mod memory;
mod mode;
mod plugin;
mod purge;
mod race;
mod relay;
mod remote;
mod renew;
mod request;
mod results;
mod talk;
mod tasks;
mod telemetry;
mod terminal;
mod tool;
mod trace;
mod update;
mod web;
mod worker;
use clap::{Parser, Subcommand};
use sei_link::local::{self, Connection, LinkError};
use sei_types::error::{ErrorCode, SeiError};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
};

#[derive(Parser)]
#[command(name = "sei", disable_version_flag = true)]
struct Cli {
    /// Space directory. Overrides SEI_HOME; defaults to ~/.sei.
    #[arg(long, global = true, value_name = "PATH")]
    home: Option<PathBuf>,
    /// Use the Space on another machine that is paired under this name.
    #[arg(long, global = true, value_name = "NAME")]
    host: Option<String>,
    /// Print the version and exit.
    #[arg(short = 'v', long)]
    version: bool,
    #[command(subcommand)]
    command: Option<Command_>,
}

#[derive(Subcommand)]
enum Command_ {
    /// Manage this Space's background service.
    Daemon {
        #[command(subcommand)]
        action: Daemon,
    },
    /// Check this machine and its Space. Starts and changes nothing, and works offline.
    ///
    /// Exits 1 if something needs your attention.
    Doctor {
        /// Also write a report to share, to this file or one in the current directory. It has
        /// versions, numbers and states, and no text, name, path or key of yours. Sei sends it
        /// nowhere.
        #[arg(long, value_name = "FILE", num_args = 0..=1)]
        bundle: Option<Option<PathBuf>>,
        #[arg(long)]
        json: bool,
    },
    /// Pair, list and revoke devices that may use this Space from elsewhere.
    Device {
        #[command(subcommand)]
        action: remote::Device,
    },
    /// Manage the Spaces on other machines that this one is paired with.
    Space {
        #[command(subcommand)]
        action: remote::Space,
    },
    /// Sign this Space in for the official relay, and see which relay it uses.
    Relay {
        #[command(subcommand)]
        action: relay::Relay,
    },
    /// See or choose what Sei tells its makers about how this Space is used.
    Telemetry {
        #[command(subcommand)]
        action: telemetry::Telemetry,
    },
    /// See or choose which version of Sei this Space uses.
    Update {
        #[command(subcommand)]
        action: update::Update,
    },
    /// Open this Space in a browser on this machine. That needs neither a sign-in nor the internet.
    Web {
        /// A browser that is paired is known by the port too, so keep to one.
        #[arg(long, default_value_t = 7346, value_parser = clap::value_parser!(u16).range(1024..))]
        port: u16,
    },
    /// Have other machines run Sessions for this Space, or run them here for another one.
    Worker {
        #[command(subcommand)]
        action: worker::Worker,
    },
    /// Check the ways to a paired Space.
    Host {
        #[command(subcommand)]
        action: remote::Host,
    },
    /// See, install and update the coding CLIs on this machine.
    Provider {
        #[command(subcommand)]
        action: Provider,
    },
    /// Register and inspect projects.
    Project {
        #[command(subcommand)]
        action: Project,
    },
    /// See and judge what Tasks found and delivered.
    Results {
        #[command(subcommand)]
        action: results::Results,
    },
    /// Let agents tell and ask each other things, and see what they said.
    Talk {
        #[command(subcommand)]
        action: talk::Talk,
    },
    /// See and answer what an agent that runs somewhere else asked for.
    Tool {
        #[command(subcommand)]
        action: tool::Tool,
    },
    /// Create and use specialists that answer you and suggest work.
    Bot {
        #[command(subcommand)]
        action: bot::Bot,
    },
    /// Let an editor talk to a Bot, over the Agent Client Protocol on stdin and stdout.
    ///
    /// Your editor starts this. What it lends the Bot, such as its MCP servers, the Bot has for
    /// one message at a time.
    Acp {
        #[arg(long, value_name = "BOT", default_value = "@sei")]
        agent: String,
    },
    /// Connect servers of tools for your agents, and let other programs on this machine submit
    /// Tasks, both over the Model Context Protocol.
    Mcp {
        #[command(subcommand)]
        action: mcp::Mcp,
    },
    /// Look at plugins that others made, and decide what each may do in a project.
    Plugin {
        #[command(subcommand)]
        action: plugin::Plugin,
    },
    /// Take in messages from Telegram, Slack, Discord, Feishu, Lark and a mailbox, and answer them.
    Channel {
        #[command(subcommand)]
        action: channel::Channel,
    },
    /// Stop everything at once. Nothing new starts until a person releases it.
    Estop(estop::Estop),
    Mode(mode::Mode),
    /// See who pays for models, and which account is at its limit.
    Account {
        #[command(subcommand)]
        action: account::Account,
    },
    /// See what waits for you, and answer it.
    Feed {
        #[command(subcommand)]
        action: feed::Feed,
    },
    /// List only what waits for you: the same as `sei feed list --filter needs-you`.
    NeedsYou {
        #[arg(long)]
        json: bool,
    },
    /// Create, settle and archive workspaces.
    Workspace {
        #[command(subcommand)]
        action: Workspace,
    },
    /// Open and use terminals in workspaces.
    Terminal {
        #[command(subcommand)]
        action: terminal::Terminal,
    },
    /// List, take and roll back to snapshots of a workspace's code.
    Checkpoint {
        #[command(subcommand)]
        action: Checkpoint,
    },
    /// Delegate one turn to a new Session of a project's coordinator and print the result.
    /// Exits 3 when the harness asks for something not authorized, since nobody can approve it
    /// here.
    Exec {
        /// The project whose coordinator delegates the turn. Without it and `--workspace`, the turn
        /// belongs to no project and gets an empty folder; `sei project adopt` gives it one later.
        #[arg(long)]
        project: Option<String>,
        /// Work in this workspace instead of the project's own checkout.
        #[arg(long)]
        workspace: Option<String>,
        /// What runs the turn: codex, claude or pi. Pi has no sandbox, so it edits workspace files
        /// but runs no commands, and only while you wait at a terminal. Without it, what
        /// `sei project settings` says, and else codex.
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        /// A model that harness knows. Without it, the harness chooses.
        #[arg(long)]
        model: Option<String>,
        /// How much the model is to think, in the harness's own words, such as `low` or `high`. One
        /// that it does not take is refused before anything is sent.
        #[arg(long)]
        effort: Option<String>,
        /// Only ask a Bot: `--agent`, or the coordinator of `--project`, or else `@sei`. Neither
        /// the question nor the answer is kept, and nothing can be changed.
        #[arg(long, conflicts_with_all = ["workspace", "harness", "model", "effort", "pass_env", "no_wait", "command", "repair_attempts"])]
        ephemeral: bool,
        /// The Bot that `--ephemeral` asks.
        #[arg(
            long,
            value_name = "BOT",
            requires = "ephemeral",
            conflicts_with = "project"
        )]
        agent: Option<String>,
        /// Let the harness see this environment variable, such as the credential its own
        /// configuration names. Repeat for each.
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Return once the turn is durably accepted, with its Session ID; it runs on.
        #[arg(long)]
        no_wait: bool,
        /// Make it a Task and give it to these two or three at once, as `sei tasks race` does.
        #[arg(long, value_name = "HARNESS[:MODEL]", value_delimiter = ',', requires = "project",
            conflicts_with_all = ["workspace", "harness", "model", "effort", "ephemeral"])]
        race: Vec<String>,
        #[command(flatten)]
        how: race::RaceRules,
        #[command(flatten)]
        verify: Verify,
        /// A text or an image that goes with it. `evt_…#1` is the second one of an earlier message.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["race", "ephemeral"])]
        attach: Vec<String>,
        prompt: String,
    },
    /// Tasks and Goals of a project, and running a Task.
    Tasks {
        #[command(subcommand)]
        action: tasks::Tasks,
    },
    /// Show pushes that nobody knows the result of, and say what became of one.
    Outbound {
        #[command(subcommand)]
        action: Outbound,
    },
    /// What waits for your answer.
    Gate {
        #[command(subcommand)]
        action: tasks::Gates,
    },
    /// The runs of Tasks.
    Run {
        #[command(subcommand)]
        action: tasks::Runs,
    },
    /// List delegated Sessions and whether a turn is running in each.
    Agents {
        #[arg(long)]
        json: bool,
        /// List the history copied here from other Spaces instead, as it was then.
        #[arg(long)]
        copied: bool,
    },
    /// Follow a Session's history and live output until its turn settles. Leaving with
    /// Ctrl+C detaches; the turn goes on.
    Attach {
        /// Full Session ID or exact name.
        target: String,
        /// `tui` opens the harness's own screen instead, on a copy of the conversation as the
        /// harness has it. Sei records nothing of what is said there.
        #[arg(long, value_parser = ["chat", "tui"], default_value = "chat")]
        ui: String,
        /// A variable the harness needs there, as in `sei exec`.
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
    },
    /// Print a Session's history.
    Logs {
        target: String,
        /// Keep following the running turn.
        #[arg(long)]
        follow: bool,
        /// List every stored step with its position instead. `sei session fork` and `rewind` can
        /// go on from the ones marked with `*`.
        #[arg(long, conflicts_with = "follow")]
        positions: bool,
    },
    /// Send inputs to a Session that already exists, and manage the ones that wait.
    Session {
        #[command(subcommand)]
        action: Session,
    },
    /// Show where the time and the tokens of the newest runs and turns went, step by step.
    Trace {
        /// A run or Task by ID, or a Session or Bot by ID or name.
        #[arg(value_name = "TASK|RUN|SESSION")]
        of: String,
        /// How many runs, or turns that belong to none.
        #[arg(long, default_value_t = 1)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Turn finished work into examples for evaluating or training a model.
    Corpus {
        #[command(subcommand)]
        action: trace::Corpus,
    },
    /// Look into what Sei itself did.
    Debug {
        #[command(subcommand)]
        action: trace::Debug,
    },
    /// Show what turns used, by harness and model: tokens, cost and speed. What a harness did not
    /// report is shown as unknown, never as zero.
    Usage {
        /// Sum it up by day, by project, by Goal, by Task, or by what it was for instead. By project,
        /// what its Bots used to coordinate stands apart from what its Sessions used to do the work.
        #[arg(long, value_parser = ["model", "day", "project", "goal", "task", "purpose"], default_value = "model")]
        by: String,
        /// Only this project.
        #[arg(long, value_name = "PROJECT_ID")]
        project: Option<String>,
        /// Only from this day on, as in 2026-12-30.
        #[arg(long, value_name = "DATE")]
        since: Option<String>,
        /// Only this Session, by full ID or exact name.
        #[arg(long, value_name = "SESSION")]
        agent: Option<String>,
        /// Only this harness, such as codex.
        #[arg(long, value_name = "NAME")]
        provider: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Search what was said in your Sessions and Bots.
    Diary {
        #[command(subcommand)]
        action: Diary,
    },
    /// Stop the running turn of one Session. Only a full Session ID is accepted.
    Stop {
        session_id: String,
        /// Only if this turn still runs; else nothing is stopped or paused.
        #[arg(long, value_name = "ID")]
        turn: Option<String>,
    },
    /// Continue a Session with another prompt, sent once its native session resumed.
    Resume {
        session_id: String,
        prompt: String,
        /// Go on with this harness from now on: codex, claude or pi. It is given what it has not
        /// seen of the conversation.
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        /// Go on with this model from now on.
        #[arg(long)]
        model: Option<String>,
        /// Have the model think this much from now on, as in `sei exec`.
        #[arg(long)]
        effort: Option<String>,
        /// Go on in a new native session, because the old one is gone. It starts from the end
        /// of the stored history.
        #[arg(long)]
        rebuild: bool,
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// A text or an image that goes with it. `evt_…#1` is the second one of an earlier message.
        #[arg(long, value_name = "FILE")]
        attach: Vec<String>,
    },
    /// Run one Worker over stdin and stdout. Started by the daemon.
    #[command(hide = true)]
    Work {
        /// Where the next daemon can join this Worker when its own is gone.
        #[arg(long)]
        rejoin: Option<PathBuf>,
        /// How many seconds it goes on without a daemon.
        #[arg(long = "window-secs", default_value_t = sei_worker::link::WINDOW.as_secs())]
        window: u64,
    },
    /// Pass one port on to a socket while a program runs. Started inside a sandbox.
    #[command(hide = true)]
    Inside {
        #[arg(long)]
        port: u16,
        #[arg(long)]
        socket: PathBuf,
        #[arg(last = true, required = true)]
        program: Vec<std::ffi::OsString>,
    },
    /// Keep together what runs in one terminal. Started by its host.
    #[cfg(windows)]
    #[command(hide = true)]
    PtyKeep {
        #[arg(long)]
        socket: PathBuf,
        #[arg(last = true)]
        program: Vec<String>,
    },
    /// Host one terminal. Started by the daemon.
    #[command(hide = true)]
    PtyHost {
        #[arg(long)]
        surface: sei_types::id::WorkspaceSurfaceId,
        #[arg(long)]
        socket: PathBuf,
        #[arg(long = "window-secs")]
        window: u64,
        #[arg(long)]
        cols: u16,
        #[arg(long)]
        rows: u16,
        #[arg(last = true)]
        program: Vec<String>,
    },
}

/// The acceptance check for a delegated turn.
#[derive(clap::Args, Default)]
pub struct Verify {
    /// After the turn, run this command in the workspace; the exit code is 0 only if it passes.
    #[arg(long = "verify", value_name = "COMMAND", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub command: Option<String>,
    /// Let the same Session fix a failed check up to this many times. Without it, a failure
    /// is only reported.
    #[arg(long, value_name = "N", requires = "command", value_parser = clap::value_parser!(u8).range(0..=3))]
    pub repair_attempts: Option<u8>,
}

#[derive(Subcommand)]
enum Workspace {
    /// Create a workspace in a project.
    New {
        project_id: String,
        #[arg(long)]
        title: Option<String>,
        /// local, worktree, sandbox, dir or task_folder. A sandbox is a copy with a repository and
        /// a home of its own, and nothing that runs in it gets out.
        #[arg(long, default_value = "local")]
        checkout: String,
        /// Start point for a new branch.
        #[arg(long)]
        base: Option<String>,
        /// A project to include in a task folder. Repeat for each repository.
        #[arg(long = "repo")]
        repos: Vec<String>,
        /// Have what works in this sandbox run on that machine; see `sei worker list`.
        #[arg(long)]
        worker: Option<String>,
    },
    /// Run the settle hooks and stop services marked to stop on settle.
    Settle { workspace_id: String },
    /// Archive a workspace. Its directory is deleted only when nothing unsaved would be lost.
    Archive {
        workspace_id: String,
        /// Delete even with unsaved work, after reviewing what would be lost.
        #[arg(long)]
        force: bool,
        #[arg(long, default_value = "archived with sei workspace archive")]
        reason: String,
    },
    /// Show what a sandbox workspace can read, write and reach, after trying it out.
    Sandbox { workspace_id: String },
    /// Review and approve the repository configuration this workspace would run.
    ApproveHooks { workspace_id: String },
}

#[derive(Subcommand)]
enum Session {
    /// Queue an input. It opens its own turn once everything before it has ended. Prints the
    /// ID to wait for it, move it or take it back.
    Send {
        /// Full Session ID or exact name.
        target: String,
        #[arg(required_unless_present = "btw")]
        content: Option<String>,
        /// Ask about the Session without telling it: it goes on, and neither your question nor
        /// the answer is kept. Works on one that is over or archived too. Without content you
        /// can ask one question after the other.
        #[arg(long, conflicts_with_all = ["urgency", "turn", "pass_env", "json"])]
        btw: bool,
        /// What answers `--btw`: codex or claude. Otherwise what the Session runs on.
        #[arg(long, value_name = "NAME", requires = "btw")]
        harness: Option<String>,
        #[arg(long, requires = "harness")]
        model: Option<String>,
        /// `steer` adds the input to the turn that runs now, without stopping it. Where that is
        /// not possible, nothing is sent and the command says so.
        #[arg(long, value_parser = ["queued", "steer"], default_value = "queued")]
        urgency: String,
        /// Steer this turn only, as shown by `sei session status`. If it is over, nothing is sent.
        #[arg(long, value_name = "TURN-ID")]
        turn: Option<String>,
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// A text or an image that goes with it. `evt_…#1` is the second one of an earlier message.
        #[arg(long, value_name = "FILE", conflicts_with = "btw")]
        attach: Vec<String>,
        /// What you were looking at, in its order, so that a Bot knows which one is "the second": each
        /// as `<id>@<version>`, with the version of the card, the Task or the result that you saw.
        #[arg(
            long,
            value_name = "ID@VERSION",
            value_delimiter = ',',
            conflicts_with = "btw"
        )]
        shown: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Have something new done that goes on from what a Session or a Task did. It is a Task of its
    /// own: what the earlier one was for, and what you accepted of it, stays as it is. It uses the
    /// same Session if both work towards one Goal and nothing speaks against it, and a new one
    /// otherwise. To ask about what was done, use `sei session send --btw`; to do the same once
    /// more, `sei tasks run`.
    Continue {
        /// Full Session ID or exact name, or the ID of the Task.
        target: String,
        /// What is to be done.
        #[arg(required_unless_present = "dry_run")]
        content: Option<String>,
        /// Otherwise the first line of that.
        #[arg(long)]
        title: Option<String>,
        /// What it works towards. Otherwise the Goal of the earlier Task, if that is still open.
        #[arg(long, value_name = "GOAL")]
        goal: Option<String>,
        /// When it is done, for the model.
        #[arg(long)]
        done_when: Option<String>,
        #[command(flatten)]
        verify: Verify,
        /// Use a new Session in any case.
        #[arg(long)]
        new_session: bool,
        /// Go on in the same Session if it can, also if its model has to read all of that anew.
        #[arg(long, conflicts_with = "new_session")]
        same_session: bool,
        /// What a new Session runs on: codex, claude or pi.
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// How much its model is to think, as in `sei exec`.
        #[arg(long)]
        effort: Option<String>,
        /// Only show where it would go on. Nothing is made and nothing runs.
        #[arg(long)]
        dry_run: bool,
        /// Return once the run is durably accepted. It goes on.
        #[arg(long)]
        no_wait: bool,
        /// Print where it goes on as JSON.
        #[arg(long, requires = "dry_run")]
        json: bool,
    },
    /// Let the agents of two Sessions send each other messages. Neither can read the other's
    /// history or files. One that does not run in a sandbox can send, and gets no message. With
    /// one ID, shows what that Session is linked to.
    Link {
        /// The full Session ID.
        session: String,
        /// The other one's.
        other: Option<String>,
    },
    /// End that. What still waits to be read is not given out any more.
    Unlink { session: String, other: String },
    /// Choose the harness and model of the Session's next inputs. A turn that runs now, and
    /// inputs that already wait, keep theirs. The new one is given what it has not seen of the
    /// conversation, with the first input it gets.
    Switch {
        /// Full Session ID or exact name.
        target: String,
        /// codex, claude or pi. Without it, only the model or the effort changes.
        #[arg(
            long,
            visible_alias = "provider",
            value_name = "NAME",
            required_unless_present_any = ["model", "effort"]
        )]
        harness: Option<String>,
        /// A model that harness knows. Without it, the harness chooses.
        #[arg(long)]
        model: Option<String>,
        /// How much the model is to think, in the harness's own words, such as `low` or `high`. One
        /// that it does not take is refused before anything is sent.
        #[arg(long)]
        effort: Option<String>,
        /// Also stop the turn that runs now. A Task goes on at once on the new harness; any other
        /// Session waits for your next message. Without it, that turn ends on the harness it
        /// started on.
        #[arg(long)]
        now: bool,
    },
    /// Start a new Session from an earlier point of this one, which goes on unchanged. Prints
    /// the new Session's ID.
    Fork {
        /// Full Session ID or exact name.
        target: String,
        /// The last position to keep, as shown by `sei logs`.
        #[arg(long, value_name = "N")]
        at_seq: i64,
        /// Also put the code as it was at that point into a new worktree. Without it, the new
        /// Session works on the same files.
        #[arg(long)]
        code: bool,
        #[arg(long)]
        json: bool,
    },
    /// Have a Session at rest go on on another machine, or on this one. It takes what is in its
    /// files along, also what is not committed. A folder of yours stays as it is, and the Session
    /// goes on in a copy of it.
    Move {
        /// The full Session ID.
        session_id: String,
        /// Its name or ID in `sei worker list`; `local` is this machine.
        #[arg(long)]
        worker: String,
    },
    /// Write a Session as a session file of another CLI, which can then resume it by its own
    /// ID. The file is a copy of its own. Prints its path.
    ExportNative {
        /// Full Session ID or exact name.
        target: String,
        #[arg(long, value_name = "CLI", value_parser = ["claude", "codex", "pi"])]
        to: String,
        /// Only say what would be written and what would be lost.
        #[arg(long)]
        dry_run: bool,
        /// Write this file instead, in place of one where the CLI looks for its sessions.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Take over a session file of another CLI as a new Session, which goes on with the first
    /// input you send. The file is only read. Prints the new Session's ID.
    ImportNative {
        /// The session file.
        source: PathBuf,
        #[arg(long, value_name = "CLI", value_parser = ["claude", "codex", "pi"])]
        from: String,
        #[arg(
            long,
            required_unless_present = "workspace",
            conflicts_with = "workspace"
        )]
        project: Option<String>,
        #[arg(long, visible_alias = "wks")]
        workspace: Option<String>,
        /// The Bot it belongs to; the project's Coordinator by default.
        #[arg(long, value_name = "BOT-ID")]
        bot: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Take a Session at rest back to an earlier point. Its history is kept and can be returned
    /// to; what already happened outside is not undone. Prints the message that left first, to
    /// change and send again.
    Rewind {
        /// Full Session ID or exact name.
        target: String,
        /// The last position to keep, as shown by `sei logs`. 0 keeps nothing.
        #[arg(
            long,
            value_name = "N",
            required_unless_present = "undo",
            conflicts_with = "undo"
        )]
        at_seq: Option<i64>,
        /// Return to where the Session was before its last rewind.
        #[arg(long)]
        undo: bool,
        /// What goes back.
        #[arg(long = "target", id = "mode", value_name = "WHAT", value_parser = ["chat", "code", "both"])]
        mode: String,
        /// Do it without asking. Without a terminal, nothing happens unless this is given.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Permanently empty all that a Session itself wrote, archived or not. Without an option it
    /// only shows what would go, what stays, and what it cannot reach.
    Purge {
        /// The full Session ID.
        session_id: String,
        /// Also empty what forks of it still read. Without this, that part stays.
        #[arg(long)]
        shared: bool,
        #[command(flatten)]
        step: purge::Step,
    },
    /// Take the Task of this Session over from its Bot. What runs now runs to its end; after that
    /// only you go on with it, until you hand it back. Other Tasks are not affected.
    Takeover {
        /// Full Session ID or exact name, or the Task's ID.
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Give a Task that you took over back to its Bot, which first reads what happened to it
    /// meanwhile.
    HandBack {
        /// Full Session ID or exact name, or the Task's ID.
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Show what the running turn is doing, as far as its harness reported it.
    Status {
        /// Full Session ID or exact name.
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// See and change what waits.
    Queue {
        #[command(subcommand)]
        action: Queue,
    },
}

#[derive(Subcommand)]
enum Queue {
    /// Show the inputs that wait, run or need a review, or one input by its ID.
    List {
        target: String,
        #[arg(long, value_name = "QUEUE-ID")]
        item: Option<String>,
        /// Return once this input's own turn has ended, or once it needs you. Leaving with
        /// Ctrl+C takes nothing back.
        #[arg(long, requires = "item")]
        wait: bool,
        #[arg(long)]
        json: bool,
    },
    /// Take back an input that was not sent yet, and print its text.
    Recall { item: String },
    /// Put a waiting input before another one, or last.
    Move {
        item: String,
        #[arg(long, value_name = "QUEUE-ID")]
        before: Option<String>,
    },
    /// Put a waiting input first.
    Jump { item: String },
    /// Add a waiting input to the turn that runs now, without stopping it. It is still the
    /// same input. Where that is not possible, it goes on waiting. If the turn ends before it
    /// takes it, it stays as a draft.
    Steer {
        item: String,
        /// This turn only, as shown by `sei session status`.
        #[arg(long, value_name = "TURN-ID")]
        turn: Option<String>,
    },
    /// Send guidance that did not reach its turn as a message of its own.
    Send { item: String },
    /// Let paused inputs go on after a stop, a failure or a lost turn.
    Resume {
        target: String,
        /// You checked what this input left behind; its outcome is unknown. It is not sent again.
        #[arg(long, value_name = "QUEUE-ID")]
        reviewed: Option<String>,
        /// Take every waiting input back instead.
        #[arg(long)]
        discard: bool,
    },
}

#[derive(Subcommand)]
enum Diary {
    /// Show what a Session or Bot said and did, newest first.
    Read {
        /// The full ID of the Session or Bot.
        #[arg(long)]
        agent: String,
        /// Only this day, as YYYY-MM-DD.
        #[arg(long)]
        date: Option<String>,
        /// Only what came before this entry; for the next page.
        #[arg(long)]
        before_seq: Option<u64>,
        /// At most 100.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Permanently empty one event that is not archived. Without an option it only shows what
    /// would go and what it cannot reach.
    EraseEvent {
        /// The event's ID, as `sei logs --positions` lists it.
        event_id: String,
        #[command(flatten)]
        step: purge::Step,
    },
    /// Find text in what you and your agents said, newest first.
    Search {
        query: String,
        /// Only this Session or Bot.
        #[arg(long)]
        agent: Option<String>,
        /// From this day on, as YYYY-MM-DD.
        #[arg(long)]
        from: Option<String>,
        /// Up to and including this day.
        #[arg(long)]
        to: Option<String>,
        /// At most 100.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Checkpoint {
    /// A workspace's snapshots, oldest first.
    List { workspace_id: String },
    /// Take a snapshot now.
    Create {
        workspace_id: String,
        /// A note to keep with it.
        #[arg(long)]
        note: Option<String>,
        /// The Session whose series it joins. Defaults to the last one that worked here.
        #[arg(long = "agent")]
        session_id: Option<String>,
    },
    /// Put the code back as it was. The current state is saved first, so this can be undone;
    /// with several repositories or changes made outside Sei, it restores into a new directory.
    Rollback { checkpoint_id: String },
    /// What changed between two snapshots, or between one and the files now.
    Diff { from: String, to: Option<String> },
}

#[derive(Subcommand)]
enum Provider {
    /// Show where each CLI is, its version, whether it is signed in, and whether Sei can use it.
    List {
        /// Also ask the vendors' registry for the newest versions.
        #[arg(long)]
        check_updates: bool,
    },
    /// Run the vendor's official installer for each CLI that is not here yet.
    Install {
        /// `claude`, `codex` or `pi`.
        names: Vec<String>,
        /// All three.
        #[arg(long)]
        top3: bool,
    },
    /// Update a CLI with its own update command.
    Update { name: String },
    /// Have Sei keep a copy of its own for work in sandboxes, and keep that up to date. What you
    /// installed stays as it is.
    Manage {
        /// `claude`, `codex` or `pi`.
        name: String,
        /// Begin new conversations with what you installed again.
        #[arg(long)]
        stop: bool,
    },
    /// Try out in a sandbox whether a harness does all that Sei relies on. Sei plays the model,
    /// so this costs nothing and asks nobody.
    Check {
        /// `claude`, `codex`, `pi`, `opencode`, or `plugin/<name>` for one of a plugin.
        name: String,
        /// The project that has the plugin.
        #[arg(long)]
        project: Option<String>,
        /// Try one of a plugin with the newer version of Sei that was downloaded and waits.
        #[arg(long)]
        next: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Outbound {
    /// Show them. What waits for one stays held.
    List,
    /// Look at the host once more. If that does not tell, take your word for it.
    #[command(group(clap::ArgGroup::new("result").required(true)))]
    Settle {
        operation_id: String,
        /// The host has it.
        #[arg(long, group = "result")]
        arrived: bool,
        /// The host does not have it and will not get it.
        #[arg(long, group = "result")]
        failed: bool,
    },
}

#[derive(Subcommand)]
enum Project {
    /// Show the projects, with their IDs and folders.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Register a folder or repository and create its Project Coordinator.
    Add {
        path: PathBuf,
        /// What you want to reach. The coordinator suggests the first pieces of work for it at once.
        /// Without it nothing runs, and no model is asked.
        #[arg(long, value_name = "TEXT")]
        goal: Option<String>,
        /// What the coordinator runs on: codex, claude or an agent elsewhere. Without it, what @sei
        /// runs on.
        #[arg(long, value_name = "NAME", requires = "goal")]
        harness: Option<String>,
        #[arg(long, requires = "harness")]
        model: Option<String>,
        /// How much its model is to think, as in `sei exec`.
        #[arg(long, requires = "harness")]
        effort: Option<String>,
    },
    /// Show a project and the repository configuration waiting for approval.
    Inspect { project_id: String },
    /// Stop all that runs in a project, here and on other machines, and start nothing more in it.
    /// Its Tasks and their order stay, and its coordinator still answers you.
    Pause { project_id: String },
    /// Let a paused project go on, once you looked at what the pause found.
    Resume { project_id: String },
    /// Show or set how a project works. What you change counts for what begins after that. What its
    /// coordinator itself runs on is set with `sei bot set`.
    Settings {
        project_id: String,
        /// What the project is called.
        #[arg(long)]
        name: Option<String>,
        /// What new Sessions run on where nobody names something else: codex, claude, pi or opencode.
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        #[arg(long, requires = "harness")]
        model: Option<String>,
        /// How much the model is to think, in the harness's own words, such as `low` or `high`. One
        /// that it does not take is refused before anything is sent.
        #[arg(long, requires = "harness")]
        effort: Option<String>,
        /// Forget that again. Sessions run on codex then, and work of a Bot on what the Bot runs on.
        #[arg(long, conflicts_with = "harness")]
        any_harness: bool,
        /// Whether runs that a usage limit stopped go on by themselves once it is over. Off, each asks
        /// you then.
        #[arg(long, value_name = "on|off", value_parser = on_off)]
        after_limit: Option<bool>,
        /// Whether you get no notice of what is merely done. What waits for you always gives one.
        #[arg(long, value_name = "on|off", value_parser = on_off)]
        quiet: Option<bool>,
        /// Whether agents go on by themselves with the pull requests that they open, in Tasks that open
        /// one from now on. `sei tasks follow` says so for one Task, and says what it means.
        #[arg(long, value_name = "on|off", value_parser = on_off)]
        follow_pulls: Option<bool>,
        /// Add another Git repository on this machine to the project, by the path of its folder. It
        /// goes by the name of that folder, and Tasks can then work in it.
        #[arg(long, value_name = "PATH")]
        add_repo: Option<PathBuf>,
        /// Take one out again, by its name. What works in it goes on.
        #[arg(long, value_name = "NAME", conflicts_with = "add_repo")]
        drop_repo: Option<String>,
        /// Say to everybody who works in the project what this file has now, up to 16 KiB. Who works
        /// already is told before they go on. Sei does not read the file again.
        #[arg(long, value_name = "FILE")]
        instructions: Option<PathBuf>,
        /// Say nothing of that kind any more.
        #[arg(long, conflicts_with = "instructions")]
        no_instructions: bool,
    },
    /// What there is to know about a project: what you say to all who work in it, what is noted, who
    /// was told that, and what its work found out and delivered.
    Context {
        project_id: String,
        /// Also what was noted before, and why it does not count any more.
        #[arg(long)]
        history: bool,
        #[arg(long)]
        json: bool,
    },
    /// The files that you keep with a project, for its Tasks to work from. Each version stays as it was
    /// when you added it. Give one to a Task with `--use`.
    #[command(subcommand)]
    Files(library::Library),
    /// Give a Session that belongs to no project one, with its history, its Tasks and its folder.
    /// What has a project stays there for good.
    Adopt {
        /// The Session, by its ID, name or title.
        session: String,
        /// The project that gets it.
        #[arg(long, value_name = "PROJECT_ID", required_unless_present = "new")]
        into: Option<String>,
        /// Make its folder a new project with this name.
        #[arg(long, value_name = "NAME", conflicts_with = "into")]
        new: Option<String>,
    },
    /// Pause a project and put it away with its coordinator. What you allowed for it is
    /// withdrawn; `restore` brings the project back, but not that.
    Archive { project_id: String },
    /// Remove a project and archive its coordinator. History is kept; `restore` undoes it.
    Remove { project_id: String },
    /// Bring back a removed or archived project and its coordinator under the same IDs.
    Restore { project_id: String },
    /// Show or set which of the daemon's launching environment variables this project's
    /// harnesses may see when `sei exec --pass-env` asks for them.
    Env {
        project_id: String,
        /// Allow exactly these names, replacing the list. Repeat for each.
        #[arg(long = "allow", value_name = "NAME")]
        allow: Vec<String>,
        /// Allow none.
        #[arg(long, conflicts_with = "allow")]
        clear: bool,
    },
    /// Show or set what this project's harnesses may do with the credentials in `config.toml`.
    Outbound {
        project_id: String,
        /// Allow exactly these, replacing the list: `llm:<credential>:<model>`,
        /// `svc:<credential>:/<path>` to read that path, `git:<credential>:fetch`, or
        /// `git:<credential>:push:refs/heads/<branch>`. Repeat for each.
        #[arg(long = "allow", value_name = "PERMISSION")]
        allow: Vec<String>,
        /// Allow none.
        #[arg(long, conflicts_with = "allow")]
        clear: bool,
    },
    /// Show or set whether agents in this project learn what other Tasks found and delivered.
    Results {
        project_id: String,
        /// Whether Tasks and Goals made from now on share theirs. It is off at first. Off also
        /// hides at once what was shared before.
        #[arg(long, value_name = "on|off", value_parser = on_off)]
        share: Option<bool>,
        /// Whether agents that work in this project may look for them. It is off at first.
        #[arg(long, value_name = "on|off", value_parser = on_off)]
        read: Option<bool>,
    },
    /// Show what was delivered to a branch and is not on yours yet. With `--commit`, bring your
    /// branch there, which has to be the one that the project's folder is on.
    ///
    /// Nothing happens unless that is a plain step forward and leaves your uncommitted changes
    /// alone.
    Apply {
        project_id: String,
        /// The branch, instead of the one that the project's folder is on.
        #[arg(long)]
        line: Option<String>,
        /// Another repository of the project than its own folder, by its name.
        #[arg(long, value_name = "NAME")]
        repo: Option<String>,
        /// The commit that you were shown.
        #[arg(long, value_name = "COMMIT")]
        commit: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

fn on_off(text: &str) -> Result<bool, String> {
    match text {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("say on or off".into()),
    }
}

#[derive(Subcommand)]
enum Daemon {
    /// Start the service and keep it running until stopped.
    Start {
        /// Never use the public network: no installs, updates or version checks. Holds until
        /// the service stops; `offline = true` in `config.toml` makes it permanent.
        #[arg(long)]
        offline: bool,
        /// Give this machine no Sessions, only the turns of Bots, from now on. `sei worker drain
        /// local --undo` ends that.
        #[arg(long)]
        no_worker: bool,
        /// Stay until the service stops. If this command ends first, the service goes on. WSL
        /// ends a Linux in which no command runs, and the service with it: this one prevents that.
        #[arg(long)]
        hold: bool,
        /// Revoke this device before any device can connect. Give it more than once for several.
        #[arg(long, value_name = "DEVICE_ID")]
        revoke: Vec<sei_types::id::DeviceId>,
    },
    /// Stop the service.
    Stop,
    /// Have this version of Sei take over from the running service. Running turns go on.
    Upgrade {
        /// How many seconds running turns and background jobs may take to end first. No new
        /// turn starts meanwhile. What still runs then goes on under this version.
        #[arg(long, default_value_t = 0, value_name = "SECONDS")]
        wait: u64,
        /// Not if that ends anything: nobody said that it may.
        #[arg(long, hide = true)]
        by_itself: bool,
        /// Read the launching environment from stdin instead of inheriting it.
        #[arg(long, hide = true)]
        env_stdin: bool,
    },
    /// Have a downloaded version take over, and see to it that something serves the Space afterwards.
    #[command(hide = true)]
    Renew { program: PathBuf },
    /// Report whether the service runs, and whether it can store what happens.
    Status,
    /// Show or change the protocols that other applications can speak with this Space.
    Protocols {
        #[command(subcommand)]
        action: Option<Protocols>,
        #[arg(long)]
        json: bool,
    },
    /// Copy the database, or check what is stored.
    Db {
        #[command(subcommand)]
        action: Db,
    },
    /// Run the service in this process (used when Sei starts it on demand).
    #[command(hide = true)]
    Run {
        #[arg(long)]
        explicit: bool,
        #[arg(long)]
        offline: bool,
        /// Read the launching environment from stdin instead of inheriting it.
        #[arg(long)]
        env_stdin: bool,
        /// Take over from the daemon of this launch.
        #[arg(long, value_name = "GENERATION")]
        replaces: Option<String>,
        #[arg(long)]
        revoke: Vec<sei_types::id::DeviceId>,
    },
}

/// A version is named like `ag-ui@1.0`.
#[derive(Subcommand)]
enum Protocols {
    /// Use this version for applications that name none, from their next request on.
    Use { protocol: String },
    /// Give nothing new to this version, and end it once nothing uses it. Refused while a paired
    /// device could not do without it.
    Stop { protocol: String },
    /// Take this version out at once, also from what uses it now. Work goes on, and this command
    /// still reaches the Space.
    Withdraw { protocol: String },
    /// Have a version back that was stopped, withdrawn or failed.
    Restore { protocol: String },
}

#[derive(Subcommand)]
enum Db {
    /// Write a copy of the database as it is now to a new file. Work goes on meanwhile.
    ///
    /// Attachments and archived history are not in it: keep a copy of the Space's `blobs`
    /// directory with it, or use `sei space export`, which has everything in one encrypted file.
    Backup { path: PathBuf },
    /// Check that the database, some of the stored files and the newest automatic backup are whole.
    ///
    /// Exits 1 if something is not. That all is whole does not show that nothing is missing.
    Verify {
        #[arg(long)]
        json: bool,
    },
}

/// Windows gives the first thread only 1 MB, which a Worker's turn does not fit in. This is what it
/// has elsewhere.
#[cfg(windows)]
fn main() -> ExitCode {
    let own = std::thread::Builder::new().stack_size(8 << 20).spawn(run);
    own.expect("start a thread")
        .join()
        .unwrap_or(ExitCode::from(101))
}

#[cfg(unix)]
fn main() -> ExitCode {
    run()
}

fn run() -> ExitCode {
    // Whoever started Sei may have files open that no agent or plugin it starts may reach.
    // On macOS a sandbox closes them as it starts.
    #[cfg(target_os = "linux")]
    close_fds::CloseFdsBuilder::new().cloexecfrom(3);
    sei_control::programs::hold();
    let args: Vec<String> = std::env::args().collect();
    if request::wanted(&args) {
        let request = request::Request::parse_from(&args);
        let Some(home) = space_home(request.home.clone()) else {
            eprintln!("error: no home directory; set SEI_HOME or pass --home");
            return ExitCode::from(2);
        };
        if let Err(e) = remote::choose(&home, request.host.clone()) {
            return finish(Err((1, e.to_string())));
        }
        let runtime = tokio::runtime::Runtime::new().expect("start the async runtime");
        return finish(runtime.block_on(request::run(&home, request)));
    }
    let cli = Cli::parse();
    if cli.version {
        // A version query never runs a command alongside it.
        if cli.command.is_some() {
            eprintln!("error: --version cannot be combined with a command");
            return ExitCode::from(2);
        }
        println!("sei {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let Some(command) = cli.command else {
        eprintln!("error: no command given; see `sei --help`");
        return ExitCode::from(2);
    };
    let home = match space_home(cli.home) {
        Some(home) => home,
        None => {
            eprintln!("error: no home directory; set SEI_HOME or pass --home");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = remote::choose(&home, cli.host) {
        return finish(Err((1, e.to_string())));
    }
    // The daemon tries a harness out in the middle of a request, which nests deeply. Its threads get
    // what the main thread has; only what is used takes memory.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 << 20)
        .build()
        .expect("start the async runtime");
    let result = runtime.block_on(async {
        let action = match command {
            Command_::Daemon {
                action: Daemon::Status,
            } if remote::chosen().is_some() => {
                return send(&home, "daemon.status", json!({}), None).await.map_err(fail);
            }
            Command_::Daemon { .. } | Command_::Update { .. } if remote::chosen().is_some() => {
                return Err((
                    2,
                    "a service is started, stopped and upgraded on its own machine; for the one here, \
                     add `--host local`"
                        .into(),
                ));
            }
            Command_::Daemon { action } => action,
            Command_::Device { action } => return remote::device(&home, action).await.map_err(fail),
            Command_::Space { action } => return remote::space(&home, action).await.map_err(fail),
            Command_::Relay { action } => return relay::run(&home, action).await.map_err(fail),
            Command_::Telemetry { action } => {
                return telemetry::run(&home, action).await.map_err(fail);
            }
            Command_::Update { action } => return update::run(&home, action).await,
            Command_::Web { port } => return web::run(&home, port).await.map_err(fail),
            Command_::Worker { action } => return worker::run(&home, action).await.map_err(fail),
            Command_::Host { action } => return remote::host(&home, action).await.map_err(fail),
            Command_::Provider { action } => return provider(&home, action).await,
            Command_::Outbound { action } => return outbound(&home, action).await.map_err(fail),
            Command_::Project {
                action:
                    Project::Add {
                        path,
                        goal: Some(goal),
                        harness,
                        model,
                        effort,
                    },
            } => {
                let choice = json!({ "harness": harness, "model": model, "effort": effort });
                return bot::kickoff(&home, &path, goal, choice).await;
            }
            Command_::Project {
                action: Project::Files(action),
            } => return library::run(&home, action).await,
            Command_::Project { action } => return project(&home, action).await.map_err(fail),
            Command_::Tool { action } => return tool::tool(&home, action).await.map_err(fail),
            Command_::Talk { action } => return talk::talk(&home, action).await.map_err(fail),
            Command_::Results { action } => {
                return results::results(&home, action).await.map_err(fail);
            }
            Command_::Workspace { action } => return workspace(&home, action).await.map_err(fail),
            Command_::Checkpoint { action } => {
                let (method, params) = match action {
                    Checkpoint::List { workspace_id } => {
                        ("checkpoint.list", json!({ "workspace_id": workspace_id }))
                    }
                    Checkpoint::Create {
                        workspace_id,
                        session_id,
                        note,
                    } => (
                        "checkpoint.create",
                        json!({ "workspace_id": workspace_id, "session_id": session_id.as_deref().map(session_of), "note": note }),
                    ),
                    Checkpoint::Diff { from, to } => {
                        ("checkpoint.diff", json!({ "from": from, "to": to }))
                    }
                    Checkpoint::Rollback { checkpoint_id } => (
                        "checkpoint.rollback",
                        json!({ "checkpoint_id": checkpoint_id }),
                    ),
                };
                return send(&home, method, params, None).await.map_err(fail);
            }
            Command_::Exec {
                project,
                workspace,
                harness,
                model,
                effort,
                ephemeral,
                agent,
                pass_env,
                no_wait,
                race,
                how,
                attach,
                verify,
                prompt,
            } => {
                if ephemeral {
                    return bot::ask(&home, agent, project, prompt).await;
                }
                if !race.is_empty() {
                    let title: String = prompt.trim().lines().next().unwrap_or_default().into();
                    let title: String = title.chars().take(80).collect();
                    let made = json!({ "project_id": project, "kind": "task", "title": title,
                        "objective": prompt, "verify": verify.command });
                    let made = call(&home, "work_item.create", made, Some(new_key())).await;
                    let made = made.map_err(fail)?;
                    let task = made["work_item_id"].as_str().unwrap_or_default();
                    let mut asked = how.asked(task, &race);
                    asked["repair_attempts"] = json!(verify.repair_attempts);
                    asked["pass_env"] = json!(pass_env);
                    let done = race::start(&home, asked, (no_wait, false)).await;
                    return done.map_err(|(code, why)| (code, format!("{why} (Task {task})")));
                }
                let project_and_workspace = project.is_some() && workspace.is_some();
                let params = json!({ "project_id": project, "workspace_id": workspace,
                    "harness": harness, "model": model, "effort": effort, "prompt": prompt, "pass_env": pass_env,
                    "background": no_wait, "interactive": attended(), "cwd": here().ok(), "verify": verify.command,
                    "repair_attempts": verify.repair_attempts,
                    "attach": attach::hand_over(&home, &attach).await? });
                if project_and_workspace {
                    return Err((2, "pass only one of --project or --workspace".into()));
                }
                return exec(&home, "session.exec", params).await;
            }
            Command_::Tasks { action } => return tasks::run(&home, action).await,
            Command_::Run { action } => return tasks::runs(&home, action).await,
            Command_::Gate { action } => return tasks::gates(&home, action).await,
            Command_::Agents { json, copied } => return agents(&home, json, copied).await,
            Command_::Trace { of, limit, json } => {
                let params = json!({ "of": of, "limit": limit });
                let found = (call(&home, "trace.inspect", params, None).await).map_err(fail)?;
                match json {
                    true => println!("{found}"),
                    false => trace::show(&found),
                }
                return Ok(());
            }
            Command_::Corpus { action } => return trace::corpus(&home, action).await,
            Command_::Debug { action } => return trace::debug(&home, action).await,
            Command_::Usage {
                by,
                project,
                since,
                agent,
                provider,
                json,
            } => {
                let params = json!({ "target": agent, "provider": provider, "by": by,
                    "project_id": project, "since": since });
                let found = (call(&home, "usage.get", params, None).await).map_err(fail)?;
                if json {
                    println!("{found}");
                    return Ok(());
                }
                let models = found["models"].as_array().map_or(&[][..], Vec::as_slice);
                if models.is_empty() {
                    println!("no turns yet");
                }
                for model in models {
                    println!("{}", usage_line(model, &by));
                }
                return Ok(());
            }
            Command_::Diary { action } => return diary(&home, action).await,
            Command_::Session { action } => return session(&home, action).await,
            Command_::Attach {
                target,
                ui,
                pass_env,
            } if ui == "tui" => return terminal::screen(&home, &target, &pass_env).await,
            Command_::Attach { target, .. } => return follow(&home, &target, true, false).await,
            Command_::Logs {
                target,
                follow: live,
                positions,
            } => return follow(&home, &target, live, positions).await,
            Command_::Stop { session_id, turn } => return stop_session(&home, &session_id, turn).await,
            Command_::Resume {
                session_id,
                prompt,
                harness,
                model,
                effort,
                rebuild,
                pass_env,
                attach,
            } => {
                let request = request::Request {
                    attach,
                    home: None,
                    host: None,
                    print: true,
                    background: false,
                    continue_: false,
                    resume: Some(session_id),
                    rebuild,
                    fork_session: false,
                    output_format: Some(request::Format::Json),
                    json: false,
                    project: None,
                    workspace: None,
                    harness,
                    model,
                    effort,
                    pass_env,
                    verify: Verify::default(),
                    prompt: Some(prompt),
                };
                return request::run(&home, request).await;
            }
            Command_::Doctor { bundle, json } => return doctor::run(&home, bundle, json).await,
            Command_::Bot { action } => return bot::run(&home, action).await,
            Command_::Acp { agent } => return acp::serve(&home, &agent).await,
            Command_::Mcp { action } => return mcp::run(home, action).await,
            Command_::Plugin { action } => return plugin::run(home, action).await,
            Command_::Channel { action } => return channel::run(&home, action).await,
            Command_::Estop(asked) => return estop::run(&home, asked).await,
            Command_::Mode(asked) => return mode::run(&home, asked).await,
            Command_::Account { action } => return account::run(&home, action).await,
            Command_::Feed { action } => return feed::run(&home, action).await,
            Command_::NeedsYou { json } => {
                return feed::run(&home, feed::Feed::needs_you(json)).await;
            }
            Command_::Terminal { action } => return terminal::run(&home, action).await,
            #[cfg(windows)]
            Command_::PtyKeep { socket, program } => {
                let code = (sei_worker::terminal::keep(&socket, &program).await)
                    .map_err(|e| (1, e.to_string()))?;
                std::process::exit(code.cast_signed());
            }
            Command_::PtyHost {
                surface,
                socket,
                window,
                cols,
                rows,
                program,
            } => {
                let spec = sei_worker::terminal::Spec {
                    surface,
                    socket,
                    window: std::time::Duration::from_secs(window),
                    cols,
                    rows,
                    program,
                };
                return (sei_worker::terminal::host(spec).await).map_err(|e| (1, e.to_string()));
            }
            Command_::Inside {
                port,
                socket,
                program,
            } => {
                let code = sei_worker::sandbox::inside(port, socket, program).await;
                std::process::exit(code.map_err(|e| (1, e.to_string()))?);
            }
            Command_::Work { rejoin, window } => {
                let mut terminate =
                    sei_os::signal::Terminate::new().map_err(|e| (1, e.to_string()))?;
                let stop = async move {
                    terminate.recv().await;
                };
                let window = std::time::Duration::from_secs(window);
                let rejoin = (rejoin.map(|path| sei_worker::link::Rejoin::bind(&path, window)))
                    .transpose()
                    .map_err(|e| (1, e.to_string()))?;
                let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
                return sei_worker::link::serve(stdin, stdout, rejoin, stop)
                    .await
                    .map_err(|e| (1, e.to_string()));
            }
        };
        match action {
            Daemon::Run {
                explicit,
                offline,
                env_stdin,
                replaces,
                revoke,
            } => {
                // Detach from the launching terminal's session. On Windows it was started without.
                #[cfg(unix)]
                let _ = nix::unistd::setsid();
                let ambient = launch_env(env_stdin).map_err(|e| (1, e.to_string()))?;
                sei_control::daemon::run(&home, explicit, offline, replaces, &revoke, ambient)
                    .await
                    .map_err(|e| (e.exit_code(), e.to_string()))
            }
            Daemon::Start {
                offline,
                no_worker,
                hold,
                revoke,
            } => {
                async {
                    let started = start(&home, offline, &revoke).await;
                    match started {
                        // Whatever started this would only start it again and again.
                        Err(e) if hold && sei_control::handover::restricted(&home) => {
                            eprintln!("{e}");
                            renew::mended(&home).await?;
                            start(&home, offline, &revoke).await?;
                        }
                        started => started?,
                    }
                    if no_worker {
                        call(&home, "worker.drain", json!({ "worker": "local" }), None).await?;
                    }
                    if hold {
                        stay(&home).await?;
                    }
                    Ok(())
                }
                .await
                .map_err(fail)
            }
            Daemon::Stop => stop(&home).await.map_err(fail),
            Daemon::Upgrade {
                wait,
                by_itself,
                env_stdin,
            } => {
                let ambient = launch_env(env_stdin).map_err(|e| (1, e.to_string()))?;
                upgrade(&home, wait, by_itself, ambient).await
            }
            Daemon::Renew { program } => renew::by_itself(&home, &program).await,
            Daemon::Status => status(&home).await.map_err(fail),
            Daemon::Db { action } => database(&home, action).await,
            Daemon::Protocols { action, json } => protocols(&home, action, json).await,
        }
    });
    finish(result)
}

fn finish(result: Result<(), (u8, String)>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, message)) => {
            eprintln!("error: {message}");
            ExitCode::from(code)
        }
    }
}

/// Whether a person started this command at a terminal and can see what it does. An agent's own
/// commands carry its marker, also when it gives them a terminal.
pub fn attended() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && !by_agent()
}

fn by_agent() -> bool {
    local::AGENTS
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

/// A completed turn succeeds only when the check it was asked to pass did pass.
fn verified(check: &serde_json::Value) -> Result<(), (u8, String)> {
    let status = match check["status"].as_str() {
        Some("passed") => return Ok(()),
        None if check.is_null() => return Ok(()),
        status => status.unwrap_or("unverified"),
    };
    let mut message = format!(
        "not verified ({status}): {}",
        check["reason"].as_str().unwrap_or_default()
    );
    let last = check["runs"].as_array().and_then(|runs| runs.last());
    for path in last
        .and_then(|run| run["changed_files"].as_array())
        .into_iter()
        .flatten()
    {
        message.push_str(&format!(
            "\n  changed: {}",
            path.as_str().unwrap_or_default()
        ));
    }
    if let Some(output) = last.and_then(|run| run["output"].as_str()) {
        message.push_str(&format!("\n{output}"));
    }
    if let Some(stopped) = check["stopped"].as_str() {
        message.push_str(&format!("\nno further repair: {stopped}"));
    }
    Err((if status == "cancelled" { 130 } else { 1 }, message))
}

/// One exit contract for every way a turn is run: terminal, pipe or JSON.
fn outcome_exit(result: &serde_json::Value) -> Result<(), (u8, String)> {
    let vendor = match result["harness"].as_str() {
        Some("claude") => "Claude Code",
        Some("pi") => "Pi",
        Some("opencode") => "OpenCode",
        Some(harness) if harness.starts_with("agent/") => "agent",
        _ => "Codex",
    };
    let not_sent = result["outcome"]["not_sent"].as_str().unwrap_or_default();
    let reason = (result["outcome"]["end"]["reason"].as_str()).unwrap_or_default();
    match result["outcome"]["end"]["status"].as_str() {
        Some("completed") => {
            if result["outcome"]["left_native_session"].is_string() {
                eprintln!(
                    "note: the native session of {vendor} was full, so this turn ran in a new one that got \
                     the end of the conversation"
                );
            }
            verified(&result["verification"])
        }
        Some("blocked") => Err((
            3,
            match result["run"]["gate_id"].as_str() {
                Some(gate)
                    if result["run"]["outcome"].is_null()
                        && result["outcome"]["question"] == true =>
                {
                    format!(
                        "{vendor} asks you something, and the run waits for it, also after a \
                         restart: `sei gate inspect {gate}` shows the question, and `sei gate \
                         approve {gate} --note \"<answer>\"` answers it"
                    )
                }
                None if result["outcome"]["question"] == true => format!(
                    "{vendor} asked you to {}. Answer it with your next prompt to this Session",
                    result["outcome"]["end"]["requests"][0]
                        .as_str()
                        .unwrap_or("answer something")
                ),
                Some(gate) if result["run"]["outcome"].is_null() => format!(
                    "{vendor} asked for something not authorized. The run waits for your answer, \
                     also after a restart: `sei gate inspect {gate}` shows what it is, and \
                     `sei gate approve {gate}` or `sei gate deny {gate}` answers it"
                ),
                _ => format!(
                    "{vendor} asked for something not authorized; nobody can approve it here"
                ),
            },
        )),
        Some("cancelled") => Err((130, "the turn was cancelled".into())),
        // A retried key reports the original turn, which is not run again.
        None if result["session"]["fresh"] == false => Ok(()),
        _ if matches!(not_sent, "over_budget" | "circuit_open" | "elsewhere") => {
            Err((6, format!("the prompt was not sent: {reason}")))
        }
        // It was to go to another harness or model than the turn before it.
        _ if !not_sent.is_empty() && result["session"]["previous"].is_string() => Err((
            1,
            format!(
                "{vendor} did not get the prompt: {reason}. The Session is where it was; its \
                 next inputs run on what `sei session status` shows"
            ),
        )),
        _ if matches!(not_sent, "native_session_gone" | "history_changed") => Err((
            1,
            format!(
                "{vendor} no longer has {}, so the prompt was not sent. The Session's history is \
                 kept. `sei resume --rebuild` goes on in a new native session of {vendor} that starts from \
                 the end of that history, 32 KiB at most; everything else {vendor} knew is lost",
                match not_sent {
                    "native_session_gone" => "this native session",
                    _ => "this native session as it was: the last turn is missing from it",
                }
            ),
        )),
        _ if not_sent == "unavailable"
            && result["session"]["resume_native_session_id"].is_string() =>
        {
            Err((
                1,
                format!(
                    "{reason}. The native session of {vendor} is kept; fix the cause and resume again"
                ),
            ))
        }
        _ if !not_sent.is_empty() => Err((1, format!("the prompt was not sent: {reason}"))),
        _ => {
            let help = remedy(
                result["outcome"]["cause"].as_str().unwrap_or_default(),
                vendor,
            );
            let why = match reason {
                "" => "the turn did not complete",
                reason => reason.trim_end_matches('.'),
            };
            if let Some(at) = result["run"]["wakes_at"].as_str() {
                return Err((
                    1,
                    format!(
                        "{why}. The run rests until {at} and then goes on by itself, also after a \
                         restart of the daemon. `sei stop {}` ends it",
                        result["session"]["session_id"].as_str().unwrap_or_default()
                    ),
                ));
            }
            // This was the last one that starts without somebody looking at it.
            let code = match result["outcome"]["circuit_open"] == true {
                true => 6,
                false => 1,
            };
            Err((code, format!("{why}. {help}").trim_end().to_owned()))
        }
    }
}

async fn agents(home: &Path, as_json: bool, copied: bool) -> Result<(), (u8, String)> {
    if copied && remote::chosen().is_some() {
        let why = "copied history is only read on the machine it was copied to";
        return Err((2, why.into()));
    }
    let mut connection = open(home).await.map_err(fail)?;
    let sessions = connection
        .call("session.list", json!({ "copied": copied }))
        .await
        .map_err(fail)?;
    if as_json {
        println!("{sessions}");
        return Ok(());
    }
    for s in sessions.as_array().into_iter().flatten() {
        let running = if s["live"] == true {
            "running"
        } else if s["background"] != 0 {
            // Its turn ended, but not everything the turn started.
            "pending"
        } else {
            s["status"].as_str().unwrap_or("?")
        };
        println!(
            "{}  {:<8}  {}",
            s["session_id"].as_str().unwrap_or_default(),
            running,
            s["title"].as_str().unwrap_or_default()
        );
    }
    Ok(())
}

async fn diary(home: &Path, action: Diary) -> Result<(), (u8, String)> {
    let (method, params, json) = match action {
        Diary::EraseEvent { event_id, step } => {
            let params = json!({ "event_id": event_id });
            return purge::run(home, "diary.erase_event", params, &event_id, step).await;
        }
        Diary::Search {
            query,
            agent,
            from,
            to,
            limit,
            json,
        } => {
            let params = json!({ "query": query, "session_id": agent.as_deref().map(session_of), "from": from, "to": to,
                "limit": limit });
            ("diary.search", params, json)
        }
        Diary::Read {
            agent,
            date,
            before_seq,
            limit,
            json,
        } => {
            let params = json!({ "session_id": session_of(&agent), "date_from": date, "date_to": date,
                "before_seq": before_seq, "limit": limit });
            ("diary.read", params, json)
        }
    };
    let mut connection = open(home).await.map_err(fail)?;
    let found = connection.call(method, params).await.map_err(fail)?;
    if json {
        println!("{found}");
        return Ok(());
    }
    for e in found["entries"].as_array().into_iter().flatten() {
        let text = |key: &str| e[key].as_str().unwrap_or_default();
        println!(
            "{}  {}  {}: {}{}",
            e["seq"],
            text("occurred_at"),
            text("kind"),
            text("text").replace(char::is_control, " "),
            if e["truncated"] == true { "…" } else { "" }
        );
    }
    if let Some(seq) = found["before_seq"].as_i64() {
        eprintln!("sei: there is more; go on with --before-seq {seq}");
    }
    for m in found.as_array().into_iter().flatten() {
        let text = |key: &str| m[key].as_str().unwrap_or_default();
        println!(
            "{}  {}  {}: {}",
            text("date"),
            text("session_id"),
            text("sender"),
            text("excerpt").replace(char::is_control, " ")
        );
    }
    Ok(())
}

/// The Session of the Bot whose ID this is. Anything else is a Session's own.
pub(crate) fn session_of(named: &str) -> String {
    let bot = named.parse::<sei_types::id::AgentId>();
    bot.map_or_else(
        |_| named.into(),
        |id| sei_types::id::SessionId::from(id).to_string(),
    )
}

fn here() -> std::io::Result<String> {
    let cwd = sei_os::fs::full(&std::env::current_dir()?)?;
    Ok(cwd.to_string_lossy().into_owned())
}

async fn follow(
    home: &Path,
    target: &str,
    live: bool,
    positions: bool,
) -> Result<(), (u8, String)> {
    let cwd = here().map_err(|e| (1, e.to_string()))?;
    let mut connection = open(home).await.map_err(fail)?;
    request::follow(&mut connection, target, live, positions, &cwd).await
}

/// The entries of a list as somebody saw them.
fn seen_as(shown: &[String]) -> Result<serde_json::Value, (u8, String)> {
    if shown.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    let all = shown.iter().map(|one| {
        let (id, version) = one
            .rsplit_once('@')
            .ok_or_else(|| (2, format!("{}: name it as <id>@<version>", line(one))))?;
        Ok(json!({ "id": id, "version": version }))
    });
    all.collect::<Result<Vec<_>, _>>().map(|all| json!(all))
}

async fn link(
    home: &Path,
    one: String,
    other: Option<String>,
    on: bool,
) -> Result<(), (u8, String)> {
    if other.is_some() {
        by_a_person().map_err(fail)?;
    }
    let params = json!({ "session_id": one, "other": other, "on": on });
    let linked = (call(home, "session.link", params, None).await).map_err(fail)?;
    for other in linked.as_array().into_iter().flatten() {
        let text = |name: &str| line(other[name].as_str().unwrap_or_default());
        let note = match other["listens"] == true {
            true => "",
            false => "  not in a sandbox: it can send, and gets nothing",
        };
        println!(
            "{}  {}  {}{note}",
            text("session_id"),
            text("status"),
            text("title")
        );
    }
    Ok(())
}

async fn session(home: &Path, action: Session) -> Result<(), (u8, String)> {
    let (method, params, key) = match action {
        Session::Send {
            target,
            content,
            btw,
            harness,
            model,
            urgency,
            turn,
            pass_env,
            attach,
            shown,
            json,
        } => {
            if btw {
                return aside::ask(home, &target, "btw", content, (harness, model), Value::Null)
                    .await;
            }
            let params = json!({ "target": target, "content": content, "pass_env": pass_env,
                "urgency": urgency, "turn": turn, "cwd": here().ok(),
                "attach": attach::hand_over(home, &attach).await?, "shown": seen_as(&shown)? });
            let sent = (call(home, "agent.send", params, Some(new_key())).await).map_err(fail)?;
            if json {
                println!("{sent}");
            } else {
                println!("{}", sent["queue_item_id"].as_str().unwrap_or_default());
            }
            if sent["redacted"] == true {
                eprintln!("a secret was removed from this input; the harness gets it without");
            }
            if sent["status"] == "paused" {
                eprintln!(
                    "the queue is paused; see `sei session queue list {}`",
                    sent["session_id"].as_str().unwrap_or_default()
                );
            }
            return Ok(());
        }
        Session::Continue {
            target,
            content,
            title,
            goal,
            done_when,
            verify,
            new_session,
            same_session,
            harness,
            model,
            effort,
            dry_run,
            no_wait,
            json,
        } => {
            let params = json!({ "target": target, "content": content, "title": title, "goal_id": goal,
                "done_when": done_when, "verify": verify.command, "repair_attempts": verify.repair_attempts,
                "new_session": new_session, "same_session": same_session, "dry_run": dry_run });
            let made = call(home, "session.continue", params, Some(new_key())).await;
            let made = made.map_err(fail)?;
            let on = &made["goes_on"];
            if json {
                println!("{on}");
                return Ok(());
            }
            let text = |name: &str| line(on[name].as_str().unwrap_or_default());
            eprintln!("goes on from {}  {}", text("from"), text("title"));
            match on["session_id"].is_string() {
                true => eprintln!("in the same Session, {}", text("session_id")),
                false => eprintln!(
                    "in a new Session, because of the one before: {}",
                    text("because")
                ),
            }
            if on["undelivered"] == true {
                eprintln!("with the files that one left, which were not delivered yet");
            }
            if on["goal_id"].is_string() {
                eprintln!("for the Goal {}", text("goal_id"));
            }
            if dry_run {
                return Ok(());
            }
            let task = made["work_item_id"].as_str().unwrap_or_default();
            eprintln!("as {task}");
            if made["redacted"] == true {
                eprintln!("a secret was removed from it");
            }
            let from = (on["undelivered"] == true).then(|| on["from"].clone());
            let params = json!({ "work_item_id": task, "on": from, "harness": harness, "model": model,
                "effort": effort, "background": no_wait, "interactive": attended() });
            return exec(home, "work_item.run_again", params).await;
        }
        Session::Link { session, other } => return link(home, session, other, true).await,
        Session::Unlink { session, other } => return link(home, session, Some(other), false).await,
        Session::Switch {
            target,
            harness,
            model,
            effort,
            now,
        } => {
            let params = json!({ "target": target, "harness": harness, "model": model,
                "effort": effort, "now": now, "interactive": attended() });
            let key = Some(new_key());
            let to = (call(home, "agent.switch_provider", params, key).await).map_err(fail)?;
            let text = |v: &serde_json::Value| line(v.as_str().unwrap_or_default());
            println!("{}  {}", text(&to["session_id"]), next_line(&to["next"]));
            if to["stopped"] == true {
                println!("the turn that ran was stopped");
            }
            if let Some(run) = to["run"]["run_id"].as_str() {
                println!("its Task goes on there: {run}");
            }
            if let Some(why) = to["not_started"].as_str() {
                return Err((1, format!("its Task did not go on: {}", line(why))));
            }
            return Ok(());
        }
        Session::Fork {
            target,
            at_seq,
            code,
            json,
        } => {
            let params = json!({ "target": target, "at_seq": at_seq, "code": code });
            let made = (call(home, "agent.fork", params, Some(new_key())).await).map_err(fail)?;
            if json {
                println!("{made}");
            } else {
                println!("{}", made["session_id"].as_str().unwrap_or_default());
            }
            open_tools(&made);
            return Ok(());
        }
        Session::Move { session_id, worker } => {
            let params = json!({ "session_id": session_id, "worker": worker });
            let moved = (call(home, "session.move", params, None).await).map_err(fail)?;
            let of = |name: &str| moved[name].as_str().unwrap_or_default();
            println!("{}  {}", of("workspace_id"), of("root_path"));
            let to = moved["worker"].as_str().unwrap_or_default();
            match moved["copied"] == true {
                true => eprintln!("it goes on on {to}, in a copy of its files in that workspace"),
                false => eprintln!("it goes on on {to}"),
            }
            return Ok(());
        }
        Session::ExportNative {
            target,
            to,
            dry_run,
            out,
            json,
        } => {
            let out = out.map(std::path::absolute).transpose();
            let out = out.map_err(|e| (1, e.to_string()))?;
            let params = json!({ "target": target, "to": to, "dry_run": dry_run, "out": out });
            let made = (call(home, "agent.export_native", params, None).await).map_err(fail)?;
            if json {
                println!("{made}");
                return Ok(());
            }
            println!("{}", made["path"].as_str().unwrap_or_default());
            lost(&made["loss"]);
            if dry_run {
                eprintln!("nothing was written");
            } else {
                if let Some(resume) = made["resume"].as_str() {
                    let cwd = made["cwd"].as_str().unwrap_or_default();
                    eprintln!("in {cwd}, go on with `{resume}`");
                }
                eprintln!(
                    "this copy is on its own: what you later say or purge in Sei does not change it"
                );
            }
            return Ok(());
        }
        Session::ImportNative {
            source,
            from,
            project,
            workspace,
            bot,
            json,
        } => {
            let source = std::path::absolute(source).map_err(|e| (1, e.to_string()))?;
            let params = json!({ "from": from, "path": source, "project_id": project,
                "workspace_id": workspace, "bot": bot });
            let key = Some(new_key());
            let made = (call(home, "agent.import_native", params, key).await).map_err(fail)?;
            if json {
                println!("{made}");
            } else {
                println!("{}", made["session_id"].as_str().unwrap_or_default());
                lost(&made["source"]["loss"]);
            }
            return Ok(());
        }
        Session::Rewind {
            target,
            at_seq,
            undo,
            mode,
            yes,
            json,
        } => return rewind(home, target, at_seq, undo, mode, yes, json).await,
        Session::Purge {
            session_id,
            shared,
            step,
        } => {
            let params = json!({ "target": session_id, "shared": shared });
            return purge::run(home, "agent.purge", params, &session_id, step).await;
        }
        Session::Takeover { target, json } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "target": target });
            let held = (call(home, "agent.takeover", params, None).await).map_err(fail)?;
            if json {
                println!("{held}");
                return Ok(());
            }
            println!("taken over  {}", held_line(&held));
            return Ok(());
        }
        Session::HandBack { target, json } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "target": target });
            let held = (call(home, "agent.holder", params, None).await).map_err(fail)?;
            if held["held"] != true {
                return Err((1, "nobody has taken this Task over".into()));
            }
            let params = json!({ "target": held["work_item_id"], "held_ref": held["held_ref"] });
            let params = match remote::chosen() {
                // A device names Sessions only.
                Some(_) => json!({ "target": held["session_id"], "held_ref": held["held_ref"] }),
                None => params,
            };
            let done = (call(home, "agent.hand_back", params, None).await).map_err(fail)?;
            if json {
                println!("{done}");
                return Ok(());
            }
            println!("handed back  {}", held_line(&done));
            return Ok(());
        }
        Session::Status { target, json } => {
            let params = json!({ "target": target });
            let found = (call(home, "agent.get", params, None).await).map_err(fail)?;
            if json {
                println!("{found}");
                return Ok(());
            }
            let text = |v: &serde_json::Value| line(v.as_str().unwrap_or_default());
            println!("{}  {}", text(&found["session_id"]), text(&found["status"]));
            println!("{}", next_line(&found["next"]));
            if found["takeover"].is_object() {
                println!(
                    "you took its Task over at {}; `sei session hand-back` gives it back",
                    text(&found["takeover"]["held_at"])
                );
            }
            if let Some(tokens) = found["context"]["tokens"].as_i64() {
                match (
                    found["context"]["window"].as_i64(),
                    found["context"]["ratio"].as_f64(),
                ) {
                    (Some(window), Some(ratio)) => {
                        println!(
                            "context {tokens} of {window} tokens ({:.0}%)",
                            ratio * 100.0
                        );
                    }
                    _ => println!("context {tokens} tokens; the window's size is unknown"),
                }
            }
            let turn = &found["turn"];
            if turn.is_object() {
                println!(
                    "turn {}, since {}",
                    text(&turn["turn"]),
                    text(&turn["started_at"])
                );
                for tool in turn["tools"].as_array().into_iter().flatten() {
                    println!(
                        "running  {}, since {}",
                        text(&tool["what"]),
                        text(&tool["since"])
                    );
                }
                if turn["last"].is_string() {
                    println!(
                        "last seen {}  {}",
                        text(&turn["last_at"]),
                        text(&turn["last"])
                    );
                }
            }
            for item in found["inputs"].as_array().into_iter().flatten() {
                println!("{}", queue_line(item));
            }
            for done in found["operations"].as_array().into_iter().flatten() {
                println!("{}", operation_line(done));
            }
            return Ok(());
        }
        Session::Queue { action } => match action {
            Queue::List {
                target,
                item,
                wait,
                json,
            } => {
                let params = json!({ "target": target, "queue_item_id": item, "wait": wait });
                let found = (call(home, "agent.queue_list", params, None).await).map_err(fail)?;
                let one = std::slice::from_ref(&found);
                let items = found["items"].as_array().map_or(one, Vec::as_slice);
                if json {
                    println!("{found}");
                } else {
                    items
                        .iter()
                        .for_each(|item| println!("{}", queue_line(item)));
                }
                return match wait {
                    true => waited(&found),
                    false => Ok(()),
                };
            }
            Queue::Recall { item } => {
                let params = json!({ "queue_item_id": item });
                let entry = (call(home, "agent.queue_recall", params, None).await).map_err(fail)?;
                if entry["status"] != "recalled" {
                    return Err((1, format!("already sent: {}", queue_line(&entry))));
                }
                println!("{}", entry["content"].as_str().unwrap_or_default());
                return Ok(());
            }
            Queue::Move { item, before } => (
                "agent.queue_move",
                json!({ "queue_item_id": item, "before": before }),
                None,
            ),
            Queue::Jump { item } => (
                "agent.queue_move",
                json!({ "queue_item_id": item, "first": true }),
                None,
            ),
            Queue::Steer { item, turn } => (
                "agent.steer",
                json!({ "queue_item_id": item, "turn": turn }),
                None,
            ),
            Queue::Send { item } => ("agent.queue_send", json!({ "queue_item_id": item }), None),
            Queue::Resume {
                target,
                reviewed,
                discard,
            } => (
                "agent.queue_resume",
                json!({ "target": target, "reviewed": reviewed, "discard": discard,
                    "interactive": attended() }),
                None,
            ),
        },
    };
    send(home, method, params, key).await.map_err(fail)
}

/// Tools whose effect nobody knows at the point a conversation goes on from.
fn open_tools(cut: &serde_json::Value) {
    for tool in cut["open_tools"].as_array().into_iter().flatten() {
        eprintln!(
            "had started without a result, and may have taken effect: {}",
            line(tool.as_str().unwrap_or_default())
        );
    }
}

/// What a copy between two CLIs left out or changed, by kind and count.
fn lost(loss: &serde_json::Value) {
    for (key, what) in [("dropped", "left out"), ("transformed", "changed")] {
        let counts = loss[key].as_object().into_iter().flatten();
        let counts: Vec<String> = counts
            .map(|(kind, n)| format!("{n} {}", kind.replace('_', " ")))
            .collect();
        if !counts.is_empty() {
            eprintln!("{what}: {}", counts.join(", "));
        }
    }
}

fn operation_line(done: &serde_json::Value) -> String {
    let op = &done["operation"];
    let what = match op["action"].as_str() {
        Some("import") => {
            let from = op["source"]["harness"].as_str().unwrap_or_default();
            format!("imported from {from}")
        }
        Some("fork") => {
            let into = session_of(op["to"]["agent_id"].as_str().unwrap_or_default());
            format!("forked at {} into {into}", op["at_seq"])
        }
        Some("rewind") if op["undoes"].is_string() => format!("rewind undone, to {}", op["at_seq"]),
        Some("rewind") => format!("rewound to {}", op["at_seq"]),
        _ => "code restored".into(),
    };
    let text = |key: &str| line(done[key].as_str().unwrap_or_default());
    format!("{}  {}  {}", text("occurred_at"), text("id"), line(&what))
}

async fn rewind(
    home: &Path,
    target: String,
    at_seq: Option<i64>,
    undo: bool,
    mode: String,
    yes: bool,
    json: bool,
) -> Result<(), (u8, String)> {
    let look = json!({ "target": target, "at_seq": at_seq, "undo": undo, "preview": true });
    let cut = (call(home, "agent.rewind", look, None).await).map_err(fail)?;
    if let Some(why) = cut["fork_only"].as_str() {
        return Err((
            1,
            format!("{why}; use `sei session fork --at-seq {}`", cut["at_seq"]),
        ));
    }
    let left: Vec<_> = cut["messages"].as_array().into_iter().flatten().collect();
    if mode != "code" {
        for message in &left {
            let text: String = (message["text"].as_str().unwrap_or_default().chars())
                .take(60)
                .collect();
            eprintln!(
                "leaves the conversation: {}  {}",
                message["seq"],
                line(&text)
            );
            let files = message["attachments"].as_array().into_iter().flatten();
            for (n, file) in files.enumerate() {
                eprintln!(
                    "  its file {} can go with another message: --attach '{}#{n}'",
                    line(file["name"].as_str().unwrap_or_default()),
                    message["event_id"].as_str().unwrap_or_default()
                );
            }
        }
        eprintln!(
            "{} messages and {} tool calls leave; what the tools did outside stays done. \
             The next input starts a new native session from what is kept.",
            left.len(),
            cut["tool_calls"]
        );
        open_tools(&cut);
    }
    if mode != "chat" {
        match cut["checkpoint_id"].as_str() {
            Some(id) => eprintln!("the code goes back to checkpoint {id}"),
            None => eprintln!("no snapshot holds the code exactly as it was at that point"),
        }
    }
    if !yes {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return Err((2, "nothing was changed; pass --yes to do this".into()));
        }
        eprint!("Go back to {}? [y/N] ", cut["at_seq"]);
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if !answer.trim().eq_ignore_ascii_case("y") {
            eprintln!("Nothing was changed.");
            return Ok(());
        }
    }
    let params = json!({ "target": cut["session_id"], "at_seq": at_seq, "undo": undo, "mode": mode,
        "path_version": cut["path_version"], "last_seq": cut["last_seq"] });
    let done = (call(home, "agent.rewind", params, Some(new_key())).await).map_err(fail)?;
    if json {
        println!("{done}");
        return Ok(());
    }
    for dir in done["code"]["dirs"].as_array().into_iter().flatten() {
        eprintln!(
            "the directory changed outside Sei, so the code was put into {} instead",
            dir.as_str().unwrap_or_default()
        );
    }
    if let Some(id) = done["code"]["protection_checkpoint_id"].as_str() {
        eprintln!("the code as it was before is checkpoint {id}");
    }
    if mode != "code"
        && let Some(first) = left.first()
    {
        println!("{}", first["text"].as_str().unwrap_or_default());
    }
    Ok(())
}

/// One model's use. Sums leave out the turns nobody reported, so the line says how many.
fn usage_line(used: &serde_json::Value, by: &str) -> String {
    let n = |key: &str| used[key].as_i64().unwrap_or_default();
    let turns = n("turns");
    let text = |key: &str| line(used[key].as_str().unwrap_or_default());
    let of = match used["group"].as_str() {
        None => format!("{}  {}", text("provider"), text("model")),
        Some("") if used["part"].is_string() => "several projects, or none".to_owned(),
        Some("") => format!("no {}", if by == "task" { "Task" } else { "Goal" }),
        Some(of) if used["title"].is_null() => line(of),
        Some(of) => format!("{}  {}", line(of), text("title")),
    };
    let part = used["part"]
        .as_str()
        .map(|part| format!("  {}", line(part)));
    let mut line = format!("{of}{}  turns {turns}", part.unwrap_or_default());
    if n("without_tokens") == turns {
        line.push_str("  tokens unknown");
    } else {
        let (input, cached) = (n("input_tokens"), n("cached_tokens"));
        line.push_str(&format!("  in {input}"));
        if input > 0 {
            let share = cached as f64 * 100.0 / input as f64;
            line.push_str(&format!(" ({share:.0}% cached)"));
        }
        line.push_str(&format!("  out {}", n("output_tokens")));
        if n("without_tokens") > 0 {
            line.push_str(&format!("  tokens unknown for {}", n("without_tokens")));
        }
    }
    match used["cost_microusd"].as_i64() {
        Some(cost) => {
            line.push_str(&format!("  about ${:.4}", cost as f64 / 1e6));
            if n("without_cost") > 0 {
                line.push_str(&format!(", unknown for {}", n("without_cost")));
            }
        }
        None => line.push_str("  cost unknown"),
    }
    if let Some(speed) = used["output_tokens_per_second"].as_f64() {
        line.push_str(&format!("  {speed:.1} tokens/s"));
    }
    line
}

/// What can help after the model failed. Sei sends nothing again by itself.
fn remedy(cause: &str, vendor: &str) -> String {
    match cause {
        "context_full" => format!(
            "The conversation no longer fits the model. `sei resume --rebuild` goes on in a new \
             native session of {vendor} that starts from the end of the stored history"
        ),
        "output_cut" => "The answer hit the model's output limit, so it is incomplete; what \
             arrived is kept. The native session is kept: ask it to go on"
            .into(),
        "rate_limited" => {
            "The native session is kept: try again later, or go on with another harness \
             with `sei session switch`"
                .into()
        }
        "quota_used_up" => {
            "The native session is kept: go on once there is quota again, or with another \
             harness with `sei session switch`"
                .into()
        }
        "not_signed_in" => format!("The native session is kept: sign in to {vendor}, then resume"),
        "timed_out" => {
            "The native session is kept, and nothing was sent again. After two such turns in a \
             row only somebody at a terminal can go on with this Session"
                .into()
        }
        "too_long" => {
            "The native session is kept: check what the turn did, then resume. `turn_limits` in \
             config.toml sets how much one turn may take"
                .into()
        }
        "service_down" => "The native session is kept: check what the turn did, then resume".into(),
        _ => String::new(),
    }
}

fn held_line(held: &serde_json::Value) -> String {
    let text = |key: &str| line(held[key].as_str().unwrap_or_default());
    format!("{}  {}", text("work_item_id"), text("title"))
}

fn next_line(choice: &serde_json::Value) -> String {
    let harness = line(choice["provider"].as_str().unwrap_or_default());
    let named = |name: &str| {
        let named = choice[name].as_str();
        named.map_or(String::new(), |named| format!(", {}", line(named)))
    };
    let effort = match choice["effort"].is_string() {
        true => " effort",
        false => "",
    };
    format!(
        "next inputs run on {harness}{}{}{effort}",
        named("model"),
        named("effort")
    )
}

/// Whether the harness acknowledged an input and how its turn ended are separate facts.
fn queue_line(item: &serde_json::Value) -> String {
    let text = |key: &str| item[key].as_str().unwrap_or_default();
    // What is known about guidance, and no more: accepted is not read, read is not followed.
    if text("urgency") == "steer" {
        let state = match (text("status"), item["steer"].as_str()) {
            ("pending", _) => "waits for the running turn",
            ("paused", _) => "a draft: its turn is over, and it was not sent",
            ("recalled", _) => "recalled",
            (_, Some("read")) => "in the running turn's input",
            (_, Some("handed_over")) => "handed over, not confirmed as read",
            (_, Some("not_taken")) => "not taken, not sent again",
            (_, Some(_)) => "receipt unknown, not sent again",
            (_, None) => "being handed over",
        };
        let about = match item["next"].as_str() {
            Some(next) => format!("then: {next}"),
            None if item["steer"] == "read" => "nothing seen after it yet".into(),
            None if text("content").is_empty() => text("reason").into(),
            None => text("content").chars().take(60).collect(),
        };
        return format!(
            "{}  steer: {state}  {}",
            text("queue_item_id"),
            line(&about)
        );
    }
    let state = match (text("status"), item["outcome"].as_str()) {
        _ if item["needs_review"] == true => "needs review".to_owned(),
        ("dispatched", None) => "running".to_owned(),
        ("dispatched", Some(outcome)) => outcome.to_owned(),
        (status, _) => status.to_owned(),
    };
    let received = match (text("status"), item["confirmed"] == true) {
        ("dispatched", true) => "received",
        ("dispatched", false) => "receipt unknown",
        _ => "not sent",
    };
    let content: String = text("content").chars().take(60).collect();
    let about = if content.is_empty() {
        text("reason")
    } else {
        &content
    };
    format!(
        "{}  {state:<12}  {received:<15}  {}",
        text("queue_item_id"),
        about.replace('\n', " ")
    )
}

/// Text from a harness, on one line and without terminal control characters.
fn line(text: &str) -> String {
    text.replace(char::is_control, " ")
}

fn waited(item: &serde_json::Value) -> Result<(), (u8, String)> {
    if item["outcome"] == "succeeded" || item["steer"] == "read" {
        return Ok(());
    }
    let next = if item["needs_review"] == true {
        "; check what it did, then `sei session queue resume` with --reviewed"
    } else if item["urgency"] == "steer"
        && (item["status"] == "paused" || item["steer"] == "not_taken")
    {
        "; `sei session queue send` sends it as a message of its own"
    } else if item["status"] == "paused" {
        "; `sei session queue resume` lets it go on"
    } else {
        ""
    };
    Err((1, format!("{}{next}", queue_line(item))))
}

async fn stop_session(
    home: &Path,
    session_id: &str,
    turn: Option<String>,
) -> Result<(), (u8, String)> {
    let mut connection = open(home).await.map_err(fail)?;
    let result = connection
        .call(
            "session.stop",
            json!({ "session_id": session_id, "expected_turn_id": turn }),
        )
        .await
        .map_err(fail)?;
    println!("{result}");
    Ok(())
}

/// Exit code of a delegated turn: 0 completed, 3 blocked on an approval, 130 cancelled, 1 else.
async fn exec(home: &Path, method: &str, params: serde_json::Value) -> Result<(), (u8, String)> {
    let mut connection = open(home).await.map_err(fail)?;
    if params["background"] == true {
        // Acceptance only; the turn keeps the daemon up and runs on after this exits.
        let accepted = connection
            .call_keyed(method, params, Some(new_key()))
            .await
            .map_err(fail)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&accepted).unwrap_or_default()
        );
        return Ok(());
    }
    // Live text goes to stderr as it streams; stdout carries only the final JSON.
    let call = async |connection: &mut local::Connection| {
        connection
            .call_streaming(method, params, Some(new_key()), |topic, data| {
                if topic == "agent.delta"
                    && let Some(text) = data["text"].as_str()
                {
                    use std::io::Write;
                    let mut err = std::io::stderr().lock();
                    let _ = err.write_all(text.as_bytes());
                    let _ = err.flush();
                }
            })
            .await
    };
    foreground(connection, call, |result| {
        println!(
            "{}",
            serde_json::to_string_pretty(result).unwrap_or_default()
        );
    })
    .await
}

/// Run a foreground turn to its end or until this command is interrupted, which cancels it.
/// Then let go of the connection, see a daemon this command started exit, and print the
/// result. Failing to clean up never reads as success, and never hides how the turn ended.
async fn foreground(
    mut connection: local::Connection,
    call: impl AsyncFnOnce(&mut local::Connection) -> Result<serde_json::Value, LinkError>,
    print: impl FnOnce(&serde_json::Value),
) -> Result<(), (u8, String)> {
    let ci = std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "false" && v != "0");
    if ci && connection.launched.is_none() {
        return Err((
            1,
            "not isolated: CI is set, but another client's daemon already serves this Space. \
             Nothing was sent. Give each job its own empty directory with --home or SEI_HOME"
                .into(),
        ));
    }
    // A daemon that paired devices need stays up by design, so there is no exit to wait for. A CI
    // job still has to see it gone.
    if !ci && connection.launched.is_some() {
        let status = connection.call("daemon.status", json!({})).await;
        if status.map_err(fail)?["remote"] == true {
            connection.launched = None;
        }
    }
    let interrupted = async {
        let Ok(mut term) = sei_os::signal::Terminate::new() else {
            return std::future::pending().await;
        };
        tokio::select! { Ok(()) = tokio::signal::ctrl_c() => {}, () = term.recv() => {} }
    };
    let mut result = tokio::select! {
        result = call(&mut connection) => result.map_err(fail),
        () = interrupted => Err((130, "the turn was cancelled".into())),
    };
    if let Ok(result) = &mut result
        && (result["run"]["wakes_at"].is_string() || result["run"]["gate_id"].is_string())
    {
        // Nobody comes back to a CI job, for the time or for the answer it waits for.
        if ci {
            let stop = json!({ "session_id": result["session"]["session_id"] });
            let stopped = connection.call("session.stop", stop).await.map_err(fail)?;
            result["run"] = stopped["run"].clone();
        } else if result["run"]["wakes_at"].is_string() {
            // The daemon stays for it.
            connection.launched = None;
        }
    }
    let launched = connection.launched.take();
    // Closing the connection cancels a turn that is still running, and lets the daemon exit.
    drop(connection);
    let cleaned = match launched {
        Some(daemon) => confirm_exit(daemon).await,
        None => Ok(()),
    };
    let outcome = result.and_then(|result| {
        print(&result);
        for work in result["outcome"]["pending"]
            .as_array()
            .into_iter()
            .flatten()
        {
            eprintln!(
                "not finished, still running: {}",
                work["what"].as_str().unwrap_or("background work")
            );
        }
        outcome_exit(&result)
    });
    match (outcome, cleaned) {
        (outcome, Ok(())) => outcome,
        (Ok(()), Err(cleanup)) => Err(cleanup),
        (Err((code, turn)), Err((_, cleanup))) => Err((code, format!("{turn}\n{cleanup}"))),
    }
}

/// Wait for a daemon this command cold-started to exit, with its Workers and their harnesses.
/// Only looks: another client may be using that daemon by now, so it is never forced to stop.
async fn confirm_exit(mut daemon: Child) -> Result<(), (u8, String)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match daemon.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => {
                return Err((
                    1,
                    "the daemon this command started stopped, but could not confirm that every \
                     process it was responsible for has exited"
                        .into(),
                ));
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            _ => {
                return Err((
                    1,
                    "could not confirm that the daemon this command started has exited; another \
                     client may be using it"
                        .into(),
                ));
            }
        }
    }
}

type Ambient = std::collections::HashMap<String, String>;

/// The launching environment, less the base variables: from stdin when the CLI started the
/// daemon, else this process's own (a daemon run by hand keeps it in its environment too).
fn launch_env(from_stdin: bool) -> std::io::Result<Ambient> {
    use std::io::Read;
    if !from_stdin {
        return Ok(std::env::vars()
            .filter(|(k, _)| !sei_worker::process::is_base(k))
            .collect());
    }
    let mut text = String::new();
    std::io::stdin()
        .take(4 * 1024 * 1024)
        .read_to_string(&mut text)?;
    serde_json::from_str(&text).map_err(std::io::Error::other)
}

fn fail(e: LinkError) -> (u8, String) {
    (e.exit_code(), e.to_string())
}

/// `--home`, then `SEI_HOME`, then `~/.sei`. An explicit choice never falls back.
fn space_home(flag: Option<PathBuf>) -> Option<PathBuf> {
    flag.or_else(|| std::env::var_os("SEI_HOME").map(PathBuf::from))
        .or_else(|| std::env::home_dir().map(|home| home.join(".sei")))
}

/// Start the daemon in the background, detached from this terminal. It starts with only the
/// base environment and telemetry opt-outs. The rest goes over stdin into memory for the
/// variables an Owner approves per project, so children cannot inherit credentials.
fn launch(home: &Path) -> Result<Child, LinkError> {
    launch_with(home, &[""; 0])
}

/// With the version that this Space uses, which may be another one than this.
fn launch_with(home: &Path, args: &[impl AsRef<std::ffi::OsStr>]) -> Result<Child, LinkError> {
    let other = sei_control::programs::start(home).map_err(LinkError::Refused)?;
    launch_as(other, home, args, &launch_env(false)?)
}

fn launch_as(
    other: Option<PathBuf>,
    home: &Path,
    args: &[impl AsRef<std::ffi::OsStr>],
    ambient: &Ambient,
) -> Result<Child, LinkError> {
    use std::io::Write;
    // The daemon has no terminal to explain a bad configuration or a newer Space on.
    sei_control::Config::read(home)?;
    if other.is_none() {
        sei_control::daemon::check_database(home).map_err(LinkError::Refused)?;
    }
    let mut command = Command::new(match other {
        Some(other) => other,
        None => std::env::current_exe()?,
    });
    command
        .arg("--home")
        .arg(home)
        .args(["daemon", "run", "--env-stdin", "--host", "local"])
        .args(args)
        .env_clear()
        .envs(sei_worker::process::harness_env())
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    // A run's temporary directory goes with the run, and so does what uses it.
    if std::env::var_os("SEI_CLI_RUN").is_some() {
        command.env_remove("TMPDIR");
    }
    let mut child = spawn_apart(&mut command)?;
    let mut stdin = child.stdin.take().expect("piped");
    stdin.write_all(&serde_json::to_vec(ambient).map_err(std::io::Error::from)?)?;
    Ok(child)
}

#[cfg(unix)]
fn spawn_apart(command: &mut Command) -> std::io::Result<Child> {
    command.spawn()
}

/// Without the console of this command, whose window could be closed, and outside of what may end with whoever
/// started this command, such as an SSH session. Where the last is not allowed, it ends with that.
#[cfg(windows)]
fn spawn_apart(command: &mut Command) -> std::io::Result<Child> {
    use std::os::windows::process::CommandExt;
    // It has a console that nobody sees. With none at all, each program it starts would open one.
    const NO_WINDOW: u32 = 0x0800_0000;
    const NEW_GROUP: u32 = 0x0000_0200;
    const OUT_OF_THE_JOB: u32 = 0x0100_0000;
    keep_streams_from_children();
    match command
        .creation_flags(NO_WINDOW | NEW_GROUP | OUT_OF_THE_JOB)
        .spawn()
    {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            command.creation_flags(NO_WINDOW | NEW_GROUP).spawn()
        }
        started => started,
    }
}

/// A program started here gets every handle that may be inherited. If that were the pipe this
/// command writes to, whoever reads it would wait until the daemon ends.
#[cfg(windows)]
fn keep_streams_from_children() {
    use filedescriptor::{FileDescriptor, StdioDescriptor};
    use std::{io, os::windows::io::AsRawHandle};
    // Both may be one handle, which is closed once.
    let one = io::stdout().as_raw_handle() == io::stderr().as_raw_handle();
    let out = FileDescriptor::redirect_stdio(&io::stdout(), StdioDescriptor::Stdout);
    let err = FileDescriptor::redirect_stdio(&io::stderr(), StdioDescriptor::Stderr);
    if one {
        std::mem::forget(err);
    }
    drop(out);
}

async fn start(
    home: &Path,
    offline: bool,
    revoke: &[sei_types::id::DeviceId],
) -> Result<(), LinkError> {
    // It is offline, and lets in none of those, from its first moment and not from when it is told so.
    let mut args: Vec<_> = offline
        .then(|| "--offline".to_owned())
        .into_iter()
        .collect();
    args.extend(
        revoke
            .iter()
            .flat_map(|id| ["--revoke".to_owned(), id.to_string()]),
    );
    // Once for the whole process.
    let start: &'static local::Launcher =
        Box::leak(Box::new(move |home: &Path| launch_with(home, &args)));
    let mut connection = local::connect(home, false, Some(start))
        .await?
        .expect("started");
    telemetry::tell(&mut connection).await;
    let generation = connection.generation().to_owned();
    connection
        .call(
            "daemon.start",
            json!({ "generation": generation, "offline": offline }),
        )
        .await?;
    println!("Sei daemon running (launch {generation}).");
    // It may have run already. One that fails does not keep the others in.
    let (mut failed, mut why) = (Vec::new(), None);
    for id in revoke {
        let params = json!({ "device_id": id });
        match connection.call("device.revoke", params).await {
            Ok(_) => println!("Revoked {id}."),
            Err(e) => {
                failed.push(format!("{id} was not revoked: {e}"));
                why.get_or_insert(e);
            }
        }
    }
    match why {
        None => Ok(()),
        Some(LinkError::Refused(e)) => Err(LinkError::Refused(SeiError {
            message: failed.join("\n"),
            ..e
        })),
        Some(_) => Err(LinkError::Unreachable(failed.join("\n"))),
    }
}

/// Return once the Space has no service any more. Another version may take over meanwhile.
async fn stay(home: &Path) -> Result<(), LinkError> {
    let mut gone = 0;
    while gone < 3 {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        match local::connect(home, false, None).await {
            Ok(None) | Err(LinkError::Unreachable(_)) => gone += 1,
            // Also one that no longer talks to this version.
            Ok(Some(_)) | Err(_) => gone = 0,
        }
    }
    println!("Sei daemon is not running any more.");
    Ok(())
}

async fn stop(home: &Path) -> Result<(), LinkError> {
    let Some(mut connection) = local::connect_to_end(home, false).await? else {
        println!("Sei daemon is not running.");
        return Ok(());
    };
    let generation = connection.generation().to_owned();
    connection
        .call("daemon.stop", json!({ "generation": generation }))
        .await?;
    println!("Sei daemon stopping (launch {generation}).");
    Ok(())
}

async fn upgrade(
    home: &Path,
    wait: u64,
    by_itself: bool,
    ambient: Ambient,
) -> Result<(), (u8, String)> {
    let version = env!("CARGO_PKG_VERSION");
    // Whatever cannot work must show while the old version still serves.
    if home.exists() {
        sei_control::daemon::check_upgrade(home).map_err(|e| {
            let why = format!("this Space cannot be upgraded, and nothing was changed: {e}");
            (e.exit_code(), why)
        })?;
    }
    let wait = std::time::Duration::from_secs(wait);
    // Once for the whole process.
    let ambient: &'static Ambient = Box::leak(Box::new(ambient));
    let successor = |home: &Path, generation: &str, old: &Value| {
        let mut args = vec!["--replaces", generation];
        args.extend((old["offline"] == true).then_some("--offline"));
        sei_control::programs::hand_over(home, generation).map_err(LinkError::Refused)?;
        launch_as(None, home, &args, ambient)
    };
    let start = renew::starts(ambient, &[]);
    let replaced =
        (local::replace(home, start, successor, wait, by_itself).await).map_err(|e| match e {
            LinkError::Refused(_) => fail(e),
            e => {
                let (code, why) = fail(e);
                (
                    code,
                    format!("{why}; if the old version still runs, it goes on as before"),
                )
            }
        })?;
    let Some((old, mut new)) = replaced else {
        if home.exists() {
            let chosen = sei_control::programs::choose(home);
            chosen.map_err(|e| fail(LinkError::Refused(e)))?;
        }
        println!("Sei daemon is not running; the next command starts version {version}.");
        return Ok(());
    };
    let generation = new.generation().to_owned();
    if old["resident"] == true {
        let same = json!({ "generation": generation });
        new.call("daemon.start", same).await.map_err(fail)?;
    }
    println!("Sei daemon now runs version {version} (launch {generation}).");
    Ok(())
}

async fn status(home: &Path) -> Result<(), LinkError> {
    let Some(mut connection): Option<Connection> = local::connect(home, false, None).await? else {
        println!("Sei daemon is not running.");
        return Ok(());
    };
    let status = connection.call("daemon.status", json!({})).await?;
    println!("Sei daemon running: {status}");
    for problem in status["storage"].as_array().into_iter().flatten() {
        println!("! {}", line(problem["text"].as_str().unwrap_or_default()));
    }
    Ok(())
}

async fn protocols(home: &Path, action: Option<Protocols>, json: bool) -> Result<(), (u8, String)> {
    let (method, named) = match action {
        None => ("protocol.list", None),
        Some(Protocols::Use { protocol }) => ("protocol.use", Some(protocol)),
        Some(Protocols::Stop { protocol }) => ("protocol.stop", Some(protocol)),
        Some(Protocols::Withdraw { protocol }) => ("protocol.withdraw", Some(protocol)),
        Some(Protocols::Restore { protocol }) => ("protocol.restore", Some(protocol)),
    };
    let (protocol, version) = match &named {
        Some(named) => named
            .split_once('@')
            .ok_or_else(|| (2, "name a version, such as ag-ui@1.0".to_owned()))?,
        None => ("", ""),
    };
    let params = json!({ "protocol": protocol, "version": version });
    let now = (call(home, method, params, None).await).map_err(fail)?;
    if json {
        println!("{now}");
        return Ok(());
    }
    for one in now["protocols"].as_array().into_iter().flatten() {
        let text = |key: &str| line(one[key].as_str().unwrap_or_default());
        let usual = if one["default"] == true {
            "  default"
        } else {
            ""
        };
        let used = match one["in_use"].as_u64() {
            Some(n @ 1..) => format!("  in use: {n}"),
            _ => String::new(),
        };
        let why = one["why"].as_str().map(|why| format!("  {}", line(why)));
        println!(
            "{}@{}  {}{usual}{used}{}",
            text("protocol"),
            text("version"),
            text("state"),
            why.unwrap_or_default()
        );
    }
    if now["in_use"].as_u64().is_some_and(|n| n > 0) {
        println!("Something still uses it. It is gone once that has ended.");
    }
    let cut: Vec<_> = (now["cut_off"].as_array().into_iter().flatten())
        .map(|label| line(label.as_str().unwrap_or_default()))
        .collect();
    if !cut.is_empty() {
        println!(
            "These devices have no way left that applications can use: {}. On this machine, all \
             commands of `sei` still work.",
            cut.join(", ")
        );
    }
    Ok(())
}

async fn database(home: &Path, action: Db) -> Result<(), (u8, String)> {
    let json = match action {
        Db::Backup { path } => {
            let path = std::path::absolute(&path).map_err(|e| (2, e.to_string()))?;
            let made = call(home, "daemon.db_backup", json!({ "path": path }), None).await;
            made.map_err(fail)?;
            println!("{}", path.display());
            return Ok(());
        }
        Db::Verify { json } => json,
    };
    let found = (call(home, "daemon.db_verify", json!({}), None).await).map_err(fail)?;
    let damaged = found["damaged"].as_array().map_or(0, Vec::len);
    let whole = |sound: bool| if sound { "whole" } else { "DAMAGED" };
    let sound = found["sound"] == true;
    let backup = &found["backup"];
    if json {
        println!("{found}");
    } else {
        println!("database: {}", whole(sound));
        println!(
            "stored files: {} of {} checked, {damaged} missing or damaged",
            found["looked_at"], found["files"]
        );
        for file in found["damaged"].as_array().into_iter().flatten() {
            println!("  {}", line(file.as_str().unwrap_or_default()));
        }
        match backup["seconds_old"].as_u64() {
            Some(age) => println!(
                "newest automatic backup: {}, holds the state of {} minutes ago",
                whole(backup["sound"] == true),
                age / 60
            ),
            None => println!("newest automatic backup: none yet"),
        }
    }
    match sound && damaged == 0 && backup["sound"] != false {
        true => Ok(()),
        false => Err((1, "something that is stored is damaged; keep a copy of the Space's directory before you do anything else".into())),
    }
}

/// Each harness is reported by itself, and one that fails does not stop the next.
async fn provider(home: &Path, action: Provider) -> Result<(), (u8, String)> {
    let mut connection = open(home).await.map_err(fail)?;
    let (method, names) = match action {
        Provider::List { check_updates } => {
            let method = match check_updates {
                true => "provider.check_updates",
                false => "provider.list",
            };
            let listed = connection.call(method, json!({})).await.map_err(fail)?;
            println!("{listed:#}");
            return Ok(());
        }
        Provider::Install { names, top3 } if names.is_empty() == top3 => (
            "provider.install",
            match top3 {
                true => ["claude", "codex", "pi"].map(String::from).into(),
                false => names,
            },
        ),
        Provider::Install { .. } => {
            return Err((2, "name what to install, or pass --top3".into()));
        }
        Provider::Update { name } => ("provider.update", vec![name]),
        Provider::Manage { name, stop } => {
            let params = json!({ "name": name, "stop": stop });
            let kept = connection.call("provider.manage", params).await;
            println!("{:#}", kept.map_err(fail)?);
            return Ok(());
        }
        Provider::Check {
            name,
            project,
            next,
            json,
        } => {
            let params = json!({ "harness": name, "project_id": project, "next": next });
            let tried = connection
                .call("provider.check", params)
                .await
                .map_err(fail)?;
            if json {
                println!("{tried:#}");
            } else {
                let mut how = "";
                for found in tried["found"].as_array().into_iter().flatten() {
                    let now = found["how"].as_str().unwrap_or_default();
                    if now != how {
                        how = now;
                        println!("{how}:");
                    }
                    let what = found["what"].as_str().unwrap_or_default();
                    match found["missing"].as_str() {
                        None => println!("yes  {what}"),
                        Some(why) => println!("no   {what}: {}", line(why)),
                    }
                }
                if tried["signed_in"] == false {
                    println!(
                        "Nobody is signed in to {name}, or the login has expired. Sign in with \
                         {name} itself before you give it work, unless a key pays that you pass \
                         with --pass-env or keep in config.toml"
                    );
                }
            }
            return match tried["ready"] == true {
                true => Ok(()),
                false => Err((
                    1,
                    format!("{name} gets no work where it says \"no\", as it is now"),
                )),
            };
        }
    };
    let mut worst = 0;
    for name in names {
        match connection.call(method, json!({ "name": name })).await {
            Ok(done) => println!("{done:#}"),
            Err(e) => {
                let (code, why) = fail(e);
                eprintln!("{name}: {why}");
                worst = worst.max(code);
            }
        }
    }
    match worst {
        0 => Ok(()),
        code => Err((code, "not every harness is ready".into())),
    }
}

/// What no agent may do for itself.
fn by_a_person() -> Result<(), LinkError> {
    if !by_agent() {
        return Ok(());
    }
    Err(LinkError::Refused(SeiError {
        code: ErrorCode::ScopeForbidden,
        message: "an agent cannot do this; run the command yourself".into(),
        retryable: false,
        details: None,
    }))
}

/// The parameters to show a project's list, or to replace it.
fn allowing(project_id: &str, allow: &[String], clear: bool) -> Result<Value, LinkError> {
    let mut params = json!({ "project_id": project_id });
    if clear || !allow.is_empty() {
        by_a_person()?;
        params["allow"] = json!(allow);
    }
    Ok(params)
}

async fn outbound(home: &Path, action: Outbound) -> Result<(), LinkError> {
    match action {
        Outbound::List => send(home, "outbound.list", json!({}), None).await,
        Outbound::Settle {
            operation_id,
            arrived,
            ..
        } => {
            by_a_person()?;
            let params = json!({ "operation_id": operation_id, "arrived": arrived });
            send(home, "outbound.settle", params, None).await
        }
    }
}

async fn project(home: &Path, action: Project) -> Result<(), LinkError> {
    let (method, params, key) = match action {
        Project::List { json } => {
            let all = call(home, "project.list", json!({}), None).await?;
            if json {
                println!("{all}");
                return Ok(());
            }
            for project in all.as_array().into_iter().flatten() {
                let text = |key: &str| line(project[key].as_str().unwrap_or_default());
                let state = match (
                    project["archived_at"].is_string(),
                    project["paused_at"].is_string(),
                ) {
                    (true, _) => "  archived",
                    (_, true) => "  paused",
                    _ => "",
                };
                println!(
                    "{}  {}  {}{state}",
                    text("project_id"),
                    text("name"),
                    text("path")
                );
            }
            return Ok(());
        }
        Project::Add { path, .. } => {
            let path =
                std::path::absolute(&path).map_err(|e| LinkError::Unreachable(e.to_string()))?;
            // One key per invocation, so the retry below cannot register twice.
            let key = new_key();
            ("project.register", json!({ "path": path }), Some(key))
        }
        Project::Inspect { project_id } => {
            ("project.inspect", json!({ "project_id": project_id }), None)
        }
        Project::Files(_) => unreachable!("it has an answer of its own"),
        Project::Pause { project_id } => return estop::pause(home, &project_id).await,
        Project::Resume { project_id } => return estop::resume(home, &project_id).await,
        Project::Settings {
            project_id,
            name,
            harness,
            model,
            effort,
            any_harness,
            after_limit,
            quiet,
            follow_pulls,
            add_repo,
            drop_repo,
            instructions,
            no_instructions,
        } => {
            let on_off = after_limit.or(quiet).or(follow_pulls).is_some();
            let repositories = add_repo.is_some() || drop_repo.is_some();
            let says = no_instructions || instructions.is_some();
            if any_harness || name.is_some() || harness.is_some() || on_off || repositories || says
            {
                by_a_person()?;
            }
            let add_repo = add_repo.map(std::path::absolute).transpose();
            let add_repo = add_repo.map_err(|e| LinkError::Unreachable(e.to_string()))?;
            let instructions = instructions.map(std::fs::read_to_string).transpose();
            let instructions = instructions.map_err(|e| LinkError::Unreachable(e.to_string()))?;
            let params = json!({ "project_id": project_id, "title": name, "harness": harness,
                "model": model, "effort": effort, "any_harness": any_harness,
                "goes_on_after_limit": after_limit, "quiet": quiet,
                "follows_pulls": follow_pulls, "add_repository": add_repo, "drop_repository": drop_repo,
                "instructions": instructions, "no_instructions": no_instructions });
            ("project.settings", params, None)
        }
        Project::Context {
            project_id,
            history,
            json,
        } => {
            let params = json!({ "project_id": project_id });
            let all = call(home, "project.context", params, None).await?;
            match json {
                true => println!("{all}"),
                false => memory::context(&all, history),
            }
            return Ok(());
        }
        Project::Adopt { session, into, new } => {
            by_a_person()?;
            let params = json!({ "target": session, "project_id": into, "title": new });
            ("project.adopt", params, None)
        }
        Project::Archive { project_id } => {
            by_a_person()?;
            let params = json!({ "project_id": project_id });
            ("project.archive", params, Some(new_key()))
        }
        Project::Remove { project_id } => {
            ("project.remove", json!({ "project_id": project_id }), None)
        }
        Project::Restore { project_id } => {
            ("project.restore", json!({ "project_id": project_id }), None)
        }
        Project::Env {
            project_id,
            allow,
            clear,
        } => {
            let params = allowing(&project_id, &allow, clear)?;
            ("project.harness_env", params, None)
        }
        Project::Outbound {
            project_id,
            allow,
            clear,
        } => {
            let params = allowing(&project_id, &allow, clear)?;
            ("project.outbound", params, None)
        }
        Project::Results {
            project_id,
            share,
            read,
        } => {
            if share.or(read).is_some() {
                by_a_person()?;
            }
            let params = json!({ "project_id": project_id, "share": share, "read": read });
            ("project.results", params, None)
        }
        Project::Apply {
            project_id,
            line: to,
            repo,
            commit,
            json,
        } => {
            if commit.is_some() {
                by_a_person()?;
            }
            let params = json!({ "project_id": project_id, "line": to, "commit": commit,
                "repository": repo });
            let there = call(home, "project.apply", params, None).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&there).unwrap_or_default()
                );
                return Ok(());
            }
            let to = there["line"].as_str().unwrap_or_default();
            let Some(commit) = there["commit"].as_str() else {
                println!("nothing was delivered to {to} yet");
                return Ok(());
            };
            if there["applied"] == true {
                println!("your {to} has all that was delivered to it");
                return Ok(());
            }
            for one in there["commits"].as_array().into_iter().flatten() {
                println!("{}", line(one.as_str().unwrap_or_default()));
            }
            tasks::changes(&there["files"]);
            let repo = repo
                .map(|repo| format!(" --repo {repo}"))
                .unwrap_or_default();
            println!(
                "to bring your {to} there: sei project apply {project_id}{repo} --commit {commit}"
            );
            return Ok(());
        }
    };
    send(home, method, params, key).await
}

async fn send(
    home: &Path,
    method: &str,
    params: serde_json::Value,
    key: Option<String>,
) -> Result<(), LinkError> {
    let result = call(home, method, params, key).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&result).unwrap_or_default()
    );
    if result["redacted"] == true {
        eprintln!("{REDACTED}");
    }
    Ok(())
}

const REDACTED: &str =
    "sei: what looked like a secret was left out of this text, so no model gets it either";

/// Call the daemon, starting it if needed.
async fn call(
    home: &Path,
    method: &str,
    params: serde_json::Value,
    key: Option<String>,
) -> Result<serde_json::Value, LinkError> {
    let mut connection = open(home).await?;
    connection.call_keyed(method, params, key).await
}

/// Connect to the chosen Space: the one here, which this may start, or one on another machine.
async fn open(home: &Path) -> Result<Connection, LinkError> {
    match remote::chosen() {
        Some(name) => sei_link::spaces::connect(home, name).await,
        None => {
            let mut connection = local::connect(home, true, Some(&launch))
                .await?
                .expect("started");
            telemetry::tell(&mut connection).await;
            Ok(connection)
        }
    }
}

fn new_key() -> String {
    format!("cli_{}_{}", std::process::id(), now_nanos())
}

async fn workspace(home: &Path, action: Workspace) -> Result<(), LinkError> {
    match action {
        Workspace::New {
            project_id,
            title,
            checkout,
            base,
            repos,
            worker,
        } => {
            let params = json!({ "project_id": project_id, "title": title, "checkout": checkout, "base": base, "repos": repos, "worker": worker });
            send(home, "workspace.create", params, Some(new_key())).await
        }
        Workspace::Settle { workspace_id } => {
            send(
                home,
                "workspace.settle",
                json!({ "workspace_id": workspace_id }),
                None,
            )
            .await
        }
        Workspace::Sandbox { workspace_id } => {
            let params = json!({ "workspace_id": workspace_id });
            send(home, "workspace.sandbox", params, None).await
        }
        Workspace::Archive {
            workspace_id,
            force,
            reason,
        } => {
            let params = json!({ "workspace_id": workspace_id, "force": force, "reason": reason });
            send(home, "workspace.archive", params, None).await
        }
        Workspace::ApproveHooks { workspace_id } => {
            let review = call(
                home,
                "workspace.inspect_hooks",
                json!({ "workspace_id": workspace_id }),
                None,
            )
            .await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&review["config"]).unwrap_or_default()
            );
            if review["config_approved"] == true {
                println!("Already approved.");
                return Ok(());
            }
            print!("Allow these files to run in this project? [y/N] ");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            if !answer.trim().eq_ignore_ascii_case("y") {
                println!("Not approved.");
                return Ok(());
            }
            let params = json!({ "workspace_id": workspace_id, "config_sha256": review["config"]["config_sha256"] });
            send(home, "workspace.approve_hooks", params, None).await
        }
    }
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default()
}
