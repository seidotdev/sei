//! Claude Code over stream-json. The SDK speaks the control protocol on a transport of our own:
//! the Worker owns the one process, and every other frame arrives here as Claude Code wrote it.
use super::{
    Approvals, Boxed, NotSent, PendingKind, TurnEnd, TurnOutcome, TurnSpec, Undelivered, account,
    by_status,
    capture::{Capture, Done},
    diary,
    lines::{Lines, feed},
    unavailable,
};
use crate::policy::{Access, Decision};
use sei_claude_agent_sdk::{
    CLIConnectionError, ClaudeAgentClient, ClaudeAgentOptions, PermissionResult, SdkMcpToolResult,
    SystemPromptPreset, ToolPermissionContext, Transport, async_tool, create_sdk_mcp_server,
};
use sei_types::{
    limit::Window,
    store::{Cause, Opened, Usage},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Child,
    sync::{mpsc, oneshot},
};

/// How Claude Code is started. Only the user's own settings are loaded: a repository's settings
/// and MCP servers start commands before anything is asked, and nobody approved those. Its
/// `CLAUDE.md` is only text and is read, which `--add-dir` does without the settings. Edits
/// are free inside the workspace, commands run in Claude Code's sandbox, and everything else
/// is asked for.
pub fn arguments(spec: &TurnSpec, thread: &str) -> io::Result<super::Program> {
    // In Sei's sandbox nothing is left to ask for, and another one does not start in it.
    let (mut settings, asks) = match spec.isolated() {
        true => (
            json!({ "sandbox": { "enabled": false } }),
            "--dangerously-skip-permissions",
        ),
        false => (
            json!({ "sandbox": { "enabled": true, "autoAllowBashIfSandboxed": true,
                "allowUnsandboxedCommands": false, "failIfUnavailable": true } }),
            "--permission-mode=acceptEdits",
        ),
    };
    // `--tools=` leaves the one that the user's settings may ask for.
    if spec.delegates {
        settings["advisorModel"] = json!("");
    }
    // The user's own settings may name another provider, and only these come before them. They
    // hold a permission then, so they do not go where every process can read them.
    let settings = match spec.model_proxy() {
        None => settings.to_string(),
        Some(crate::proxy::Model {
            url, token, trial, ..
        }) => {
            if trial {
                settings["disableAllHooks"] = json!(true);
            }
            settings["env"] = json!({ "ANTHROPIC_BASE_URL": url, "ANTHROPIC_AUTH_TOKEN": token });
            let path = std::env::temp_dir().join("claude-settings.json");
            let mut file = std::fs::OpenOptions::new();
            let file = file.write(true).create(true).truncate(true);
            let mut file = sei_os::fs::private(file).open(&path)?;
            io::Write::write_all(&mut file, settings.to_string().as_bytes())?;
            path.display().to_string()
        }
    };
    let session = match spec.resume_native_session_id {
        Some(_) => "--resume",
        None => "--session-id",
    };
    let mut args: Vec<String> = [
        "--output-format=stream-json",
        "--input-format=stream-json",
        "--verbose",
        "--include-partial-messages",
        "--replay-user-messages",
        "--permission-prompt-tool=stdio",
        asks,
        "--setting-sources=user",
        &format!("--settings={settings}"),
        // Claude Code then stops by itself before it asks once more.
        &format!("--max-turns={}", spec.limits.rounds),
        &format!("{session}={thread}"),
    ]
    .map(String::from)
    .into();
    args.extend(spec.model.iter().map(|model| format!("--model={model}")));
    args.extend((spec.effort.iter()).map(|effort| format!("--effort={effort}")));
    if !spec.delegates {
        let all = [&spec.cwd].into_iter().chain(&spec.also);
        args.extend(all.map(|dir| format!("--add-dir={}", dir.display())));
    }
    if spec.delegates {
        // No tool is left but Sei's own, and what a Bot goes by is told, never read from its folder.
        let only_ours = [
            "--tools=",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-chrome",
        ];
        args.extend(only_ours.map(String::from));
    }
    if spec.aside {
        args.push("--no-session-persistence".into());
    }
    let env = [
        ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts"),
        ("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", "1"),
        // Says when it works on something other than a prompt.
        ("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1"),
    ]
    .map(|(k, v)| (k.into(), v.into()));
    Ok((args, env.into()))
}

