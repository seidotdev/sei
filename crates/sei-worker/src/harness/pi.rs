//! Pi over its JSONL RPC. Pi runs tools with the full rights of its process and asks nobody, so
//! outside a sandbox it gets no tool of its own: [`GATE`] is the only extension loaded, and the
//! tools it adds hand every call to this Worker. In a sandbox its own tools are free, and the gate
//! leads it to its model. Whether the tools are the expected ones is checked before each prompt.
use super::{
    Approvals, Boxed, NotSent, TurnEnd, TurnOutcome, TurnSpec, Undelivered,
    capture::{Capture, Done},
    diary,
    lines::{Lines, feed},
    unavailable,
};
use crate::files::{self, Refused, Workspace};
use sei_types::{
    policy::ModelApi,
    store::{Cause, Opened, Usage},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    process::Child,
    sync::{mpsc, oneshot},
};

const GATE: &str = include_str!("pi-gate.js");
const TOOLS: [&str; 13] = [
    "sei_read",
    "sei_list",
    "sei_write",
    "sei_edit",
    "sei_diary_read",
    "sei_diary_event_payload",
    "sei_session_message",
    "sei_reply",
    "sei_find_results",
    "sei_library",
    "sei_share_finding",
    "sei_delegate",
    "sei_project_notes",
];
const SANDBOXED: [&str; 16] = [
    "read",
    "bash",
    "edit",
    "write",
    "grep",
    "find",
    "ls",
    "sei_diary_read",
    "sei_diary_event_payload",
    "sei_session_message",
    "sei_reply",
    "sei_find_results",
    "sei_library",
    "sei_share_finding",
    "sei_delegate",
    "sei_project_notes",
];

/// All the tools a turn like this has.
fn tools(spec: &TurnSpec) -> &'static [&'static str] {
    match spec.isolated() {
        true => &SANDBOXED,
        false => &TOOLS,
    }
}

/// Pi's name for a provider that speaks this. Its models stay the ones Pi knows of.
fn provider(api: ModelApi) -> &'static str {
    match api {
        ModelApi::Messages => "anthropic",
        ModelApi::Responses => "openai",
    }
}
/// Longest Pi may take to answer a question that needs no model.
const ANSWER: Duration = Duration::from_secs(60);

/// The files Pi is started with, in a folder only this user can open. Removed with it.
pub struct Setup(PathBuf);

impl Setup {
    pub fn new(spec: &TurnSpec) -> io::Result<Self> {
        let of =
            |name: &str| (spec.env.iter()).find_map(|(k, v)| (k == name).then(|| Path::new(v)));
        let folder = of("TMPDIR").map_or_else(std::env::temp_dir, Path::to_owned);
        let setup = Self(folder.join(format!("pi-{}", uuid::Uuid::new_v4())));
        sei_os::fs::folder(&setup.0)?;
        let tools = diary::tools(false, false).into_iter().map(|tool| {
            let made = json!({ "description": tool.description,
                "properties": tool.schema["properties"], "required": tool.schema["required"] });
            (tool.name.to_owned(), made)
        });
        let tools = Value::Object(tools.into_iter().collect());
        let isolated = spec.isolated();
        let model =
            (spec.model_proxy()).map(|m| json!({ "provider": provider(m.api), "url": m.url }));
        let model = json!(model);
        let given =
            format!("const DIARY = {tools}, SANDBOX = {isolated}, MODEL = {model};\n{GATE}");
        fs::write(setup.gate(), given)?;
        // Pi would follow a link out of the workspace, so it does not look for these itself.
        let mut told = Vec::new();
        if let Some(home) = of("HOME").filter(|_| !isolated) {
            told.extend(fs::read_to_string(home.join(".pi/agent/AGENTS.md")).ok());
        }
        let workspace = Workspace::open(&spec.cwd)?;
        let project = |name| {
            let text = workspace.call("sei_read", &json!({ "path": name })).ok();
            text.filter(|text| !text.trim().is_empty())
        };
        told.extend(project("AGENTS.md").or_else(|| project("CLAUDE.md")));
        told.extend(spec.instructions.clone());
        if !isolated {
            told.push(
                "There is no shell here: commands, builds and tests cannot be run. Say so when \
                 the work needs one."
                    .into(),
            );
        }
        fs::write(setup.0.join("instructions.md"), told.join("\n\n"))?;
        Ok(setup)
    }

