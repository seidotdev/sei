//! Codex through `codex app-server`. The client gets the stdio of the one process the Worker
//! started; it never starts or retries a process, and neither does this.
use super::{
    Approvals, Boxed, Guidance, NotSent, PendingKind, TurnEnd, TurnOutcome, TurnSpec, Undelivered,
    account, by_status,
    capture::{Capture, Done},
    diary, unavailable,
};
use crate::policy::Access;
use sei_codex_app_server_client::{
    ChildParts, ClientError, Connection, ConnectionBuilder, ServerRequestConfig,
    ServerRequestContext, ServerRequestHandler, ThreadEnvelope, ThreadHandle,
    protocol::{
        InboundNotification, InboundServerRequest, Notification, ServerRequest,
        codex_codes::{ClientInfo, InitializeCapabilities, JsonRpcErrorData},
    },
};
use sei_types::{
    limit::Window,
    store::{Cause, HandoverState, Opened, Said},
};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream},
    process::ChildStdin,
};

/// The name under which Codex knows Sei as its model provider.
const PROVIDER: &str = "sei";

pub fn arguments(spec: &TurnSpec) -> super::Program {
    let mut args = ["app-server", "--listen", "stdio://"]
        .map(String::from)
        .to_vec();
    if cfg!(windows) {
        // The one of its sandboxes there that needs no administrator. By name, so that the one that
        // was tried out is the one in use, and no weaker one takes its place.
        args.extend(["-c", "windows.sandbox=\"mxc\""].map(String::from));
    }
    let Some(model) = spec.model_proxy() else {
        return (args, Vec::new());
    };
    let crate::proxy::Model {
        url, token, trial, ..
    } = model;
    if trial {
        args.extend(["-c", "features.hooks=false", "-c", "notify=[]"].map(String::from));
    }
    let provider = format!(
        "model_providers.{PROVIDER}={{name=\"{PROVIDER}\",base_url=\"{url}\",env_key=\"{}\",wire_api=\"responses\"}}",
        super::TOKEN
    );
    let default = format!("model_provider=\"{PROVIDER}\"");
    args.extend(["-c".into(), provider, "-c".into(), default]);
    (args, vec![(super::TOKEN.into(), token.into())])
}

/// Offer our own tools with `thread/start`, whose pinned schema has no field for them. Codex
/// keeps them with the thread, so a resume needs nothing. Everything else passes unchanged.
async fn offer(
    client: DuplexStream,
    mut codex: ChildStdin,
    tools: Vec<diary::Tool>,
    delegates: bool,
    (cwd, given): (PathBuf, Given),
) -> io::Result<()> {
    let mut client = BufReader::new(client);
    let mut line = Vec::new();
    loop {
        line.clear();
        if client.read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        let frame = serde_json::from_slice::<Value>(&line).ok();
        let opens = |frame: &Value| {
            ["thread/start", "thread/resume"].contains(&frame["method"].as_str().unwrap_or(""))
        };
        if let Some(mut frame) = frame.filter(opens) {
            if frame["method"] == "thread/start" {
                let tools = tools.iter().map(|tool| {
                    json!({ "type": "function", "name": tool.name,
                        "description": tool.description, "inputSchema": tool.schema })
                });
                frame["params"]["dynamicTools"] = tools.collect();
                if delegates {
                    frame["params"]["environments"] = json!([]);
                }
            }
            if cfg!(windows) {
                // A thread that is resumed would keep the folders that it had.
                frame["params"]["runtimeWorkspaceRoots"] = json!([cwd]);
                given.lock().unwrap().asked = frame["id"].clone();
            }
            codex.write_all(format!("{frame}\n").as_bytes()).await?;
            break;
        }
        codex.write_all(&line).await?;
    }
    tokio::io::copy_buf(&mut client, &mut codex).await.map(drop)
}

/// The rights that Codex says a thread was given. The library drops those that it does not know.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Rights {
    sandbox: Value,
    cwd: Value,
    runtime_workspace_roots: Value,
    approval_policy: Value,
}

/// What is read of a message. The rest can be a long history.
#[derive(Deserialize)]
struct Frame {
    #[serde(default)]
    id: Value,
    method: Option<IgnoredAny>,
    result: Option<Rights>,
}

#[derive(Default)]
struct Answer {
    /// The ID of the request.
    asked: Value,
    said: Rights,
}
type Given = Arc<Mutex<Answer>>;

/// Longest message that is taken, as in the library, without the end of its line.
const MAX_FRAME: usize = 64 << 20;

/// Pass on what Codex says, and note the answer about the thread on the way.
/// One that is too long ends the connection, so that nothing is sent.
async fn listen(
    codex: impl AsyncRead + Unpin,
    mut client: DuplexStream,
    given: Given,
) -> io::Result<()> {
    let mut codex = BufReader::new(codex);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut most = (&mut codex).take(MAX_FRAME as u64 + 1);
        if most.read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        if line.strip_suffix(b"\n").unwrap_or(&line).len() > MAX_FRAME {
            return Err(io::Error::other("Codex sent a message that is too long"));
        }
        let asked = given.lock().unwrap().asked.clone();
        let frame = (!asked.is_null()).then(|| serde_json::from_slice::<Frame>(&line).ok());
        let answer = (frame.flatten()).filter(|frame| frame.id == asked && frame.method.is_none());
        let done = answer.is_some();
        if let Some(frame) = answer {
            given.lock().unwrap().said = frame.result.unwrap_or_default();
        }
        client.write_all(&line).await?;
        if done {
            break;
        }
    }
    tokio::io::copy_buf(&mut codex, &mut client).await.map(drop)
}