/// Claude Code's own screen on a copy of `thread`, with the same settings kept out.
pub fn screen(thread: &str, cwd: &Path) -> super::Program {
    let args = [
        "--setting-sources=user",
        &format!("--add-dir={}", cwd.display()),
        &format!("--resume={thread}"),
        "--fork-session",
    ];
    let text = "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD";
    (
        args.map(String::from).into(),
        vec![(text.into(), "1".into())],
    )
}

/// The process's stdio. Control frames go to the SDK, all others to the session.
struct Pipe {
    child: Option<Child>,
    /// Feeds the task that writes stdin, so a write never waits for Claude Code to read.
    input: Option<mpsc::UnboundedSender<Vec<u8>>>,
    output: Option<Lines>,
    frames: Option<mpsc::UnboundedSender<Value>>,
    approvals: Arc<Approvals>,
    /// Waits for the settings that say where this goes.
    address: Option<oneshot::Sender<Value>>,
}

/// Our own question, since the SDK has no call for it yet, about the settings Claude Code goes by.
const SETTINGS: &str = "sei-settings";
/// The same, asked once before anything is said, for where it goes.
const ADDRESS: &str = "sei-address";
/// How long Claude Code gets to say it.
const ADDRESS_WAIT: Duration = Duration::from_secs(5);

/// Whether a command that Claude Code could not check beforehand is held by its sandbox like any
/// other. A command that the user excepted runs outside of it, and one that the user wants to be
/// asked about, or never run, could be hidden in what was not understood. So could a file that the
/// user wants to be asked about; one that is never to be opened is closed by the sandbox itself.
fn contained(settings: &Value) -> bool {
    let (sandbox, rules) = (&settings["sandbox"], &settings["permissions"]);
    let none = |list: &Value| list.is_null() || list.as_array().is_some_and(Vec::is_empty);
    let about = |list: &Value, tools: &[&str]| {
        (list.as_array().into_iter().flatten()).any(|rule| {
            let tool = rule.as_str().and_then(|rule| rule.split('(').next());
            tool.is_none_or(|tool| tools.contains(&tool) || tool.contains('*'))
        })
    };
    let files = ["Read", "Glob", "Grep", "LS", "NotebookRead"];
    let limits = &sandbox["limits"];
    sandbox["enabled"] == true
        && sandbox["autoAllowBashIfSandboxed"] == true
        && matches!(
            &sandbox["filesystem"]["disabled"],
            Value::Null | Value::Bool(false)
        )
        && (limits.is_null() || limits == "all")
        && sandbox["failIfUnavailable"] == true
        && sandbox["enabledPlatforms"].is_null()
        && sandbox["allowUnsandboxedCommands"] == false
        && none(&sandbox["excludedCommands"])
        && !about(&rules["ask"], &[&["Bash"][..], &files, &WRITES].concat())
        && !about(&rules["deny"], &["Bash"])
}

/// The address that Claude Code asks if that is not the usual one. The user's settings go before the
/// variables that it was started with.
fn address_of(
    settings: &Value,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Option<String> {
    let name = "ANTHROPIC_BASE_URL";
    let given = || {
        let given = env.iter().rev().find(|(key, _)| key == name);
        given.and_then(|(_, url)| url.to_str())
    };
    let url = settings[name]
        .as_str()
        .or_else(given)?
        .trim_end_matches('/');
    (!url.is_empty()).then(|| url.to_owned())
}

fn broken(what: &str) -> sei_claude_agent_sdk::ClaudeSDKError {
    CLIConnectionError::new(what).into()
}

impl Pipe {
    fn new(
        mut child: Child,
        frames: mpsc::UnboundedSender<Value>,
        approvals: Arc<Approvals>,
    ) -> io::Result<Self> {
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("claude stdio not piped"));
        };
        let (input, lines) = mpsc::unbounded_channel();
        tokio::spawn(feed(stdin, lines));
        // Read so it never blocks; it can quote anything, so it is not shown.
        tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
        Ok(Self {
            child: Some(child),
            input: Some(input),
            output: Some(Lines::new(stdout)),
            frames: Some(frames),
            approvals,
            address: None,
        })
    }
}

