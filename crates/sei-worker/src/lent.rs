//! Tool servers that the user's editor lends a Bot for one message. They run here, as children of
//! this Worker, from their first use until the turn ends or the editor takes them back. What
//! starts them is in memory only.
use crate::{
    served::{self, Client, Program, START, Service, split},
    stream::Redactor,
};
use rmcp::{Peer, RoleClient, model::Tool};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, watch};

/// The one tool a Bot reaches all of them through, because a vendor's thread keeps its list of
/// tools for good.
pub const TOOL: &str = "sei_editor_tool";
/// Most text of one answer.
const MOST: usize = 64 * 1024;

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
    service: Service,
    tools: Vec<Tool>,
    program: Program,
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
        let (server, tool) = split(wanted)?;
        let peer = self.peer(server, tool).await?;
        served::ask(&peer, tool, &asked["arguments"]).await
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
        let own = [("SEI_CLI_RUN".into(), (&self.run_marker).into())];
        let given = (server.env.iter()).map(|(k, v)| (k.into(), v.into()));
        let (service, program) = Program::start(
            Client::new().0,
            &server.command,
            &server.args,
            own.into_iter().chain(given),
            &server.cwd,
        )
        .await?;
        let tools = served::list(&service).await?;
        Ok(Running {
            name: server.name.clone(),
            service,
            tools,
            program,
        })
    }

    async fn list(&self) -> Result<String, String> {
        let mut running = self.running.lock().await;
        let (mut tools, mut failed) = (Vec::new(), Vec::new());
        for server in self.start(&mut running).await {
            match server {
                Ok(server) => {
                    let all = server.tools.iter();
                    tools.extend(all.map(|tool| served::listed(&server.name, &json!(tool))));
                }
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
            server.program.stop().await;
        });
        futures_util::future::join_all(stopping).await;
    }
}
