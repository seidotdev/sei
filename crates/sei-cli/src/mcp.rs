//! `sei mcp`: the Model Context Protocol, both ways.
//!
//! With `serve`, other programs on this machine submit Tasks. They get the few tools below and
//! nothing else of Sei: no Session, no terminal, and no decision. With the others, the user
//! connects servers of tools to projects and approves what agents may use of them.
use crate::{by_a_person, call, fail, line};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

#[derive(clap::Subcommand)]
pub enum Mcp {
    /// Serve one program on stdin and stdout, which starts this itself.
    ///
    /// It can see which projects there are, submit Tasks, and ask how far those are. A Task that
    /// it submits is only a suggestion: nothing starts before you approve it.
    Serve,
    /// Connect a server of tools to projects, or change how it is started. Every agent of these
    /// projects may then use the tools that you approve with `sei mcp trust`.
    Add {
        name: String,
        /// The full ID of a project whose agents may use it.
        #[arg(long = "project", required = true, value_name = "ID")]
        projects: Vec<String>,
        /// For a server on the web: the credential in config.toml, of the kind mcp, that has its
        /// address.
        #[arg(long, conflicts_with_all = ["env", "command"], required_unless_present = "command")]
        credential: Option<String>,
        /// A variable that the program needs, and the credential that it gets in there.
        #[arg(long, value_name = "VARIABLE=CREDENTIAL")]
        env: Vec<String>,
        /// The program that it is, with its arguments.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Everything that a server says of its tools now, what is odd about it, and what you
    /// approved. Without a server, lists the servers.
    Pins {
        server: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Let agents use the tools that you looked at with `sei mcp pins`. All others that it has are
    /// refused.
    Trust {
        server: String,
        /// Only this one. Without it, all that nothing serious was found in.
        #[arg(long = "tool", value_name = "NAME")]
        tools: Vec<String>,
        /// The code that `sei mcp pins` ended with, so nothing else is approved.
        #[arg(long)]
        seen: String,
    },
    /// Stop a server and forget what was approved of it.
    Remove { server: String },
}

/// For an answer that has to come at once.
const SOON: Duration = Duration::from_secs(10);

struct Served {
    home: PathBuf,
}

pub async fn run(home: PathBuf, action: Mcp) -> Result<(), (u8, String)> {
    let ask =
        async |method: &str, params: Value| call(&home, method, params, None).await.map_err(fail);
    match action {
        Mcp::Serve => {}
        Mcp::Add {
            name,
            projects,
            credential,
            env,
            command,
        } => {
            by_a_person().map_err(fail)?;
            let one = |pair: &String| {
                let (variable, credential) = pair.split_once('=').ok_or_else(|| {
                    let why = "write --env as VARIABLE=CREDENTIAL, with the name of a credential";
                    (64, why.to_owned())
                })?;
                Ok((variable.to_owned(), credential.to_owned()))
            };
            let env: Result<BTreeMap<_, _>, (u8, String)> = env.iter().map(one).collect();
            let params = json!({ "name": name, "projects": projects, "credential": credential,
                "env": env?, "command": command });
            ask("tools.add", params).await?;
            println!("added {name}; look at what it has with `sei mcp pins {name}`");
            return Ok(());
        }
        Mcp::Pins { server: None, json } => {
            let found = ask("tools.list", json!({})).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for server in all(&found["servers"]) {
                let (approved, held) = (all(&server["approved"]), all(&server["held"]));
                println!(
                    "{}  {} approved, {} held back  {}",
                    text(server, "name"),
                    approved.len(),
                    held.len(),
                    match server["credential"].as_str() {
                        Some(credential) => format!("at the address of {}", line(credential)),
                        None => joined(&server["command"], " "),
                    }
                );
            }
            return Ok(());
        }
        Mcp::Pins {
            server: Some(server),
            json,
        } => {
            let found = ask("tools.look", json!({ "server": server })).await?;
            match json {
                true => println!("{found}"),
                false => show(&server, &found),
            }
            return Ok(());
        }
        Mcp::Trust {
            server,
            tools,
            seen,
        } => {
            by_a_person().map_err(fail)?;
            let tools = Some(tools).filter(|tools| !tools.is_empty());
            let params = json!({ "server": server, "tools": tools, "seen": seen });
            let done = ask("tools.approve", params).await?;
            println!("approved: {}", joined(&done["approved"], ", "));
            if !all(&done["declined"]).is_empty() {
                println!("refused: {}", joined(&done["declined"], ", "));
            }
            return Ok(());
        }
        Mcp::Remove { server } => {
            by_a_person().map_err(fail)?;
            ask("tools.remove", json!({ "server": server })).await?;
            println!("removed {server}");
            return Ok(());
        }
    }
    let failed = |why: String| (1, format!("cannot serve: {why}"));
    let served = Served { home }
        .serve((tokio::io::stdin(), tokio::io::stdout()))
        .await;
    let ended = served.map_err(|e| failed(e.to_string()))?.waiting().await;
    ended.map(drop).map_err(|e| failed(e.to_string()))
}

fn text(of: &Value, key: &str) -> String {
    line(of[key].as_str().unwrap_or_default())
}

fn all(of: &Value) -> &[Value] {
    of.as_array().map_or(&[], Vec::as_slice)
}

fn joined(of: &Value, with: &str) -> String {
    let texts = all(of).iter().filter_map(Value::as_str).map(line);
    texts.collect::<Vec<_>>().join(with)
}

/// What a model would read, with everything in it that a terminal does not show written out.
fn plain(of: &Value) -> String {
    let shown = |c: char| c == '\n' || !c.is_control() && !sei_types::tools::invisible(c);
    let text = match of {
        Value::String(text) => text.clone(),
        Value::Null => return String::new(),
        other => format!("{other:#}"),
    };
    let one = |c: char| match shown(c) {
        true => c.to_string(),
        false => c.escape_unicode().to_string(),
    };
    text.chars().map(one).collect()
}

fn indented(text: &str) {
    for line in text.lines() {
        println!("      {line}");
    }
}

fn show(server: &str, found: &Value) {
    for tool in all(&found["tools"]) {
        let definition = &tool["definition"];
        println!("{}  {}", plain(&tool["name"]), text(tool, "state"));
        for finding in all(&tool["findings"]) {
            let how = if finding["serious"] == true {
                "WARNING"
            } else {
                "note"
            };
            println!(
                "  {how}: {} {}",
                plain(&finding["at"]),
                text(finding, "why")
            );
        }
        if !tool["was"].is_null() {
            println!("  it was:");
            indented(&plain(&tool["was"]));
            println!("  it is now:");
            indented(&plain(definition));
            continue;
        }
        indented(&plain(&definition["description"]));
        println!("  takes:");
        indented(&plain(&definition["inputSchema"]));
        if !definition["annotations"].is_null() {
            println!("  says of itself:");
            indented(&plain(&definition["annotations"]));
        }
    }
    for tool in all(&found["gone"]) {
        println!("{}  gone", line(tool.as_str().unwrap_or_default()));
    }
    println!(
        "\napprove with: sei mcp trust {server} --seen {}",
        text(found, "seen")
    );
}

fn tools() -> Vec<Tool> {
    let tool = |name: &'static str, about: &'static str, takes: Value, needs: Value| {
        let schema = json!({ "type": "object", "properties": takes, "required": needs,
            "additionalProperties": false });
        let schema = schema.as_object().expect("an object").clone();
        Tool::new(name, about, schema)
    };
    let text = |about: &str| json!({ "type": "string", "description": about });
    vec![
        tool(
            "sei_projects",
            "The projects that Sei works on, with their folders.",
            json!({}),
            json!([]),
        ),
        tool(
            "sei_submit_task",
            "Suggest a Task to the user of Sei. You get its ID at once. It waits until the user \
             approves it, and only then an agent of Sei works on it. Every Task needs its own \
             approval.",
            json!({
                "project_id": text("From sei_projects"),
                "title": text("What is to be done, in one line"),
                "objective": text("All that the agent needs to know. It sees nothing else of you."),
                "done_when": text("How to tell that it is done"),
                "idempotency_key": text("Your own name for this request. If you do not know whether a request arrived, send the same one with the same key: it never makes a second Task."),
            }),
            json!(["project_id", "title", "idempotency_key"]),
        ),
        tool(
            "sei_task",
            "How far a Task is that you submitted.",
            json!({ "work_item_id": text("From sei_submit_task") }),
            json!(["work_item_id"]),
        ),
    ]
}

impl Served {
    async fn answer(
        &self,
        program: &str,
        asked: CallToolRequestParams,
    ) -> Result<Value, ErrorData> {
        let given = Value::Object(asked.arguments.unwrap_or_default());
        // Only what a tool names is passed on, whatever else came with it.
        let pick = |names: &[&str]| {
            let mut params = json!({ "program": program });
            for name in names {
                params[*name] = given[*name].clone();
            }
            params
        };
        let key = given["idempotency_key"].as_str().map(str::to_owned);
        let (method, params, key) = match &*asked.name {
            "sei_projects" => ("project.list", json!({}), None),
            "sei_submit_task" => (
                "work_item.submit",
                pick(&["project_id", "title", "objective", "done_when"]),
                key,
            ),
            "sei_task" => ("work_item.submitted", pick(&["work_item_id"]), None),
            other => {
                let why = format!("there is no tool {:?}", line(other));
                return Err(ErrorData::invalid_params(why, None));
            }
        };
        match tokio::time::timeout(SOON, call(&self.home, method, params, key)).await {
            Ok(Ok(Value::Array(all))) => Ok(json!({ "projects": all })),
            Ok(Ok(done)) => Ok(done),
            Ok(Err(why)) => Ok(json!({ "error": why.to_string() })),
            Err(_) => Ok(json!({
                "error": "Sei did not answer in time. Send the same request with the same key again." })),
        }
    }
}

impl ServerHandler for Served {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("sei", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        asked: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let client = context.peer.peer_info();
        let program = client.map(|about| about.client_info.name.clone());
        let said = self.answer(&program.unwrap_or_default(), asked).await?;
        let done = match said["error"].as_str() {
            Some(why) => CallToolResult::error(vec![ContentBlock::text(why)]),
            None => CallToolResult::structured(said),
        };
        Ok(done.into())
    }
}
