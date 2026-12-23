//! `sei mcp serve`: other programs on this machine submit Tasks over the Model Context Protocol.
//!
//! They get the few tools below and nothing else of Sei: no Session, no terminal, and no decision.
use crate::{call, line};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

#[derive(clap::Subcommand)]
pub enum Mcp {
    /// Serve one program on stdin and stdout, which starts this itself.
    ///
    /// It can see which projects there are, submit Tasks, and ask how far those are. A Task that
    /// it submits is only a suggestion: nothing starts before you approve it.
    Serve,
}

/// For an answer that has to come at once.
const SOON: Duration = Duration::from_secs(10);

struct Served {
    home: PathBuf,
}

pub async fn run(home: PathBuf, action: Mcp) -> Result<(), (u8, String)> {
    let Mcp::Serve = action;
    let failed = |why: String| (1, format!("cannot serve: {why}"));
    let served = Served { home }
        .serve((tokio::io::stdin(), tokio::io::stdout()))
        .await;
    let ended = served.map_err(|e| failed(e.to_string()))?.waiting().await;
    ended.map(drop).map_err(|e| failed(e.to_string()))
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