pub struct Session {
    connection: Connection,
    thread: ThreadHandle,
    /// Guidance sent and not yet seen in a turn.
    steered: Vec<String>,
    /// What the thread had used before this turn, by [`COUNTS`].
    before: Option<[Option<u64>; 3]>,
    /// What Codex says about the account, apart from any thread.
    account: tokio::sync::broadcast::Receiver<InboundNotification>,
    /// The last of it about the account's limits.
    limits: Value,
    asked: Asked,
    /// The turns get no environment, so neither files nor a shell.
    delegates: bool,
}

/// How often Codex asked the model in this turn. It says so only once an answer and its tools
/// are done, with the thread's new token count. For a provider that counts no tokens, only the
/// notice about the account's limits comes then.
#[derive(Default)]
struct Asked {
    done: u32,
    tokens: Option<u64>,
    /// The answer called a tool, so the model is asked again as soon as it is reported.
    called: bool,
}

/// The settings that leave a thread no tools but ours. Without an environment Codex refuses to run
/// its own, but newer versions offer them to the model all the same.
fn no_tools(config: &Value) -> Value {
    let servers = config["mcp_servers"].as_object().into_iter().flatten();
    let off = servers.map(|(name, _)| (name.clone(), json!({ "enabled": false })));
    let features = [
        "apps",
        "goals",
        "image_generation",
        "multi_agent",
        "plugins",
        "shell_tool",
        "unified_exec",
        "view_image",
    ];
    json!({
        "web_search": "disabled",
        // What a Bot goes by is told. A file in its folder is not read as well.
        "project_doc_max_bytes": 0,
        "tools": { "experimental_request_user_input": { "enabled": false } },
        "mcp_servers": off.collect::<serde_json::Map<_, _>>(),
        "features": features.map(|name| (name.to_owned(), json!(false)))
            .into_iter().collect::<serde_json::Map<_, _>>(),
    })
}

/// A reply as JSON, also when it drifted from the pinned schema.
fn reply<T: serde::Serialize>(response: Result<T, ClientError>) -> Result<Value, String> {
    match response {
        Ok(response) => Ok(serde_json::to_value(response).unwrap_or_default()),
        Err(ClientError::ResponseDecode { raw_result, .. }) => Ok(raw_result),
        Err(e) => Err(e.to_string()),
    }
}

/// The address that a thread sends to if that is not the usual one of OpenAI, as the user's settings
/// for this folder have it, and the usual one.
fn address(config: &Value, provider: &Value, plan: bool) -> (Option<String>, Option<&'static str>) {
    let base = |url: &Value| {
        let url = url.as_str().map(|url| url.trim_end_matches('/'));
        url.filter(|url| !url.is_empty()).map(str::to_owned)
    };
    match provider.as_str() {
        Some("openai") => (
            base(&config["openai_base_url"]),
            Some(match plan {
                true => "https://chatgpt.com/backend-api/codex",
                false => "https://api.openai.com/v1",
            }),
        ),
        Some(name) => (base(&config["model_providers"][name]["base_url"]), None),
        None => (None, None),
    }
}

/// Whose thread this is, and what answers in it.
async fn about(connection: &Connection, thread: &Value, cwd: &std::path::Path) -> Opened {
    let asked = connection.raw_request("account/read", Some(json!({ "refreshToken": false })));
    let read = asked.await.unwrap_or_default();
    let asked = json!({ "cwd": cwd, "includeLayers": false });
    let config = connection.raw_request("config/read", Some(asked)).await;
    let who = [&read["userId"], &read["account"]["email"]];
    let known = who.iter().any(|id| id.is_string());
    let provider = &thread["modelProvider"];
    let plan = read["account"]["type"] == "chatgpt";
    // Without the settings nobody knows, whatever is usual.
    let (own, usual) = match &config {
        Ok(config) => address(&config["config"], provider, plan),
        Err(_) => (None, None),
    };
    let whose = match &own {
        Some(own) => json!(["codex", who, provider, own]),
        None => json!(["codex", who, provider]),
    };
    Opened {
        resumed: false,
        account_ref: known.then(|| account(&whose)).flatten(),
        endpoint: own.or(usual.map(str::to_owned)),
        who: known.then(|| account(&json!(["codex", who]))).flatten(),
        model: thread["model"].as_str().map(str::to_owned),
        injects: true,
        // Another provider, such as a gateway, is not paid for by the plan.
        subscription: plan && provider == "openai",
        rollover: false,
    }
}