#[async_trait::async_trait]
impl Transport for Pipe {
    async fn connect(&mut self) -> sei_claude_agent_sdk::Result<()> {
        Ok(())
    }

    async fn write(&mut self, data: &[u8]) -> sei_claude_agent_sdk::Result<()> {
        let sent = self.input.as_ref().map(|input| input.send(data.to_vec()));
        match sent {
            Some(Ok(())) => Ok(()),
            _ => Err(broken("Claude Code no longer reads its input")),
        }
    }

    async fn close_input(&mut self) -> sei_claude_agent_sdk::Result<()> {
        self.input = None;
        Ok(())
    }

    async fn read(&mut self) -> sei_claude_agent_sdk::Result<Option<Vec<u8>>> {
        loop {
            let Some(output) = &mut self.output else {
                return Ok(None);
            };
            let line = match output.next().await {
                Ok(Some(line)) => line,
                Ok(None) => {
                    self.frames = None;
                    return Ok(None);
                }
                Err(e) => {
                    self.frames = None;
                    return Err(broken(&e.to_string()));
                }
            };
            // Anything that is not JSON is no frame.
            let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let kind = frame["type"].as_str().unwrap_or_default();
            let answer = &frame["response"];
            if kind == "control_response" && answer["request_id"] == SETTINGS {
                let settings = &answer["response"]["effective"];
                self.approvals.set_contained(contained(settings));
                continue;
            }
            if kind == "control_response" && answer["request_id"] == ADDRESS {
                if let Some(told) = self.address.take() {
                    let _ = told.send(answer["response"].clone());
                }
                continue;
            }
            if kind.starts_with("control_") {
                return Ok(Some(line));
            }
            if let Some(frames) = &self.frames {
                let _ = frames.send(frame);
            }
        }
    }

    /// Closing stdin asks Claude Code to leave. Its group is stopped by whoever owns the guard.
    async fn close(&mut self) -> sei_claude_agent_sdk::Result<()> {
        self.input = None;
        self.output = None;
        self.frames = None;
        if let Some(mut child) = self.child.take() {
            tokio::spawn(async move { child.wait().await });
        }
        Ok(())
    }
}

pub struct Session {
    client: Arc<ClaudeAgentClient>,
    /// The same as the pipe's, which alone keeps it open.
    input: Option<mpsc::WeakUnboundedSender<Vec<u8>>>,
    frames: mpsc::UnboundedReceiver<Value>,
    thread: String,
    /// The prompt being answered: the ID we gave its message, which its result names.
    prompt: Option<String>,
    /// The size of the last model request.
    asked: Option<u64>,
    /// Busy with something else.
    replying: bool,
    /// Text blocks being streamed, in order, as `<message>:<index>`.
    open: VecDeque<String>,
    /// The message whose blocks are being streamed.
    message: String,
    /// Tasks as Claude Code numbers them, with the call that started each.
    tasks: HashMap<String, String>,
}

