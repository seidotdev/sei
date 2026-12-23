//! `sei results`: what Tasks found and delivered.
use super::{LinkError, by_a_person, call, line};
use serde_json::json;
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Results {
    /// List what the Tasks of a project handed in, every version, newest first.
    List {
        project_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Say that a version holds. Agents then see it as checked.
    Verify { result: String },
    /// Say that a result is wrong. No version of it is found any more.
    Reject { result: String },
}

pub async fn results(home: &Path, action: Results) -> Result<(), LinkError> {
    let (result, holds) = match action {
        Results::List { project_id, json } => {
            let params = json!({ "project_id": project_id });
            let all = call(home, "result.list", params, None).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&all).unwrap_or_default());
                return Ok(());
            }
            for one in all.as_array().into_iter().flatten() {
                let text = |name: &str| one[name].as_str().unwrap_or_default().to_owned();
                let shared = match one["shared"].as_bool() {
                    Some(true) => "shared",
                    _ => "not shared",
                };
                println!(
                    "{}  {}  {}, {shared}  {}",
                    text("result"),
                    text("kind"),
                    text("state"),
                    line(&text("title"))
                );
            }
            return Ok(());
        }
        Results::Verify { result } => (result, true),
        Results::Reject { result } => (result, false),
    };
    by_a_person()?;
    let params = json!({ "result": result, "holds": holds });
    call(home, "result.judge", params, None).await?;
    println!("{result} is {}", if holds { "checked" } else { "rejected" });
    Ok(())
}