/// Codex takes any word for the effort and says it back, so its own list of models has to have it.
async fn takes_effort(
    connection: &Connection,
    thread: &Value,
    spec: &TurnSpec,
) -> Result<(), (NotSent, io::Error)> {
    let Some(asked) = &spec.effort else {
        return Ok(());
    };
    let model = thread["model"].as_str().unwrap_or_default();
    let mut cursor = Value::Null;
    loop {
        let page = json!({ "cursor": cursor, "includeHidden": true });
        let page = connection.raw_request("model/list", Some(page)).await;
        let page = page.map_err(unavailable)?;
        let mut listed = page["data"].as_array().into_iter().flatten();
        if let Some(found) = listed.find(|one| one["model"] == model) {
            let takes = found["supportedReasoningEfforts"].as_array().into_iter();
            let takes: Vec<_> = takes
                .flatten()
                .filter_map(|one| one["reasoningEffort"].as_str())
                .collect();
            return match takes.contains(&asked.as_str()) {
                true => Ok(()),
                false => Err(super::no_effort(
                    asked,
                    format!("`{model}` takes only {}", takes.join(", ")),
                )),
            };
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            let why = format!("Codex does not say what `{model}` takes");
            return Err(super::no_effort(asked, why));
        }
    }
}

fn params<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, (NotSent, io::Error)> {
    serde_json::from_value(v).map_err(unavailable)
}

/// On Windows, Codex says nothing when it has no sandbox: it only reads then, and runs without one
/// what is allowed. So nothing begins before it says that the sandbox is ready.
async fn guarded(connection: &Connection) -> Result<(), (NotSent, io::Error)> {
    let asked = connection.raw_request("windowsSandbox/readiness", None);
    let status = asked.await.map_err(unavailable)?["status"].take();
    match status == "ready" {
        true => Ok(()),
        false => Err(unavailable(format!(
            "Codex's own sandbox is not ready on this machine; Codex says {status}"
        ))),
    }
}

/// Whether it is the user who approves in a thread, or nobody where Sei asked for that. An
/// organization's rules for Codex go before what Sei asked for, and an answer that does not say
/// counts as something else.
fn asks_user(thread: &Value, asks: &str) -> Result<(), (NotSent, io::Error)> {
    let (what, got, wanted) = match asks {
        "never" => ("when it asks", &thread["approvalPolicy"], asks),
        _ => ("who approves", &thread["approvalsReviewer"], "user"),
    };
    match got == wanted {
        true => Ok(()),
        false => Err(unavailable(format!(
            "Codex runs this thread in another way than Sei asked for, so nothing was sent: {what} is \
             {got} and not {wanted}"
        ))),
    }
}

/// Whether a thread got what it was asked for and no more: the user's own settings, and what a
/// resumed thread had before, can add to it. What Codex does not say counts as wrong.
fn is_held(
    given: &Rights,
    spec: &TurnSpec,
    asks: &str,
    sandbox: &str,
) -> Result<(), (NotSent, io::Error)> {
    let wrong = |what: &str, got: &Value| {
        Err(unavailable(format!(
            "Codex gives this thread other rights than Sei asked for, so nothing was sent: {what} is \
             {got}"
        )))
    };
    let id = |dir: &PathBuf| sei_os::fs::id(dir).map_err(unavailable);
    let at = id(&spec.cwd)?;
    let also = spec.also.iter().map(id).collect::<Result<Vec<_>, _>>()?;
    let found = |path: &Value| sei_os::fs::id(Path::new(path.as_str()?)).ok();
    let is_here = |path: &Value| found(path).is_some_and(|id| id == at);
    let known = |path: &Value| found(path).is_some_and(|id| id == at || also.contains(&id));
    let only_here = |all: &Value| all.as_array().is_some_and(|all| all.iter().all(known));
    let held = &given.sandbox;
    let kind = match sandbox {
        "read-only" => "readOnly",
        _ => "workspaceWrite",
    };
    if held["type"] != kind {
        return wrong("its sandbox", &held["type"]);
    }
    if kind == "workspaceWrite" && !only_here(&held["writableRoots"]) {
        return wrong(
            "where it may write besides the project",
            &held["writableRoots"],
        );
    }
    // The user may have opened the network for a Session, never for a Bot.
    if spec.delegates && held["networkAccess"] != false {
        return wrong("its network", &held["networkAccess"]);
    }
    if !is_here(&given.cwd) {
        return wrong("its folder", &given.cwd);
    }
    if !only_here(&given.runtime_workspace_roots) {
        return wrong("its folders", &given.runtime_workspace_roots);
    }
    if given.approval_policy != asks {
        return wrong("when it asks", &given.approval_policy);
    }
    Ok(())
}