impl Session {
    pub async fn open(
        child: Child,
        spec: &TurnSpec,
        thread: String,
        approvals: Arc<Approvals>,
    ) -> Result<(Self, Opened), (NotSent, io::Error)> {
        let (tx, mut frames) = mpsc::unbounded_channel();
        let mut pipe = Pipe::new(child, tx, approvals.clone()).map_err(unavailable)?;
        let (told, address) = oneshot::channel();
        pipe.address = Some(told);
        let asks_address = pipe.input.as_ref().map(mpsc::UnboundedSender::downgrade);
        // Elsewhere it has nothing to ask for.
        let asks = !spec.isolated() && !spec.delegates;
        let input = pipe.input.as_ref().filter(|_| asks);
        let input = input.map(mpsc::UnboundedSender::downgrade);
        let mut prompt = SystemPromptPreset::claude_code();
        if let Some(extra) = &spec.instructions {
            prompt = prompt.with_append(extra);
        }
        let tools = spec.tools().into_iter().map(|tool| {
            let approvals = approvals.clone();
            async_tool(tool.name, tool.description, tool.schema, move |input| {
                let answer = approvals.look_up(tool.name, input, None);
                async move {
                    match answer.await {
                        Ok(text) => SdkMcpToolResult::text(text),
                        Err(why) => SdkMcpToolResult::error(why),
                    }
                }
            })
        });
        let options = ClaudeAgentOptions::builder()
            .sdk_mcp_server(
                diary::SERVER,
                create_sdk_mcp_server(diary::SERVER, tools.collect()),
            )
            .system_prompt_preset(prompt)
            // A prompt is text: it never runs as a slash command.
            .verbatim_prompts(true)
            .can_use_tool(move |tool, input, context| {
                let answer = approvals.tool(&tool, &input, &context);
                async move { Ok(answer) }
            })
            .build();
        let mut client =
            ClaudeAgentClient::with_transport(options, Box::new(pipe)).map_err(unavailable)?;
        // `connect` does not wait for Claude Code's answer. A session that cannot be resumed
        // ends the process instead of answering, and must do so before any prompt is sent.
        let answered = match client.connect().await {
            Ok(()) => client.initialization_result().await,
            Err(e) => Err(e),
        };
        let about = match answered {
            Ok(about) => about.account,
            Err(e) => {
                while let Ok(frame) = frames.try_recv() {
                    let errors = frame["errors"].as_array().into_iter().flatten();
                    for error in errors.filter_map(Value::as_str) {
                        if error.starts_with("No conversation found") {
                            let gone = io::Error::other("Claude Code no longer has it");
                            return Err((NotSent::NativeSessionGone, gone));
                        }
                        // It names what to install, and quotes nothing.
                        if error.starts_with("Sandbox required but unavailable") {
                            return Err(unavailable(io::Error::other(error)));
                        }
                    }
                }
                return Err(unavailable(e));
            }
        };
        let who = (&about.email, &about.organization, &about.api_provider);
        let known = about.email.is_some();
        if let Some(input) = asks_address.and_then(|input| input.upgrade()) {
            let ask = json!({ "type": "control_request", "request_id": ADDRESS,
                "request": { "subtype": "get_settings" } });
            let _ = input.send(format!("{ask}\n").into_bytes());
        }
        // Without an answer nobody knows, whatever is usual.
        let settings = tokio::time::timeout(ADDRESS_WAIT, address).await;
        let settings = settings.ok().and_then(Result::ok);
        // It takes another one without a word when it does not know the one it was told.
        if let Some(asked) = &spec.effort {
            let used = settings.as_ref().map(|s| &s["applied"]["effort"]);
            match used.and_then(Value::as_str) {
                Some(used) if used == asked => {}
                Some(used) => {
                    let why = format!("Claude Code would use `{used}` with this model");
                    return Err(super::no_effort(asked, why));
                }
                None => {
                    let why = "Claude Code does not say which one it uses with this model";
                    return Err(super::no_effort(asked, why));
                }
            }
        }
        let settings = settings.map(|mut settings| settings["effective"].take());
        let first = matches!(about.api_provider.as_deref(), None | Some("firstParty"));
        let own = settings.as_ref().filter(|_| first);
        let own = own.and_then(|settings| address_of(&settings["env"], &spec.env));
        let whose = match &own {
            Some(own) => json!(["claude", who, own]),
            None => json!(["claude", who]),
        };
        let usual = || (settings.is_some() && first).then(|| "https://api.anthropic.com".into());
        let opened = Opened {
            account_ref: known.then(|| account(&whose)).flatten(),
            endpoint: own.or_else(usual),
            who: known.then(|| account(&json!(["claude", who]))).flatten(),
            // With a key, a plan that is there as well does not pay.
            subscription: about.subscription_type.is_some()
                && matches!(
                    about.api_key_source.as_deref(),
                    None | Some("none" | "oauth")
                ),
            ..Opened::default()
        };
        Ok((
            Self {
                client: Arc::new(client),
                input,
                frames,
                thread,
                prompt: None,
                asked: None,
                replying: false,
                open: VecDeque::new(),
                message: String::new(),
                tasks: HashMap::new(),
            },
            opened,
        ))
    }

    pub fn native_session_id(&self) -> &str {
        &self.thread
    }

    pub fn replying(&self) -> bool {
        self.replying
    }

