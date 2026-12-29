//! A server of tools: the program that it is, and one use of a tool.
use crate::process::{self, Guard};
use rmcp::{
    ClientHandler, Peer, RoleClient,
    model::{CallToolRequestParams, ClientConfig, Implementation, Tool},
    service::{NotificationContext, RunningService},
};
use serde_json::{Value, json};
use std::{ffi::OsString, future::Future, path::Path, process::Stdio, time::Duration};
use tokio::{process::Child, sync::watch};

/// How long it may take to start and say what it has, and one use to answer.
pub const START: Duration = Duration::from_secs(30);
pub const CALL: Duration = Duration::from_secs(300);
const LEAVE: Duration = Duration::from_millis(500);
const GRACE: Duration = Duration::from_secs(2);

/// The one that asks. It is told when the server has other tools than before.
#[derive(Clone)]
pub struct Client(watch::Sender<()>);

impl Client {
    pub fn new() -> (Self, watch::Receiver<()>) {
        let (changed, told) = watch::channel(());
        (Self(changed), told)
    }
}

impl ClientHandler for Client {
    fn on_tool_list_changed(
        &self,
        _: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        self.0.send_replace(());
        std::future::ready(())
    }

    fn get_info(&self) -> ClientConfig {
        let me = Implementation::new("sei", env!("CARGO_PKG_VERSION"));
        ClientConfig::new(Default::default(), me)
    }
}

pub type Service = RunningService<RoleClient, Client>;

/// One that runs here, with everything that it starts.
pub struct Program {
    child: Child,
    guard: Guard,
}

impl Program {
    /// Start it with `env` and what every program gets, and nothing else of this one's.
    pub async fn start(
        client: Client,
        command: &str,
        args: &[String],
        env: impl IntoIterator<Item = (OsString, OsString)>,
        cwd: &Path,
    ) -> Result<(Service, Self), String> {
        let said = |e: std::io::Error| e.to_string();
        let env: Vec<_> = process::base_env().into_iter().chain(env).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let command = process::command(command.as_ref(), &args, cwd, &env);
        let mut command = command.map_err(said)?;
        command.stderr(Stdio::null());
        let (mut child, guard) = process::start(command).map_err(said)?;
        let ends = (
            child.stdout.take().expect("piped"),
            child.stdin.take().expect("piped"),
        );
        let service = rmcp::serve_client(client, ends).await;
        let service = service.map_err(|e| e.to_string())?;
        Ok((service, Self { child, guard }))
    }

    pub async fn stop(self) {
        self.guard.stop(LEAVE, GRACE).await;
        drop(self.child);
    }
}

/// What a tool is, in the words that a model reads.
pub fn listed(server: &str, tool: &Value) -> Value {
    json!({ "tool": format!("{server}/{}", tool["name"].as_str().unwrap_or_default()),
        "description": tool["description"], "arguments": tool["inputSchema"] })
}

pub fn split(wanted: &str) -> Result<(&str, &str), String> {
    wanted
        .split_once('/')
        .ok_or_else(|| "name the tool as `server/tool`, as the list has it".into())
}

/// Use a tool once, and return the text that it answers with.
pub async fn ask(peer: &Peer<RoleClient>, tool: &str, arguments: &Value) -> Result<String, String> {
    let mut call = CallToolRequestParams::new(tool.to_owned());
    call.arguments = match arguments {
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

pub async fn list(service: &Service) -> Result<Vec<Tool>, String> {
    service.list_all_tools().await.map_err(|e| e.to_string())
}