impl Session {
    pub async fn open(
        child: tokio::process::Child,
        spec: &TurnSpec,
        approvals: Arc<Approvals>,
    ) -> Result<(Self, Opened), (NotSent, io::Error)> {
        let parts =
            ChildParts::from_child(child).ok_or_else(|| unavailable("codex stdio not piped"))?;
        let info = ClientInfo {
            name: "sei".into(),
            title: None,
            version: env!("CARGO_PKG_VERSION").into(),
        };
        // The connection drops this when it closes, and a dropped child is killed at once. Codex
        // needs the moment it is given to leave: only it can end its commands, each of which
        // has a process group of its own.
        let exit = tokio::spawn(parts.wait_exit);
        let (client, passed_on) = tokio::io::duplex(64 * 1024);
        let given = Given::default();
        let place = (spec.cwd.clone(), given.clone());
        tokio::spawn(offer(
            passed_on,
            parts.stdin,
            spec.tools(),
            spec.delegates,
            place,
        ));
        let stdout: Box<dyn AsyncRead + Send + Unpin> = match cfg!(windows) {
            true => {
                let (said, passed_on) = tokio::io::duplex(64 * 1024);
                tokio::spawn(listen(parts.stdout, passed_on, given.clone()));
                Box::new(said)
            }
            false => Box::new(parts.stdout),
        };
        let parts = ChildParts {
            stdin: client,
            stdout,
            stderr: parts.stderr,
            wait_exit: Box::pin(async move { exit.await? }),
        };
        let capabilities = InitializeCapabilities {
            // Codex takes tools of its host only from a client that says this.
            experimental_api: Some(true),
            ..InitializeCapabilities::default()
        };
        let connection = ConnectionBuilder::new(info, ServerRequestConfig::Handler(approvals))
            .capabilities(capabilities)
            .from_child_parts(parts)
            .await
            .map_err(unavailable)?;
        if cfg!(windows) {
            guarded(&connection).await?;
        }
        // In Sei's sandbox nothing is left to ask for, and another one does not start in it.
        let (asks, sandbox) = match spec.isolated() {
            _ if spec.delegates => ("never", "read-only"),
            true => ("never", "danger-full-access"),
            false => ("on-request", "workspace-write"),
        };
        // Without a reviewer, newer versions approve by themselves on the user's own login.
        let mut settings = json!({ "cwd": spec.cwd, "approvalPolicy": asks,
            "approvalsReviewer": "user", "sandbox": sandbox });
        if spec.instructions.is_some() || spec.delegates {
            // This setting replaces the user's own, so theirs goes first. When theirs cannot be
            // read, the turn does not run without them.
            let config = connection
                .raw_request(
                    "config/read",
                    Some(json!({ "cwd": spec.cwd, "includeLayers": false })),
                )
                .await
                .map_err(unavailable)?;
            let config = &config["config"];
            if let Some(extra) = &spec.instructions {
                let own = config["developer_instructions"].as_str();
                settings["developerInstructions"] = match own.filter(|own| !own.trim().is_empty()) {
                    Some(own) => json!(format!("{own}\n\n{extra}")),
                    None => json!(extra),
                };
            }
            if spec.delegates {
                let mut own = no_tools(config);
                // For a model that it does not know, Codex cuts the middle out of an answer above
                // 10,000 bytes. With this it is 40,000, as for the others.
                own["tool_output_token_limit"] = json!(10_000);
                settings["config"] = own;
            }
        }
        if spec.aside {
            settings["ephemeral"] = json!(true);
        }
        if let Some(model) = &spec.model {
            settings["model"] = json!(model);
        }
        if !spec.also.is_empty() && sandbox == "workspace-write" {
            settings["config"]["sandbox_workspace_write"] = json!({ "writable_roots": spec.also });
        }
        if let Some(effort) = &spec.effort {
            settings["config"]["model_reasoning_effort"] = json!(effort);
        }
        // A thread keeps the provider it was started with, unless told.
        if spec.model_proxy().is_some() {
            settings["modelProvider"] = json!(PROVIDER);
        }
        let Some(id) = &spec.resume_native_session_id else {
            let account = connection.subscribe_global();
            let started = connection.thread_start(params(settings)?).await;
            let started = started.map_err(unavailable)?;
            let thread = reply(started.response).unwrap_or_default();
            if cfg!(windows) {
                is_held(&given.lock().unwrap().said, spec, asks, sandbox)?;
            }
            asks_user(&thread, asks)?;
            takes_effort(&connection, &thread, spec).await?;
            let opened = about(&connection, &thread, &spec.cwd).await;
            return Ok((
                Self {
                    connection,
                    thread: started.handle,
                    steered: Vec::new(),
                    before: None,
                    account,
                    limits: Value::Null,
                    asked: Asked::default(),
                    delegates: spec.delegates,
                },
                opened,
            ));
        };
        settings["threadId"] = json!(id);
        let account = connection.subscribe_global();
        let resumed = connection
            .thread_resume(params(settings)?)
            .await
            .map_err(|e| match &e {
                // Only Codex's own word that the thread is missing ends it.
                ClientError::RpcRefusal { message, .. }
                    if ["no rollout found", "thread not found"]
                        .iter()
                        .any(|gone| message.to_lowercase().contains(gone)) =>
                {
                    (
                        NotSent::NativeSessionGone,
                        io::Error::other("Codex no longer has it"),
                    )
                }
                _ => unavailable(e),
            })?;
        // The same ID can hold another history: rolled back, or replaced. A compacted thread
        // still lists its turns.
        let history = reply(resumed.response);
        if let Some(last) = &spec.last_turn_id {
            let history = history.as_ref().map_err(|e| unavailable(e.clone()))?;
            let turns = history["thread"]["turns"].as_array();
            if !turns.is_some_and(|turns| turns.iter().any(|t| t["id"] == last.as_str())) {
                return Err((
                    NotSent::HistoryChanged,
                    io::Error::other("Codex's copy no longer holds this Session's last turn"),
                ));
            }
        }
        let history = history.unwrap_or_default();
        if cfg!(windows) {
            is_held(&given.lock().unwrap().said, spec, asks, sandbox)?;
        }
        asks_user(&history, asks)?;
        takes_effort(&connection, &history, spec).await?;
        let opened = about(&connection, &history, &spec.cwd).await;
        Ok((
            Self {
                connection,
                thread: resumed.handle,
                steered: Vec::new(),
                before: None,
                account,
                limits: Value::Null,
                asked: Asked::default(),
                delegates: spec.delegates,
            },
            opened,
        ))
    }