    pub async fn send(
        &mut self,
        prompt: &str,
        images: &[&super::Attached],
    ) -> Result<String, Undelivered> {
        let id = uuid::Uuid::new_v4().to_string();
        let content = match images {
            [] => json!(prompt),
            images => {
                let seen = images.iter().map(|image| {
                    json!({ "type": "image", "source": { "type": "base64",
                        "media_type": image.media_type, "data": image.data } })
                });
                seen.chain([json!({ "type": "text", "text": prompt })])
                    .collect()
            }
        };
        let message = json!({ "type": "user", "uuid": id, "session_id": self.thread,
            "message": { "role": "user", "content": content }, "parent_tool_use_id": null });
        self.prompt = Some(id.clone());
        // Asked before each prompt, since the user can change them. Without an answer nothing is
        // taken for granted.
        if let Some(input) = self.input.as_ref().and_then(|input| input.upgrade()) {
            let ask = json!({ "type": "control_request", "request_id": SETTINGS,
                "request": { "subtype": "get_settings" } });
            let _ = input.send(format!("{ask}\n").into_bytes());
        }
        let sent = self
            .client
            .query_stream(futures_util::stream::iter([message]))
            .await;
        match sent {
            Ok(()) => Ok(id),
            Err(e) => Err(Undelivered::Unknown(format!(
                "Claude Code may have taken the prompt but did not confirm it; it was not sent \
                 again: {e}"
            ))),
        }
    }

    pub async fn next(&mut self) -> Option<Value> {
        self.frames.recv().await
    }

    pub fn observe(
        &mut self,
        frame: &Value,
        capture: &mut Capture,
        outcome: Option<&mut TurnOutcome>,
    ) -> Option<TurnEnd> {
        let mine = self.prompt.is_some() && capture.turn_id == self.prompt;
        match frame["type"].as_str().unwrap_or_default() {
            // From here on it works on our prompt; before, on something of its own.
            "command_lifecycle"
                if frame["state"] == "started"
                    && self.prompt.as_deref() == frame["command_uuid"].as_str() =>
            {
                capture.turn_id.clone_from(&self.prompt);
                self.replying = false;
            }
            "system" => self.system(frame, capture),
            // What a subagent says inside its own call is not this conversation.
            "stream_event" | "assistant" | "user" if !frame["parent_tool_use_id"].is_null() => {}
            "stream_event" => {
                // One for each request, also when Claude Code repeats one that broke off.
                if mine && frame["event"]["type"] == "message_start" {
                    capture.rounds += 1;
                }
                self.stream(&frame["event"], capture);
            }
            "assistant" => self.assistant(frame, capture, outcome.filter(|_| mine)),
            "user" => results(frame, capture, outcome),
            "rate_limit_event" => {
                let limit = &frame["rate_limit_info"];
                let over = limit["status"] == "rejected";
                let until = limit["resetsAt"].as_i64();
                capture.retry_at = until.filter(|_| over);
                let used = match over {
                    true => Some(1.0),
                    false => limit["utilization"].as_f64(),
                };
                if let (Some(name), Some(until), Some(used)) =
                    (limit["rateLimitType"].as_str(), until, used)
                    // What is paid for on top of the plan is no allowance.
                    && !name.contains("overage")
                {
                    capture.windows.retain(|window| window.name != name);
                    capture.windows.push(Window {
                        name: name.into(),
                        used_percent: (used * 100.0) as u32,
                        until,
                        // `seven_day_opus` is for that family alone.
                        model: (name.strip_prefix("seven_day_")).map(str::to_owned),
                    });
                }
            }
            "result" => return self.result(frame, capture),
            _ => {}
        }
        None
    }

