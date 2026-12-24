//! `sei tool`: what an agent that runs somewhere else asked of the application.
use super::{LinkError, by_a_person, call, line, send};
use serde_json::{Value, json};
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Tool {
    /// List what the agent of a Bot waits for: tools to use, and questions.
    List {
        /// The Bot, or a Session.
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Take a call for this machine, and print it. Nobody else gets it from then on, so say what
    /// became of it with `sei tool answer`.
    Take {
        call_id: String,
        /// This machine's own tool as JSON, if another device offered it. It has to be the same.
        #[arg(long, value_name = "JSON", value_parser = value)]
        tool: Option<Value>,
    },
    /// Say what a tool gave, or answer a question.
    Answer {
        call_id: String,
        /// A text. For a question it can be JSON, as the question wants it.
        #[arg(required_unless_present_any = ["failed", "unknown", "refuse"])]
        answer: Option<String>,
        /// It did not work, and why.
        #[arg(long, value_name = "WHY", conflicts_with = "answer")]
        failed: Option<String>,
        /// Nobody knows whether it was done, and why.
        #[arg(long, value_name = "WHY", conflicts_with_all = ["answer", "failed"])]
        unknown: Option<String>,
        /// Do not do it, or decline to answer.
        #[arg(long, value_name = "WHY", conflicts_with_all = ["answer", "failed", "unknown"])]
        refuse: Option<String>,
        /// The answer is JSON.
        #[arg(long, requires = "answer")]
        json: bool,
    },
    /// Let a device use a tool that another one offered, or that changes something.
    Allow {
        call_id: String,
        /// The device, or this machine if none is named.
        #[arg(long, value_name = "DEVICE")]
        device: Option<String>,
    },
    /// Say whether a call was done that a device took and never answered.
    Settle {
        call_id: String,
        #[arg(long, required_unless_present = "not_done")]
        done: bool,
        #[arg(long, conflicts_with = "done")]
        not_done: bool,
    },
}

fn value(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))
}

pub async fn tool(home: &Path, action: Tool) -> Result<(), LinkError> {
    if !matches!(action, Tool::List { .. }) {
        by_a_person()?;
    }
    let (method, params) = match action {
        Tool::List { target, json } => {
            let found = call(home, "tool.list", json!({ "target": target }), None).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&found).unwrap_or_default()
                );
                return Ok(());
            }
            for one in found["calls"].as_array().into_iter().flatten() {
                let text = |value: &Value| line(value.as_str().unwrap_or_default());
                let what = match one["question"] == true {
                    true => text(&one["about"]["message"]),
                    false => line(&one["input"].to_string()),
                };
                println!(
                    "{}  {}  {}  {what}",
                    text(&one["id"]),
                    text(&one["state"]),
                    text(&one["name"])
                );
            }
            return Ok(());
        }
        Tool::Take { call_id, tool } => ("tool.take", json!({ "call_id": call_id, "tool": tool })),
        Tool::Answer {
            call_id,
            answer,
            failed,
            unknown,
            refuse,
            json,
        } => {
            let (status, why) = match (failed, unknown, refuse) {
                (Some(why), ..) => ("failed", Some(why)),
                (_, Some(why), _) => ("unknown", Some(why)),
                (.., Some(why)) => ("refused", Some(why)),
                _ => ("done", None),
            };
            let content = match (answer, json) {
                (Some(text), true) => value(&text).map_err(super::worker::invalid)?,
                (text, _) => json!(text),
            };
            (
                "tool.answer",
                json!({ "call_id": call_id, "status": status, "content": content, "error": why }),
            )
        }
        Tool::Allow { call_id, device } => (
            "tool.allow",
            json!({ "call_id": call_id, "device_id": device }),
        ),
        Tool::Settle { call_id, done, .. } => {
            ("tool.settle", json!({ "call_id": call_id, "done": done }))
        }
    };
    send(home, method, params, None).await
}