    /// Codex adds these to what the model sees, without a turn.
    pub async fn inject(&self, said: &[Said]) -> HandoverState {
        let items: Vec<Value> = said
            .iter()
            .map(|said| {
                let kind = match said.role.as_str() {
                    "assistant" => "output_text",
                    _ => "input_text",
                };
                json!({ "type": "message", "role": said.role,
                    "content": [{ "type": kind, "text": said.text }] })
            })
            .collect();
        let params = json!({ "threadId": self.thread.thread_id(), "items": items });
        let taken = self
            .connection
            .raw_request("thread/inject_items", Some(params));
        match taken.await {
            Ok(_) => HandoverState::Delivered,
            // An older Codex does not know the method. Any other refusal says less.
            Err(ClientError::PreSend { .. } | ClientError::UnsupportedMethod { .. }) => {
                HandoverState::Unsent
            }
            Err(_) => HandoverState::Unknown,
        }
    }

    pub fn native_session_id(&self) -> &str {
        self.thread.thread_id()
    }

    pub async fn send(
        &mut self,
        prompt: &str,
        images: &[&super::Attached],
    ) -> Result<String, Undelivered> {
        self.before = None;
        self.notices();
        self.asked = Asked::default();
        let mut params = json!({ "threadId": self.thread.thread_id(),
            "input": [{ "type": "text", "text": prompt }] });
        for image in images {
            let url = format!("data:{};base64,{}", image.media_type, image.data);
            let input = params["input"].as_array_mut().expect("just made");
            input.push(json!({ "type": "image", "url": url }));
        }
        if self.delegates {
            // Every time, because a resumed thread gets its environment back.
            params["environments"] = json!([]);
        }
        // Raw, so a reply that drifted from the pinned schema still yields the turn ID.
        let started = self
            .connection
            .raw_request("turn/start", Some(params))
            .await
            .map_err(|e| match e {
                ClientError::RpcRefusal { message, .. } => {
                    Undelivered::NotSent(format!("Codex refused the prompt: {message}"))
                }
                ClientError::PreSend { .. } | ClientError::UnsupportedMethod { .. } => {
                    Undelivered::NotSent(e.to_string())
                }
                _ => Undelivered::Unknown(format!(
                    "Codex may have taken the prompt but did not confirm it; it was not sent \
                     again: {e}"
                )),
            })?;
        match started["turn"]["id"].as_str() {
            Some(id) if !id.is_empty() => Ok(id.to_owned()),
            _ => Err(Undelivered::Unknown(
                "Codex took the prompt without naming its turn, so its end cannot be told".into(),
            )),
        }
    }

    /// Codex refuses this unless `turn` is the one that runs. It names the guidance again,
    /// under the same ID, once it is part of the turn's input.
    pub fn steer(&mut self, turn: &str, guidance: &Guidance) -> Boxed<Result<(), Undelivered>> {
        self.steered.push(guidance.item.clone());
        let connection = self.connection.clone();
        let params = json!({ "threadId": self.thread.thread_id(), "expectedTurnId": turn,
            "clientUserMessageId": guidance.item,
            "input": [{ "type": "text", "text": guidance.text }] });
        let turn = turn.to_owned();
        Box::pin(async move {
            let taken = connection.raw_request("turn/steer", Some(params)).await;
            match taken {
                Ok(taken) if taken["turnId"] == turn.as_str() => Ok(()),
                Ok(_) => Err(Undelivered::Unknown(
                    "Codex answered for another turn, so where the guidance went is unknown".into(),
                )),
                Err(ClientError::RpcRefusal { message, .. }) => Err(Undelivered::NotSent(format!(
                    "Codex refused the guidance: {message}"
                ))),
                Err(e @ (ClientError::PreSend { .. } | ClientError::UnsupportedMethod { .. })) => {
                    Err(Undelivered::NotSent(e.to_string()))
                }
                Err(e) => Err(Undelivered::Unknown(format!(
                    "Codex may have taken the guidance but did not confirm it; it was not sent \
                     again: {e}"
                ))),
            }
        })
    }

    pub async fn next(&mut self) -> Option<ThreadEnvelope> {
        self.thread.next_event().await
    }