    fn system(&mut self, frame: &Value, capture: &mut Capture) {
        let task = frame["task_id"].as_str().unwrap_or_default();
        match frame["subtype"].as_str().unwrap_or_default() {
            "session_state_changed" => {
                self.replying = self.prompt.is_none() && frame["state"] == "running";
            }
            "task_started" => {
                let call = frame["tool_use_id"].as_str().unwrap_or(task).to_owned();
                // The list of running tasks can name it before this does.
                let listed = capture.runs_on(task) && call != task;
                if listed {
                    capture.forget(task);
                }
                if listed || frame["is_backgrounded"] == true {
                    capture.background(&call, kind(frame), describe(frame));
                }
                self.tasks.insert(task.to_owned(), call);
            }
            // Every background task there is now, whatever was missed before.
            "background_tasks_changed" => {
                let mut listed = HashSet::new();
                for task in frame["tasks"].as_array().into_iter().flatten() {
                    let id = task["task_id"].as_str().unwrap_or_default();
                    let call = self.tasks.get(id).map_or(id, String::as_str);
                    listed.insert(call.to_owned());
                    capture.background(call, kind(task), describe(task));
                }
                for id in capture.background_ids() {
                    if !listed.contains(&id) {
                        capture.background_lost(&id);
                    }
                }
            }
            "task_notification" => {
                let call = self.tasks.remove(task).unwrap_or_else(|| task.to_owned());
                let summary = frame["summary"].as_str().unwrap_or_default();
                let outcome = match frame["status"].as_str() {
                    Some("completed") => "succeeded",
                    Some("failed") => "failed",
                    Some("stopped") => "interrupted",
                    _ => "unknown",
                };
                capture.background_done(&call, outcome, summary, "");
            }
            // Claude Code's own retry of a model request. Nothing is sent again from here.
            "api_retry" => capture.progress(&format!(
                "Claude Code is retrying: {}, attempt {} of {}",
                frame["error"].as_str().unwrap_or("an error"),
                frame["attempt"],
                frame["max_retries"]
            )),
            "compact_boundary" => {
                capture.compacted(match frame["compact_metadata"]["trigger"].as_str() {
                    Some("manual") => "claude_manual",
                    _ => "claude_auto",
                })
            }
            _ => {}
        }
    }