    fn gate(&self) -> PathBuf {
        self.0.join("sei-gate.js")
    }

    /// Nothing the user or the repository has set up for Pi is loaded, except the user's
    /// providers and models.
    pub fn arguments(&self, thread: &str, spec: &TurnSpec) -> super::Program {
        let mut args: Vec<String> = [
            "--mode",
            "rpc",
            "--offline",
            "--no-approve",
            "--no-extensions",
            "--no-mcp",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--tools",
            &tools(spec).join(","),
            "--extension",
            &self.gate().display().to_string(),
            "--append-system-prompt",
            &self.0.join("instructions.md").display().to_string(),
            // Creates the session when there is none, which `open` notices.
            "--session-id",
            thread,
        ]
        .map(String::from)
        .into();
        // Its loader would keep a copy of the gate for every folder it was started from.
        let mut env = vec![("JITI_FS_CACHE".into(), "false".into())];
        if let Some(model) = spec.model_proxy() {
            args.extend(["--provider".into(), provider(model.api).into()]);
            env.push((super::TOKEN.into(), model.token.into()));
        }
        if !spec.isolated() {
            args.push("--no-builtin-tools".into());
        }
        let model = spec
            .model
            .iter()
            .flat_map(|m| ["--model".into(), m.clone()]);
        args.extend(model);
        args.extend((spec.effort.iter()).flat_map(|e| ["--thinking".into(), e.clone()]));
        (args, env)
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Who waits for which response; `None` once Pi's output has ended.
type Waiting = Arc<Mutex<Option<HashMap<String, oneshot::Sender<Value>>>>>;

/// Commands to Pi. A response belongs to the command whose ID it names and to no other.
#[derive(Clone)]
struct Commands {
    input: mpsc::UnboundedSender<Vec<u8>>,
    waiting: Waiting,
    count: Arc<AtomicU64>,
}

impl Commands {
    fn write(&self, line: &Value) {
        let _ = self.input.send(format!("{line}\n").into_bytes());
    }

    /// Send a command and return its ID.
    fn send(&self, mut command: Value, waits: Option<oneshot::Sender<Value>>) -> String {
        let id = format!("sei-{}", self.count.fetch_add(1, Ordering::Relaxed));
        command["id"] = json!(id);
        // Once Pi is gone nothing is kept, so whoever waits learns it at once.
        if let (Some(waiting), Some(waits)) = (self.waiting.lock().unwrap().as_mut(), waits) {
            waiting.insert(id.clone(), waits);
        }
        self.write(&command);
        id
    }

    /// Ask something Pi answers without a model.
    async fn call(&self, command: Value) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        let id = self.send(command, Some(tx));
        let answer = tokio::time::timeout(ANSWER, rx).await;
        if let Some(waiting) = self.waiting.lock().unwrap().as_mut() {
            waiting.remove(&id);
        }
        let answer = answer
            .map_err(|_| "Pi did not answer in time")?
            .map_err(|_| "Pi was gone before it answered")?;
        match answer["success"] == true {
            true => Ok(answer["data"].clone()),
            false => Err(refusal(&answer)),
        }
    }
}

fn refusal(answer: &Value) -> String {
    let why = answer["error"].as_str().unwrap_or("no reason given");
    format!("Pi refused: {why}")
}

/// Sort Pi's output into awaited answers and all other frames. Anything that is not one whole JSON record ends
/// it: what came before and after could then no longer be told apart.
async fn read(mut lines: Lines, commands: Commands, frames: mpsc::UnboundedSender<Value>) {
    while let Ok(Some(line)) = lines.next().await {
        let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
            break;
        };
        let id = frame["id"].as_str().filter(|_| frame["type"] == "response");
        let waits = id.and_then(|id| commands.waiting.lock().unwrap().as_mut()?.remove(id));
        match waits {
            Some(waits) => drop(waits.send(frame)),
            None if frames.send(frame).is_err() => break,
            None => {}
        }
    }
    *commands.waiting.lock().unwrap() = None;
}

pub struct Session {
    commands: Commands,
    frames: mpsc::UnboundedReceiver<Value>,
    thread: String,
    setup: Setup,
    workspace: Workspace,
    approvals: Arc<Approvals>,
    tools: &'static [&'static str],
    /// The turn being answered.
    turn: Option<String>,
    /// The command that carried its prompt.
    sent: String,
    /// How its latest answer ended; the turn ends with it when Pi settles.
    end: Option<TurnEnd>,
    window: Option<u64>,
    /// Answers seen, which names their text blocks.
    answers: u64,
    child: Option<Child>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            tokio::spawn(async move { child.wait().await });
        }
    }
}