    /// Payloads are read as JSON so a schema drift still settles the turn. Only a completed
    /// item becomes a fact, and only this turn's own end is its end.
    pub fn observe(
        &mut self,
        frame: ThreadEnvelope,
        capture: &mut Capture,
        outcome: Option<&mut TurnOutcome>,
    ) -> Option<TurnEnd> {
        let (method, params) = read(frame.event)?;
        let turn = &params["turn"];
        if let Some(subagent) = frame.subagent_thread_id {
            match method.as_str() {
                "turn/started" => {
                    capture.background(&subagent, PendingKind::Subagent, "a subagent");
                }
                "turn/completed" | "thread/closed" if capture.announced(&subagent) => {
                    match turn["status"].as_str() {
                        Some("completed") => {
                            capture.background_done(&subagent, "succeeded", "it completed", "");
                        }
                        Some("interrupted") => {
                            capture.background_done(&subagent, "interrupted", "it was stopped", "");
                        }
                        Some(_) => {
                            let why = turn["error"]["message"].as_str().unwrap_or("it failed");
                            capture.background_done(&subagent, "failed", why, "");
                        }
                        None => capture.background_lost(&subagent),
                    }
                }
                "turn/completed" | "thread/closed" => capture.forget(&subagent),
                _ => {}
            }
            return None;
        }
        let item = &params["item"];
        let id = item["id"].as_str().unwrap_or_default();
        // A command from an earlier turn ended, whatever runs now.
        if method == "item/completed" && capture.runs_on(id) {
            let Done {
                output,
                failed,
                exit_code,
            } = command(item);
            let reason = match exit_code {
                Some(code) => format!("finished after its turn ended, with exit code {code}"),
                None => "finished after its turn ended".into(),
            };
            let end = if failed { "failed" } else { "succeeded" };
            capture.background_done(id, end, &reason, output);
            return None;
        }
        let outcome = outcome?;
        // Late frames of another turn say nothing about this one.
        let of = params["turnId"].as_str().or(turn["id"].as_str());
        if of != outcome.turn_id.as_deref() {
            return None;
        }
        capture.turn_id.clone_from(&outcome.turn_id);
        let notices = self.notices();
        let tokens = params["tokenUsage"]["total"]["totalTokens"].as_u64();
        let answers = match self.asked.tokens {
            // A repeated report is no other answer.
            before if tokens.is_some() && tokens != before => {
                if before.is_none() {
                    self.asked.done = 0;
                }
                self.asked.tokens = tokens;
                1
            }
            None => notices,
            Some(_) => 0,
        };
        if answers > 0 {
            self.asked.done += answers;
            capture.rounds = self.asked.done + u32::from(std::mem::take(&mut self.asked.called));
        }
        let kind = item["type"].as_str().unwrap_or_default();
        self.asked.called |=
            kind.ends_with("Call") || matches!(kind, "commandExecution" | "fileChange");
        match (method.as_str(), item["type"].as_str()) {
            ("item/agentMessage/delta", _) => capture.delta(
                params["itemId"].as_str().unwrap_or_default(),
                params["delta"].as_str().unwrap_or_default(),
            ),
            ("item/started", Some("commandExecution")) => {
                capture.tool(id, "shell", &json!({ "command": item["command"] }));
            }
            ("item/started" | "item/completed", Some("userMessage")) => {
                let given = |known: &String| item["clientId"] == known.as_str();
                if let Some(at) = self.steered.iter().position(given) {
                    capture.read_guidance(self.steered.remove(at));
                }
            }
            ("item/completed", Some("agentMessage")) => {
                let text = item["text"].as_str().unwrap_or_default();
                capture.message(id, text, Some(outcome));
            }
            ("item/completed", Some("commandExecution")) => {
                // Reported only when done.
                if !capture.knows(id) {
                    capture.tool(id, "shell", &json!({ "command": item["command"] }));
                }
                if let Some((_, input)) = capture.tool_done(id, &command(item)) {
                    let command = input["command"].as_str().unwrap_or_default();
                    outcome.observed_tools.push(command.to_owned());
                }
            }
            ("item/started", Some("dynamicToolCall")) => {
                let tool = item["tool"].as_str().unwrap_or("an unnamed tool");
                capture.tool(id, tool, &item["arguments"]);
            }
            ("item/completed", Some("dynamicToolCall")) => {
                let parts = item["contentItems"].as_array().into_iter().flatten();
                let said: Vec<_> = parts.filter_map(|part| part["text"].as_str()).collect();
                let done = Done {
                    output: &said.join("\n"),
                    failed: item["success"] == false,
                    exit_code: None,
                };
                capture.tool_done(id, &done);
            }
            ("item/completed", Some("contextCompaction")) => capture.compacted("codex"),
            ("item/completed", Some("fileChange")) => outcome.changed_files.extend(
                item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["path"].as_str().map(str::to_owned)),
            ),
            // Codex's own retry of a model request. Nothing is sent again from here.
            ("error", _) if params["willRetry"] == true => {
                let what = params["error"]["message"].as_str().unwrap_or("an error");
                capture.progress(&format!("Codex is retrying: {what}"));
            }
            // Counted over the whole thread; before this turn there was what is not its own.
            ("thread/tokenUsage/updated", _) => {
                let used = &params["tokenUsage"];
                let (total, last) = (&used["total"], &used["last"]);
                let before = self.before.get_or_insert_with(|| {
                    COUNTS.map(|key| Some(total[key].as_u64()?.saturating_sub(last[key].as_u64()?)))
                });
                let turn = |n: usize| total[COUNTS[n]].as_u64()?.checked_sub(before[n]?);
                capture.usage.input_tokens = turn(0);
                capture.usage.cached_tokens = turn(1);
                capture.usage.output_tokens = turn(2);
                capture.usage.context_tokens = last["totalTokens"].as_u64();
                capture.usage.context_window = used["modelContextWindow"].as_u64();
            }
            ("turn/completed", _) => {
                capture.cause = cause(&turn["error"]);
                capture.retry_at = self.limited_until();
                capture.windows = self.windows();
                return Some(match turn["status"].as_str() {
                    Some("completed") => {
                        capture.leave_running();
                        TurnEnd::Completed
                    }
                    Some("interrupted") => TurnEnd::Interrupted,
                    Some("failed") => TurnEnd::Failed {
                        reason: capture
                            .redactor
                            .all(
                                turn["error"]["message"]
                                    .as_str()
                                    .unwrap_or("the turn failed"),
                            )
                            .text,
                    },
                    other => TurnEnd::Unknown {
                        reason: format!("Codex ended the turn as {other:?}"),
                    },
                });
            }
            _ => {}
        }
        None
    }

    /// Read what came about the account's limits, and say how often something did.
    fn notices(&mut self) -> u32 {
        use tokio::sync::broadcast::error::TryRecvError;
        let mut notices = 0;
        loop {
            match self.account.try_recv() {
                Ok(InboundNotification::Typed(said)) => {
                    if let Notification::AccountRateLimitsUpdated(now) = *said {
                        self.limits = serde_json::to_value(now).unwrap_or_default();
                        notices += 1;
                    }
                }
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(_) => return notices,
            }
        }
    }

    fn windows(&self) -> Vec<Window> {
        let limits = &self.limits["rateLimits"];
        // `codex` is what all models share.
        let model = (limits["limitId"].as_str()).filter(|id| *id != "codex");
        (["primary", "secondary"].iter())
            .filter_map(|window| {
                let window = &limits[window];
                Some(Window {
                    name: match window["windowDurationMins"].as_u64() {
                        Some(minutes) if minutes % 1440 == 0 => format!("{} days", minutes / 1440),
                        Some(minutes) => format!("{} hours", minutes.div_ceil(60)),
                        None => "allowance".into(),
                    },
                    used_percent: u32::try_from(window["usedPercent"].as_i64()?).ok()?,
                    until: window["resetsAt"].as_i64()?,
                    model: model.map(str::to_owned),
                })
            })
            .collect()
    }

    /// When the last of the limits the account has reached is over, as far as it was told.
    fn limited_until(&mut self) -> Option<i64> {
        self.notices();
        let limits = &self.limits["rateLimits"];
        ["primary", "secondary"]
            .iter()
            .map(|window| &limits[window])
            .filter(|window| {
                window["usedPercent"]
                    .as_i64()
                    .is_some_and(|used| used >= 100)
            })
            .filter_map(|window| window["resetsAt"].as_i64())
            .max()
    }

    pub fn interrupt(&self, turn: &str) -> Boxed<()> {
        let connection = self.connection.clone();
        let params = json!({ "threadId": self.thread.thread_id(), "turnId": turn });
        let thread = json!({ "threadId": self.thread.thread_id() });
        Box::pin(async move {
            let _ = connection.raw_request("turn/interrupt", Some(params)).await;
            // It leaves commands running that it had put in the background, and says it stopped.
            let _ = connection
                .raw_request("thread/backgroundTerminals/clean", Some(thread))
                .await;
        })
    }
}