    fn stream(&mut self, event: &Value, capture: &mut Capture) {
        let block = |message: &str| format!("{message}:{}", event["index"]);
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let id = event["message"]["id"].as_str().unwrap_or_default();
                id.clone_into(&mut self.message);
            }
            "message_delta" => {
                if let (Some(asked), Some(said)) =
                    (self.asked, event["usage"]["output_tokens"].as_u64())
                {
                    capture.usage.context_tokens = Some(asked + said);
                }
            }
            "content_block_start" if event["content_block"]["type"] == "text" => {
                self.open.push_back(block(&self.message));
            }
            "content_block_delta" if event["delta"]["type"] == "text_delta" => {
                let id = block(&self.message);
                let text = event["delta"]["text"].as_str().unwrap_or_default();
                if self.open.contains(&id) {
                    capture.delta(&id, text);
                }
            }
            _ => {}
        }
    }

    /// Finished blocks of a message, each reported once.
    fn assistant(
        &mut self,
        frame: &Value,
        capture: &mut Capture,
        mut outcome: Option<&mut TurnOutcome>,
    ) {
        // Its own notices come from a model it calls `<synthetic>`.
        if let Some(model) = frame["message"]["model"]
            .as_str()
            .filter(|m| !m.starts_with('<'))
        {
            capture.producer["model"] = json!(model);
            let usage = &frame["message"]["usage"];
            self.asked = [
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ]
            .iter()
            .map(|part| usage[part].as_u64())
            .sum();
            if outcome.is_some() {
                capture.usage.context_tokens = self.asked;
            }
        }
        if let Some(failure) = frame["error"].as_str().filter(|_| outcome.is_some()) {
            capture.cause = match failure {
                "rate_limit" => Some(Cause::RateLimited),
                "billing_error" => Some(Cause::QuotaUsedUp),
                "authentication_failed" => Some(Cause::NotSignedIn),
                "max_output_tokens" => Some(Cause::OutputCut),
                "server_error" | "overloaded" => Some(Cause::ServiceDown),
                _ => None,
            };
        }
        for block in frame["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str().unwrap_or_default() {
                "text" => {
                    let message = frame["message"]["id"].as_str().unwrap_or_default();
                    let streamed = self
                        .open
                        .iter()
                        .position(|id| id.rsplit_once(':').is_some_and(|(m, _)| m == message));
                    let id = match streamed.and_then(|at| self.open.remove(at)) {
                        Some(id) => id,
                        None => frame["uuid"].as_str().unwrap_or(message).to_owned(),
                    };
                    let text = block["text"].as_str().unwrap_or_default();
                    capture.message(&id, text, outcome.as_deref_mut());
                }
                "tool_use" => capture.tool(
                    block["id"].as_str().unwrap_or_default(),
                    block["name"].as_str().unwrap_or("a tool"),
                    &block["input"],
                ),
                _ => {}
            }
        }
    }

    /// A result ends the turn only when it names our prompt. Claude Code also sends one after
    /// it answered its own background work.
    fn result(&mut self, frame: &Value, capture: &mut Capture) -> Option<TurnEnd> {
        let prompt = self.prompt.as_deref()?;
        let named = |id: &Value| id == prompt;
        let ours = named(&frame["user_message_uuid"])
            || frame["user_message_uuids"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(named));
        if !ours {
            return None;
        }
        self.prompt = None;
        self.open.clear();
        let how = frame["terminal_reason"].as_str().unwrap_or_default();
        self.used(frame, capture);
        if how == "prompt_too_long" {
            capture.cause = Some(Cause::ContextFull);
        } else if how == "max_turns" {
            capture.cause = Some(Cause::TooLong);
        } else if capture.cause.is_none() {
            capture.cause = frame["api_error_status"].as_u64().and_then(by_status);
        }
        if frame["subtype"] == "success" && frame["is_error"] == false {
            return Some(TurnEnd::Completed);
        }
        if how.starts_with("aborted") {
            return Some(TurnEnd::Interrupted);
        }
        let errors = frame["errors"].as_array().into_iter().flatten();
        let reason = (how == "max_turns")
            .then_some("the turn asked the model as often as it may and was not done, so it ended")
            .or(frame["result"].as_str())
            .or_else(|| errors.filter_map(Value::as_str).next())
            .unwrap_or("the turn failed");
        Some(TurnEnd::Failed {
            reason: capture.redactor.all(reason).text,
        })
    }

    /// What the turn used, over every model that worked on it.
    fn used(&self, frame: &Value, capture: &mut Capture) {
        let Some(models) = frame["model_usage_since_last_result"]
            .as_object()
            .filter(|models| !models.is_empty())
        else {
            return;
        };
        let all = |key: &str| {
            models
                .values()
                .map(|m| m[key].as_u64())
                .sum::<Option<u64>>()
        };
        let cost: Option<f64> = models.values().map(|m| m["costUSD"].as_f64()).sum();
        let main = capture.producer["model"]
            .as_str()
            .and_then(|model| models.get(model));
        capture.usage = Usage {
            input_tokens: [
                "inputTokens",
                "cacheCreationInputTokens",
                "cacheReadInputTokens",
            ]
            .into_iter()
            .map(all)
            .sum(),
            cached_tokens: all("cacheReadInputTokens"),
            output_tokens: all("outputTokens"),
            cost_microusd: cost.map(|usd| (usd * 1e6).round() as u64),
            context_window: main.and_then(|m| m["contextWindow"].as_u64()),
            ..capture.usage.clone()
        };
    }

    pub fn interrupt(&self) -> Boxed<()> {
        let client = self.client.clone();
        Box::pin(async move {
            let _ = client.interrupt().await;
        })
    }
}

fn kind(task: &Value) -> PendingKind {
    match task["task_type"].as_str() {
        Some("local_bash") => PendingKind::BgShell,
        _ => PendingKind::Subagent,
    }
}

fn describe(task: &Value) -> &str {
    task["description"].as_str().unwrap_or("background work")
}

