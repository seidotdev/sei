//! Tool servers that the user's editor lends a Bot for one message. They run here, as children of
//! this Worker, from their first use until the turn ends or the editor takes them back. What
//! starts them is in memory only.
use crate::{
    process::{self, Guard},
    stream::Redactor,
};
use rmcp::{
    Peer, RoleClient,
    model::{CallToolRequestParams, Tool},
    service::RunningService,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::sync::{Mutex, watch};

/// The one tool a Bot reaches all of them through, because a vendor's thread keeps its list of
/// tools for good.
pub const TOOL: &str = "sei_editor_tool";
/// How long a server may take to start and say what it has, and one call to answer.
const START: Duration = Duration::from_secs(30);
const CALL: Duration = Duration::from_secs(300);
/// Most text of one answer.
const MOST: usize = 64 * 1024;
const LEAVE: Duration = Duration::from_millis(500);
const GRACE: Duration = Duration::from_secs(2);

/// How to start one, as the editor gave it. A server that is not a program does not fit in here.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
}

/// Its arguments and variables can hold secrets.
impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Server({})", self.name)
    }
}

struct Running {
    name: String,
    service: RunningService<RoleClient, ()>,
    tools: Vec<Tool>,
    child: tokio::process::Child,
    guard: Guard,
}

pub struct Lent {
    servers: Vec<Server>,
    run_marker: String,
    redactor: Arc<Redactor>,
    /// `None` until the first use.
    running: Mutex<Option<Vec<Result<Running, String>>>>,
    closed: watch::Sender<bool>,
}

impl Lent {
    pub fn new(servers: Vec<Server>, run_marker: String, redactor: Arc<Redactor>) -> Arc<Self> {
        Arc::new(Self {
            servers,
            run_marker,
            redactor,
            running: Mutex::default(),
            closed: watch::channel(false).0,
        })
    }

    /// List the tools, or use the one that `asked` names as `server/tool`.
    pub async fn call(&self, asked: Value) -> Result<String, String> {
        if self.servers.is_empty() {
            return Err("the user's editor lends no tools for this message".into());
        }
        let mut closed = self.closed.subscribe();
        let answer = tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => {
                Err("the editor has taken its tools back; go on without them".into())
            }
            answer = self.answer(&asked) => answer,
        };
        let clean = |text: String| {
            let text = self.redactor.all(&text).text;
            match text.len() > MOST {
                true => format!("{}\n[cut here]", &text[..text.floor_char_boundary(MOST)]),
                false => text,
            }
        };
        answer.map(clean).map_err(clean)
    }

    async fn answer(&self, asked: &Value) -> Result<String, String> {
        let Some(wanted) = asked["tool"].as_str() else {
            return self.list().await;
        };
        let (server, tool) = wanted
            .split_once('/')
            .ok_or("name the tool as `server/tool`, as the list has it")?;
        let peer = self.peer(server, tool).await?;
        let mut call = CallToolRequestParams::new(tool.to_owned());
        call.arguments = match &asked["arguments"] {
            Value::Null => None,
            Value::Object(given) => Some(given.clone()),
            _ => return Err("arguments is an object".into()),
        };
        let done = tokio::time::timeout(CALL, peer.call_tool(call)).await;
        let done = done.map_err(|_| "the tool did not answer in time")?;
        let done = json!(done.map_err(|e| e.to_string())?);
        let said = done["content"].as_array().into_iter().flatten();
        let mut said: Vec<String> = said
            .map(|part| match part["text"].as_str() {
                Some(text) => text.to_owned(),
                None => format!("[{}]", part["type"].as_str().unwrap_or("something else")),
            })
            .collect();
        if said.is_empty() && !done["structuredContent"].is_null() {
            said.push(done["structuredContent"].to_string());
        }
        match done["isError"] == true {
            true => Err(said.join("\n")),
            false => Ok(said.join("\n")),
        }
    }

    /// Start them all, once. Dropping this halfway stops the ones it had started.
    async fn start<'a>(
        &self,
        running: &'a mut Option<Vec<Result<Running, String>>>,
    ) -> &'a [Result<Running, String>] {
        if running.is_none() {
            let mut started = Vec::new();
            for server in &self.servers {
                let one = tokio::time::timeout(START, self.one(server)).await;
                let one = one.unwrap_or_else(|_| Err("it did not start in time".into()));
                started.push(one.map_err(|why| format!("{}: {why}", server.name)));
            }
            *running = Some(started);
        }
        running.as_deref().unwrap_or_default()
    }

    async fn one(&self, server: &Server) -> Result<Running, String> {
        let said = |e: std::io::Error| e.to_string();
        let mut env = process::base_env();
        env.push(("SEI_CLI_RUN".into(), (&self.run_marker).into()));
        env.extend(server.env.iter().map(|(k, v)| (k.into(), v.into())));
        let args: Vec<&str> = server.args.iter().map(String::as_str).collect();
        let command = process::command(server.command.as_ref(), &args, &server.cwd, &env);
        let mut child = (command.map_err(said)?.stderr(Stdio::null()).spawn()).map_err(said)?;
        let guard = Guard::new(&child).map_err(said)?;
        let ends = (
            child.stdout.take().expect("piped"),
            child.stdin.take().expect("piped"),
        );
        let service = rmcp::serve_client((), ends)
            .await
            .map_err(|e| e.to_string())?;
        let tools = service.list_all_tools().await.map_err(|e| e.to_string())?;
        Ok(Running {
            name: server.name.clone(),
            service,
            tools,
            child,
            guard,
        })
    }

    async fn list(&self) -> Result<String, String> {
        let mut running = self.running.lock().await;
        let (mut tools, mut failed) = (Vec::new(), Vec::new());
        for server in self.start(&mut running).await {
            match server {
                Ok(server) => tools.extend(server.tools.iter().map(|tool| {
                    json!({ "tool": format!("{}/{}", server.name, tool.name),
                        "description": tool.description, "arguments": tool.input_schema })
                })),
                Err(why) => failed.push(why),
            }
        }
        Ok(json!({ "tools": tools, "did_not_start": failed }).to_string())
    }

    async fn peer(&self, server: &str, tool: &str) -> Result<Peer<RoleClient>, String> {
        let mut running = self.running.lock().await;
        let started = self.start(&mut running).await.iter().flatten();
        let found = started.filter(|found| found.name == server);
        let mut found = found.filter(|found| found.tools.iter().any(|t| t.name == tool));
        let found = found
            .next()
            .ok_or("no such tool; call this without arguments for a list")?;
        Ok(found.service.peer().clone())
    }

    /// Refuse every further call, end the ones that wait, and stop the servers with everything
    /// that they started.
    pub async fn close(&self) {
        self.closed.send_replace(true);
        // Whoever holds it lets go now.
        let running = self.running.lock().await.replace(Vec::new());
        let stopping = running.into_iter().flatten().flatten().map(async |server| {
            // Its end of the pipes closes with this, which is how a server is told to leave.
            let _ = server.service.cancel().await;
            server.guard.stop(LEAVE, GRACE).await;
            drop(server.child);
        });
        futures_util::future::join_all(stopping).await;
    }
}