const COUNTS: [&str; 3] = ["inputTokens", "cachedInputTokens", "outputTokens"];

/// Codex names most causes; an answer cut off at the output limit only in its message.
fn cause(error: &Value) -> Option<Cause> {
    let info = &error["codexErrorInfo"];
    let status = info
        .as_object()
        .and_then(|kinds| kinds.values().next())
        .and_then(|about| about["httpStatusCode"].as_u64());
    match (info.as_str(), status) {
        (Some("contextWindowExceeded"), _) => Some(Cause::ContextFull),
        (Some("rateLimitExceeded"), _) => Some(Cause::RateLimited),
        (Some("unauthorized"), _) => Some(Cause::NotSignedIn),
        (Some(limit), _) if limit.ends_with("LimitExceeded") => Some(Cause::QuotaUsedUp),
        (Some("sessionBudgetExceeded"), _) => Some(Cause::QuotaUsedUp),
        (
            Some(
                "serverOverloaded"
                | "internalServerError"
                | "flexUnavailable"
                | "policyCapacityUnavailable",
            ),
            _,
        ) => Some(Cause::ServiceDown),
        (Some("other"), _) => (error["message"].as_str())
            .is_some_and(|why| why.ends_with("reason: max_output_tokens"))
            .then_some(Cause::OutputCut),
        (None, Some(status)) => by_status(status),
        // It never got an answer, or lost it on the way.
        (None, None) if info.is_object() => ["httpConnectionFailed", "responseStream"]
            .iter()
            .any(|kind| {
                info.as_object()
                    .is_some_and(|k| k.keys().any(|k| k.starts_with(kind)))
            })
            .then_some(Cause::ServiceDown),
        _ => None,
    }
}

/// How a finished command went.
fn command(item: &Value) -> Done<'_> {
    let exit_code = item["exitCode"].as_i64();
    Done {
        output: item["aggregatedOutput"].as_str().unwrap_or_default(),
        failed: exit_code.is_some_and(|c| c != 0) || item["status"] == "failed",
        exit_code,
    }
}

/// A notification as its method and JSON payload, so a schema drift still settles a turn.
fn read(event: InboundNotification) -> Option<(String, Value)> {
    let (method, params) = match event {
        InboundNotification::Typed(typed) => match *typed {
            Notification::ItemStarted(n) => ("item/started", serde_json::to_value(n)),
            Notification::ItemCompleted(n) => ("item/completed", serde_json::to_value(n)),
            Notification::AgentMessageDelta(n) => {
                ("item/agentMessage/delta", serde_json::to_value(n))
            }
            Notification::Error(n) => ("error", serde_json::to_value(n)),
            Notification::ThreadTokenUsageUpdated(n) => {
                ("thread/tokenUsage/updated", serde_json::to_value(n))
            }
            Notification::TurnStarted(n) => ("turn/started", serde_json::to_value(n)),
            Notification::TurnCompleted(n) => ("turn/completed", serde_json::to_value(n)),
            Notification::ThreadClosed(n) => ("thread/closed", serde_json::to_value(n)),
            _ => return None,
        },
        InboundNotification::MalformedKnown {
            method, raw_params, ..
        }
        | InboundNotification::Unknown { method, raw_params } => {
            return Some((method, raw_params.unwrap_or_default()));
        }
        _ => return None,
    };
    Some((method.to_owned(), params.unwrap_or_default()))
}