/// The results of tool calls, which Claude Code reports as the user's next message.
fn results(frame: &Value, capture: &mut Capture, mut outcome: Option<&mut TurnOutcome>) {
    for block in frame["message"]["content"].as_array().into_iter().flatten() {
        if block["type"] != "tool_result" {
            continue;
        }
        let output = match &block["content"] {
            Value::String(text) => text.clone(),
            parts => parts
                .as_array()
                .into_iter()
                .flatten()
                .map(|part| match part["text"].as_str() {
                    Some(text) => text.to_owned(),
                    None => format!("[{}]", part["type"].as_str().unwrap_or("content")),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        };
        let done = Done {
            output: &output,
            failed: block["is_error"] == true,
            exit_code: None,
        };
        let id = block["tool_use_id"].as_str().unwrap_or_default();
        let (Some((name, input)), Some(outcome)) =
            (capture.tool_done(id, &done), outcome.as_deref_mut())
        else {
            continue;
        };
        match input["file_path"]
            .as_str()
            .or(input["notebook_path"].as_str())
        {
            Some(path) if !done.failed && writes(&name) => {
                outcome.changed_files.push(path.to_owned());
            }
            _ => {}
        }
        outcome
            .observed_tools
            .push(match input["command"].as_str() {
                Some(command) => command.to_owned(),
                None => name,
            });
    }
}

const WRITES: [&str; 4] = ["Write", "Edit", "MultiEdit", "NotebookEdit"];

fn writes(tool: &str) -> bool {
    WRITES.contains(&tool)
}

impl Approvals {
    /// Whether a command of the running turn stays where it works, whatever it says.
    fn holds(&self) -> bool {
        let state = self.state.lock().unwrap();
        let denied = self.policy.decide(&self.cwd, Access::Write, true) == Decision::Deny;
        state.open && state.contained && !denied
    }

    /// Only what the sandbox and the workspace's own edits do not cover is asked for.
    fn tool(
        &self,
        tool: &str,
        input: &Map<String, Value>,
        context: &ToolPermissionContext,
    ) -> PermissionResult {
        if tool == "AskUserQuestion" {
            let questions = input.get("questions").unwrap_or(&Value::Null);
            self.question(context.agent_id.is_some(), None, questions);
            return PermissionResult::deny(
                "the turn ends here; an answer comes as the next prompt",
            );
        }
        // A running command wants to connect. It fails like in any sandbox without a network, and
        // goes on: a startup file of the user's shell can do this in every command.
        if tool == "SandboxNetworkAccess" {
            return PermissionResult::deny("commands have no network here");
        }
        // It asks about each command that it cannot read beforehand, such as one with a variable,
        // and runs it in its sandbox all the same. What it names a reason or a place for is another
        // matter.
        if tool == "Bash"
            && context.decision_reason_type.as_deref() == Some("other")
            && context.blocked_path.is_none()
            && context.matched_ask_rule.is_none()
            && input.get("dangerouslyDisableSandbox") != Some(&Value::Bool(true))
            && self.holds()
        {
            return PermissionResult::allow();
        }
        let text = |key: &str| input.get(key).and_then(Value::as_str);
        let at = |path: &str| self.cwd.join(path);
        let target: Option<(PathBuf, Access)> = match tool {
            "Bash" => {
                // The path it was stopped at, when Claude Code names one.
                let path = context.blocked_path.as_deref().map_or(self.cwd.clone(), at);
                Some((path, Access::Write))
            }
            _ if writes(tool) => text("file_path")
                .or(text("notebook_path"))
                .map(|path| (at(path), Access::Write)),
            "Read" => text("file_path").map(|path| (at(path), Access::Read)),
            "Glob" | "Grep" => Some((at(text("path").unwrap_or(".")), Access::Read)),
            // The daemon decides what it may read.
            _ if diary::ours(tool) && self.running() => return PermissionResult::allow(),
            _ => None,
        };
        // `..` would name another place than the grant's prefix suggests.
        let target = target.filter(|(path, _)| {
            !path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        });
        let target = target
            .as_ref()
            .map(|(path, access)| (Path::new(path), *access));
        let what = || match (text("command"), target) {
            (Some(command), _) => format!("run `{command}` in {}", self.cwd.display()),
            (None, Some((path, _))) => format!("use {tool} on {}", path.display()),
            (None, None) => format!("use {tool}"),
        };
        let exact = || {
            let mut input = input.clone();
            // The model words it anew each time, and it changes nothing.
            input.remove("description");
            let stopped_at = context.blocked_path.as_deref();
            Some((
                tool.to_owned(),
                json!({ "input": input, "stopped_at": stopped_at }),
            ))
        };
        match self.ask_for(target, context.agent_id.is_some(), None, what, exact) {
            true => PermissionResult::allow(),
            false => PermissionResult::deny("not authorized"),
        }
    }
}