impl Session {
    pub async fn open(
        mut child: Child,
        spec: &TurnSpec,
        thread: String,
        setup: Setup,
        approvals: Arc<Approvals>,
    ) -> Result<(Self, Opened), (NotSent, io::Error)> {
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(unavailable("pi stdio not piped"));
        };
        let (input, lines) = mpsc::unbounded_channel();
        tokio::spawn(feed(stdin, lines));
        // Read so it never blocks; it can quote anything, so it is not shown.
        tokio::spawn(async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await });
        let commands = Commands {
            input,
            waiting: Arc::new(Mutex::new(Some(HashMap::new()))),
            count: Arc::default(),
        };
        let (tx, frames) = mpsc::unbounded_channel();
        tokio::spawn(read(Lines::new(stdout), commands.clone(), tx));
        let mut session = Self {
            commands,
            frames,
            thread,
            setup,
            workspace: Workspace::open(&spec.cwd).map_err(unavailable)?,
            approvals,
            tools: tools(spec),
            turn: None,
            sent: String::new(),
            end: None,
            window: None,
            answers: 0,
            child: Some(child),
        };
        let state = session.ask(json!({ "type": "get_state" })).await?;
        if state["sessionId"] != session.thread {
            return Err(unavailable("Pi opened another session"));
        }
        // It takes the nearest one that the model has when it does not have the one it was told.
        if let Some(asked) = &spec.effort
            && state["thinkingLevel"] != asked.as_str()
        {
            let why = format!("Pi would use {} with this model", state["thinkingLevel"]);
            return Err(super::no_effort(asked, why));
        }
        session.window = state["model"]["contextWindow"].as_u64();
        if spec.resume_native_session_id.is_some() {
            let kept = session.ask(json!({ "type": "get_entries" })).await?;
            let turns = turns(&kept);
            if turns.is_empty() {
                let gone = io::Error::other("Pi no longer has it");
                return Err((NotSent::NativeSessionGone, gone));
            }
            let last = spec.last_turn_id.as_deref();
            if last.is_some_and(|last| !turns.contains(last)) {
                let lost = io::Error::other("its current branch lacks the last turn sent to it");
                return Err((NotSent::HistoryChanged, lost));
            }
        }
        // Pi does not say whose account a provider is used with.
        let opened = Opened {
            model: state["model"]["id"].as_str().map(str::to_owned),
            ..Opened::default()
        };
        Ok((session, opened))
    }

    async fn ask(&self, command: Value) -> Result<Value, (NotSent, io::Error)> {
        let answer = self.commands.call(command).await;
        answer.map_err(unavailable)
    }

    pub fn native_session_id(&self) -> &str {
        &self.thread
    }

    /// Whether our gate is in place and its tools are all there is. It also marks `turn` in
    /// Pi's session, by which a later resume knows it.
    async fn gated(&mut self, turn: &str) -> Result<(), String> {
        let gate = self.setup.gate();
        let ours = |thing: &Value| thing["path"].as_str().map(Path::new) == Some(&gate);
        // First of all: without the gate, its command would reach the model as a prompt.
        let listed = self.commands.call(json!({ "type": "get_commands" })).await;
        match listed?["commands"].as_array().map(Vec::as_slice) {
            Some([one]) if one["name"] == "sei-gate" && ours(&one["sourceInfo"]) => {}
            _ => return Err("its file gate is not loaded, or something else is".into()),
        }
        let asked = format!("/sei-gate {turn}");
        let asked = json!({ "type": "prompt", "message": asked });
        let handled = self.commands.call(asked).await;
        if handled?["disposition"] != "handled" {
            return Err("its file gate did not answer".into());
        }
        // The gate reports before Pi answers the command, so the report is here already.
        while let Ok(frame) = self.frames.try_recv() {
            let said = frame["message"]
                .as_str()
                .filter(|_| frame["method"] == "notify");
            let Some(report) = said.and_then(|s| serde_json::from_str::<Value>(s).ok()) else {
                continue;
            };
            if report["gate"] != turn {
                continue;
            }
            let all = report["tools"].as_array().map_or(&[][..], Vec::as_slice);
            let names = |list: &[Value], key: Option<&str>| -> HashSet<String> {
                let name = |t: &Value| key.map_or(t, |k| &t[k]).as_str().map(str::to_owned);
                list.iter().filter_map(name).collect()
            };
            let active = report["active"].as_array().map_or(&[][..], Vec::as_slice);
            let expected: HashSet<String> = self.tools.iter().map(|t| t.to_string()).collect();
            let its_own = |tool: &Value| {
                let name = tool["name"]
                    .as_str()
                    .filter(|name| !name.starts_with("sei_"));
                name.is_some_and(|name| tool["path"] == format!("builtin:{name}"))
            };
            let exact = names(all, Some("name")) == expected
                && names(active, None) == expected
                && all.len() == self.tools.len()
                && all.iter().all(|tool| ours(tool) || its_own(tool));
            return match exact {
                true => Ok(()),
                false => Err("its file gate found other tools than the ones it was given".into()),
            };
        }
        Err("its file gate did not report".into())
    }

    pub async fn send(
        &mut self,
        prompt: &str,
        images: &[&super::Attached],
    ) -> Result<String, Undelivered> {
        let turn = uuid::Uuid::new_v4().to_string();
        if let Err(why) = self.gated(&turn).await {
            return Err(Undelivered::NotSent(format!(
                "Pi was not given the prompt: {why}"
            )));
        }
        // Pi may summarize the conversation before it confirms, which takes as long as a model
        // does. So the confirmation is one of the turn's frames, and a cancel need not wait.
        let mut prompt = json!({ "type": "prompt", "message": prompt });
        if !images.is_empty() {
            let seen = images.iter().map(|image| {
                json!({ "type": "image", "data": image.data, "mimeType": image.media_type })
            });
            prompt["images"] = seen.collect();
        }
        self.sent = self.commands.send(prompt, None);
        self.turn = Some(turn.clone());
        self.end = None;
        Ok(turn)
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
        let kind = frame["type"].as_str().unwrap_or_default();
        // Between turns there is nothing to report, and `file` refuses everything.
        if self.turn.is_none() && kind != "extension_ui_request" {
            return None;
        }
        capture.turn_id.clone_from(&self.turn);
        match kind {
            "response" if frame["id"] == self.sent => {
                let why = match frame["data"]["disposition"].as_str() {
                    _ if frame["success"] != true => capture.redactor.all(&refusal(frame)).text,
                    Some("handled") => "Pi took the prompt for a command".into(),
                    _ => return None,
                };
                self.turn = None;
                if !self.approvals.running() {
                    return Some(TurnEnd::Interrupted);
                }
                if let Some(outcome) = outcome {
                    outcome.not_sent = Some(NotSent::Unavailable);
                }
                let reason = format!("nothing worked on the prompt: {why}");
                return Some(TurnEnd::Failed { reason });
            }
            // Sent just before each request.
            "turn_start" => capture.rounds += 1,
            "message_start" if frame["message"]["role"] == "assistant" => {
                self.answers += 1;
                capture.producer = producer(&frame["message"]);
            }
            "message_update" if frame["assistantMessageEvent"]["type"] == "text_delta" => {
                let event = &frame["assistantMessageEvent"];
                let text = event["delta"].as_str().unwrap_or_default();
                capture.delta(&self.block(&event["contentIndex"]), text);
            }
            "message_end" if frame["message"]["role"] == "assistant" => {
                self.answer(&frame["message"], capture, outcome);
            }
            "tool_execution_start" => {
                let name = frame["toolName"].as_str().unwrap_or("an unnamed tool");
                let id = frame["toolCallId"].as_str().unwrap_or_default();
                capture.tool(id, name, &frame["args"]);
                if !self.tools.contains(&name) {
                    let what = frame["args"]["command"].as_str();
                    self.refuse(what.map_or(format!("use {name}"), |c| format!("run `{c}`")));
                }
            }
            // Of a call that reached this Worker, the result is known already.
            "tool_execution_end" => {
                let id = frame["toolCallId"].as_str().unwrap_or_default();
                let its_own = |name: &&str| !name.starts_with("sei_") && self.tools.contains(name);
                if let (Some(name), Some(outcome)) =
                    (frame["toolName"].as_str().filter(its_own), outcome)
                {
                    outcome.observed_tools.push(name.to_owned());
                }
                let parts = frame["result"]["content"].as_array().into_iter().flatten();
                let output: Vec<_> = parts.filter_map(|p| p["text"].as_str()).collect();
                capture.tool_done(
                    id,
                    &Done {
                        output: &output.join("\n"),
                        failed: frame["isError"] == true,
                        exit_code: None,
                    },
                );
            }
            "extension_ui_request" => self.request(frame, capture, outcome),
            "extension_error" => self.refuse("go on after its file gate failed".into()),
            // Pi's own retry of a model request. Nothing is sent again from here.
            "auto_retry_start" => capture.progress(&format!(
                "Pi is retrying: {}, attempt {} of {}",
                frame["errorMessage"].as_str().unwrap_or("an error"),
                frame["attempt"],
                frame["maxAttempts"]
            )),
            "compaction_end" if !frame["result"].is_null() => {
                capture.compacted(match frame["reason"].as_str() {
                    Some("overflow") => "pi_overflow",
                    Some("manual") => "pi_manual",
                    _ => "pi_threshold",
                });
            }
            // Its own single try to make room did not help.
            "compaction_end" if frame["reason"] == "overflow" && frame["aborted"] != true => {
                let why = frame["errorMessage"].as_str().unwrap_or_default();
                if !why.starts_with("Truncated") {
                    capture.cause = Some(Cause::ContextFull);
                }
            }
            "agent_settled" => {
                self.turn = None;
                let end = self.end.take();
                return Some(match frame["aborted"] == true {
                    true => TurnEnd::Interrupted,
                    false => end.unwrap_or(TurnEnd::Failed {
                        reason: "Pi ended the turn without an answer".into(),
                    }),
                });
            }
            _ => {}
        }
        None
    }

    fn block(&self, index: &Value) -> String {
        let turn = self.turn.as_deref().unwrap_or_default();
        format!("{turn}:{}:{index}", self.answers)
    }

    /// One finished answer of the model; the turn goes on when it called tools.
    fn answer(
        &mut self,
        message: &Value,
        capture: &mut Capture,
        mut outcome: Option<&mut TurnOutcome>,
    ) {
        capture.producer = producer(message);
        self.used(&message["usage"], &mut capture.usage);
        capture.cause = (message["stopReason"] == "length").then_some(Cause::OutputCut);
        let content = message["content"].as_array().into_iter().flatten();
        for (index, part) in content.enumerate() {
            if let ("text", Some(text)) = (
                part["type"].as_str().unwrap_or_default(),
                part["text"].as_str(),
            ) {
                capture.message(&self.block(&json!(index)), text, outcome.as_deref_mut());
            }
        }
        let failed = |reason: &str| TurnEnd::Failed {
            reason: capture.redactor.all(reason).text,
        };
        self.end = Some(match message["stopReason"].as_str() {
            Some("stop" | "toolUse") => TurnEnd::Completed,
            Some("aborted") => TurnEnd::Interrupted,
            Some("length") => failed("the answer was cut off at the model's output limit"),
            _ => failed(
                message["errorMessage"]
                    .as_str()
                    .unwrap_or("the turn failed"),
            ),
        });
    }

    /// Add one answer. Pi reports zeros for what it does not know.
    fn used(&self, answer: &Value, turn: &mut Usage) {
        let n = |key: &str| answer[key].as_u64();
        let Some(all) = n("totalTokens").filter(|all| *all > 0) else {
            return;
        };
        let add = |sum: &mut Option<u64>, more: Option<u64>| {
            if let Some(more) = more {
                *sum = Some(sum.unwrap_or(0) + more);
            }
        };
        let sent = [n("input"), n("cacheRead"), n("cacheWrite")];
        add(&mut turn.input_tokens, sent.into_iter().sum());
        add(&mut turn.cached_tokens, n("cacheRead"));
        add(&mut turn.output_tokens, n("output"));
        let cost = answer["cost"]["total"].as_f64().filter(|usd| *usd > 0.0);
        add(
            &mut turn.cost_microusd,
            cost.map(|usd| (usd * 1e6).round() as u64),
        );
        turn.context_tokens = Some(all);
        turn.context_window = self.window;
    }

    /// Something no grant covers was attempted: the turn ends as blocked.
    fn refuse(&self, what: String) {
        self.approvals.ask(None, false, None, || what);
    }

    /// Answer the gate. Any other dialog is dismissed; what needs no answer gets none.
    fn request(&self, frame: &Value, capture: &mut Capture, outcome: Option<&mut TurnOutcome>) {
        let id = &frame["id"];
        let asked = frame["placeholder"]
            .as_str()
            .filter(|_| frame["method"] == "input" && frame["title"] == "sei.file")
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        let looks_up = |asked: &&Value| {
            asked["tool"].as_str().is_some_and(diary::ours)
                && self.turn.is_some()
                && asked["id"].as_str().is_some_and(|id| capture.knows(id))
        };
        if let Some(asked) = asked.as_ref().filter(looks_up) {
            let tool = asked["tool"].as_str().unwrap_or_default();
            let answer = self.approvals.look_up(tool, asked["params"].clone(), None);
            let (commands, id) = (self.commands.clone(), id.clone());
            tokio::spawn(async move {
                let answer = answer.await;
                let answer =
                    json!({ "ok": answer.is_ok(), "text": answer.unwrap_or_else(|why| why) });
                commands.write(&json!({ "type": "extension_ui_response", "id": id,
                    "value": answer.to_string() }));
            });
            return;
        }
        let answer = match asked {
            Some(asked) => self.file(&asked, capture, outcome),
            None => None,
        };
        let mut reply = json!({ "type": "extension_ui_response", "id": id });
        match answer {
            Some(answer) => reply["value"] = json!(answer.to_string()),
            None if matches!(
                frame["method"].as_str(),
                Some("input" | "select" | "confirm" | "editor")
            ) =>
            {
                reply["cancelled"] = json!(true);
            }
            None => return,
        }
        self.commands.write(&reply);
    }

    /// Carry out a file call and record its result here and now. Pi may be stopped before it
    /// reports the call, or report it as failed; what happened to the file is known only here.
    fn file(
        &self,
        asked: &Value,
        capture: &mut Capture,
        outcome: Option<&mut TurnOutcome>,
    ) -> Option<Value> {
        let id = asked["id"].as_str()?;
        let tool = asked["tool"]
            .as_str()
            .filter(|t| t.starts_with("sei_") && self.tools.contains(t))?;
        // Only a call of the running turn that Pi announced, and each only once.
        if self.turn.is_none() || !self.approvals.running() || !capture.knows(id) {
            return None;
        }
        let path = asked["params"]["path"].as_str().unwrap_or(".");
        let result = self.workspace.call(tool, &asked["params"]);
        let (ok, text) = match result {
            Ok(text) => (true, text),
            Err(Refused::Denied(why)) => (false, why),
            Err(Refused::Outside) => {
                self.refuse(format!("use {tool} outside the workspace on {path}"));
                (false, "not authorized: outside the workspace".into())
            }
        };
        let done = Done {
            output: &text,
            failed: !ok,
            exit_code: None,
        };
        capture.tool_done(id, &done);
        if let Some(outcome) = outcome {
            outcome.observed_tools.push(tool.to_owned());
            if ok && files::writes(tool) {
                outcome.changed_files.push(path.to_owned());
            }
        }
        Some(json!({ "ok": ok, "text": text }))
    }

    pub fn interrupt(&self) -> Boxed<()> {
        let commands = self.commands.clone();
        Box::pin(async move {
            // Queued messages would otherwise start another run.
            let _ = commands.call(json!({ "type": "clear_queue" })).await;
            let _ = commands.call(json!({ "type": "abort" })).await;
        })
    }
}

/// What Pi says answered. A field it leaves out stays null.
fn producer(message: &Value) -> Value {
    let said = |key: &str| message[key].as_str();
    json!({ "provider": said("provider"), "api": said("api"), "model": said("model") })
}

/// The turns marked on the session's current branch.
fn turns(kept: &Value) -> HashSet<&str> {
    let entries = kept["entries"].as_array().into_iter().flatten();
    let entries: HashMap<&str, &Value> = entries
        .filter_map(|entry| Some((entry["id"].as_str()?, entry)))
        .collect();
    let mut turns = HashSet::new();
    let mut at = kept["leafId"].as_str();
    // No more steps than entries, so a session file that loops still ends.
    for _ in 0..entries.len() {
        let Some(entry) = at.and_then(|id| entries.get(id)) else {
            break;
        };
        if entry["customType"] == "sei.turn" {
            turns.extend(entry["data"]["id"].as_str());
        }
        at = entry["parentId"].as_str();
    }
    turns
}