/// The call, when it is for a tool of ours. Any other has no one to answer it.
fn own_tool(request: &InboundServerRequest) -> Option<Value> {
    let params = match request {
        InboundServerRequest::Typed(typed) => match &**typed {
            ServerRequest::ItemToolCall(call) => serde_json::to_value(call).ok()?,
            _ => return None,
        },
        InboundServerRequest::MalformedKnown {
            method, raw_params, ..
        }
        | InboundServerRequest::Unknown {
            method, raw_params, ..
        } if method == "item/tool/call" => raw_params.clone()?,
        _ => return None,
    };
    diary::ours(params["tool"].as_str()?).then_some(params)
}

impl ServerRequestHandler for Approvals {
    fn handle(
        &self,
        context: ServerRequestContext,
        request: InboundServerRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value, JsonRpcErrorData>> + Send + '_>> {
        let subagent = context.subagent_thread_id.is_some();
        if let Some(params) = own_tool(&request) {
            let tool = params["tool"].as_str().unwrap_or_default();
            let turn = params["turnId"].as_str().filter(|_| !subagent);
            let answer = self.look_up(tool, params["arguments"].clone(), turn);
            return Box::pin(async move {
                let answer = answer.await;
                let success = answer.is_ok();
                let text = answer.unwrap_or_else(|why| why);
                Ok(
                    json!({ "contentItems": [{ "type": "inputText", "text": text }],
                    "success": success }),
                )
            });
        }
        let path = |asked: Option<PathBuf>| asked.unwrap_or_else(|| self.cwd.clone());
        let answer = match &request {
            InboundServerRequest::Typed(typed) => match &**typed {
                ServerRequest::CmdExecApproval(r) => {
                    let path = path(r.cwd.as_ref().map(|c| PathBuf::from(&c.0)));
                    let command = r.command.as_deref().unwrap_or("a command");
                    let what = || format!("run `{command}` in {}", path.display());
                    // All but what differs each time the same command is asked for.
                    let exact = || {
                        r.command.as_ref()?;
                        let mut params = serde_json::to_value(r).ok()?;
                        let fields = params.as_object_mut()?;
                        for own in [
                            "threadId",
                            "turnId",
                            "itemId",
                            "approvalId",
                            "reason",
                            "startedAtMs",
                            "availableDecisions",
                        ] {
                            fields.remove(own);
                        }
                        Some(("command".into(), params))
                    };
                    Some(self.ask_for(
                        Some((&path, Access::Write)),
                        subagent,
                        Some(&r.turn_id),
                        what,
                        exact,
                    ))
                }
                // It does not say what it would write, so it can only be refused.
                ServerRequest::FileChangeApproval(r) => {
                    let path = path(r.grant_root.as_ref().map(PathBuf::from));
                    let what = || format!("write files in {}", path.display());
                    Some(self.ask(
                        Some((&path, Access::Write)),
                        subagent,
                        Some(&r.turn_id),
                        what,
                    ))
                }
                ServerRequest::ToolRequestUserInput(r) => {
                    self.question(subagent, Some(&r.turn_id), &json!(r.questions));
                    None
                }
                // No grant covers extra permissions or tool calls.
                other => {
                    self.ask(None, subagent, None, || other.method().to_owned());
                    None
                }
            },
            InboundServerRequest::MalformedKnown { method, .. }
            | InboundServerRequest::Unknown { method, .. } => {
                self.ask(None, subagent, None, || method.clone());
                None
            }
            _ => {
                self.ask(None, subagent, None, || {
                    "an unrecognized request".to_owned()
                });
                None
            }
        };
        Box::pin(async move {
            match answer {
                Some(true) => Ok(json!({ "decision": "accept" })),
                Some(false) => Ok(json!({ "decision": "decline" })),
                None => Err(JsonRpcErrorData {
                    code: -32601,
                    message: "not authorized".into(),
                    data: None,
                }),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is passed on of a message of that length.
    async fn passed_on(length: usize, end: &'static [u8]) -> (io::Result<()>, usize) {
        let (client, mut passed_on) = tokio::io::duplex(1 << 20);
        let codex = tokio::io::repeat(b'x').take(length as u64).chain(end);
        let mut rest = Vec::new();
        let heard = listen(codex, client, Given::default());
        let (heard, read) = tokio::join!(heard, passed_on.read_to_end(&mut rest));
        read.unwrap();
        (heard, rest.len())
    }

    #[tokio::test]
    async fn a_message_that_is_too_long_is_neither_kept_nor_passed_on() {
        let (heard, passed) = passed_on(MAX_FRAME, b"\n").await;
        assert!(heard.is_ok());
        assert_eq!(passed, MAX_FRAME + 1);
        for (more, end) in [(1, &b"\n"[..]), (4096, b"")] {
            let (heard, passed) = passed_on(MAX_FRAME + more, end).await;
            assert!(heard.is_err());
            assert_eq!(passed, 0);
        }
    }
}
