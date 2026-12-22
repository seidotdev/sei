//! `sei tasks` and `sei run`: what is to be done, and each time it was tried.
use crate::{Verify, attended, call, exec, fail, line, new_key, send};
use serde_json::{Value, json};
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Tasks {
    /// Add a Task, or a Goal that Tasks work towards. Nothing runs yet.
    Create {
        #[arg(long)]
        project: String,
        #[arg(long, value_parser = ["task", "goal"], default_value = "task")]
        kind: String,
        /// Make it a part of this Task, which then only groups its parts and never runs itself.
        #[arg(long, value_name = "TASK")]
        parent: Option<String>,
        /// The Goal it works towards. A part always has the Goal of its parent.
        #[arg(long, value_name = "GOAL")]
        goal: Option<String>,
        /// What to do, for the model.
        #[arg(long, value_name = "TEXT")]
        objective: Option<String>,
        /// When it is done, for the model.
        #[arg(long, value_name = "TEXT")]
        done_when: Option<String>,
        #[command(flatten)]
        verify: Verify,
        title: String,
    },
    /// List Tasks and Goals, newest first, with how the last run of each ended.
    Board {
        #[arg(long, value_parser = ["all", "task", "goal"], default_value = "all")]
        kind: String,
        #[arg(long)]
        json: bool,
    },
    /// Run a Task once and wait for it. Every run of a Task uses the same Session.
    ///
    /// Exits 0 only when the run is completed, with its check passed if the Task has one.
    Run {
        task: String,
        /// Where the first run works, instead of the project's own checkout. The Task stays there.
        #[arg(long)]
        workspace: Option<String>,
        /// Codex on the first run, and what ran last on a later one, unless you name it: codex,
        /// claude or pi.
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Let the harness see this environment variable. Repeat for each.
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Start the model over: it gets the Task and nothing from earlier runs. Files stay as
        /// they are, and you still see all of the history.
        #[arg(long, value_name = "WHY", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        fresh_context: Option<String>,
        /// Nobody saw how the last run ended, and you checked what it left behind.
        #[arg(long)]
        reviewed: bool,
        /// Return once the run is durably accepted. It goes on.
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum Runs {
    /// List runs, newest first.
    List {
        /// Only those of this Task.
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one run: the Task as it was then, its attempts and how it ended.
    Show { run_id: String },
    /// Try the last run of a Task again if it failed, and wait for it: with the Task, the check
    /// and the harness as they were then, in the same Session, as the next attempt of that run.
    ///
    /// To use the Task as it is now, run it again with `sei tasks run`.
    Retry {
        run_id: String,
        /// Let the harness see this environment variable. Repeat for each.
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Return once the attempt is durably accepted. It goes on.
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum Gates {
    /// List what waited for an answer, newest first.
    List {
        /// Only what still waits.
        #[arg(long)]
        pending: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show all that would be allowed.
    Inspect { gate_id: String },
    /// Allow exactly what was asked for, once. The run goes on in the background.
    Approve {
        gate_id: String,
        /// Something the model should know.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Refuse it, which ends the run.
    Deny {
        gate_id: String,
        /// Kept with the answer. The model does not get it.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
}

pub async fn gates(home: &Path, action: Gates) -> Result<(), (u8, String)> {
    let (gate_id, answer, note) = match &action {
        Gates::List { pending, json } => {
            let found = list(home, json!({ "pending": pending })).await?;
            if *json {
                println!("{}", json!(found));
                return Ok(());
            }
            for gate in &found {
                let first = &gate["requests"][0];
                println!(
                    "{}  {:<9}  {}  {}",
                    text(gate, "gate_id"),
                    text(gate, "status"),
                    text(gate, "created_at"),
                    line(first["what"].as_str().unwrap_or(text(gate, "title")))
                );
            }
            return Ok(());
        }
        Gates::Inspect { gate_id } => {
            let found = list(home, json!({ "gate_id": gate_id })).await?;
            let gate = (found.first()).ok_or_else(|| (2, format!("there is no gate {gate_id}")))?;
            println!("{}", serde_json::to_string_pretty(gate).unwrap_or_default());
            return Ok(());
        }
        Gates::Approve { gate_id, note } => (gate_id, "approve", note),
        Gates::Deny { gate_id, reason } => (gate_id, "deny", reason),
    };
    let params = json!({ "gate_id": gate_id, "answer": answer, "note": note });
    let sent = send(home, "gate.resolve", params, Some(new_key())).await;
    sent.map_err(fail)
}

pub async fn run(home: &Path, action: Tasks) -> Result<(), (u8, String)> {
    match action {
        Tasks::Create {
            project,
            kind,
            parent,
            goal,
            objective,
            done_when,
            verify,
            title,
        } => {
            let params = json!({ "project_id": project, "kind": kind, "parent_id": parent,
                "goal_id": goal, "title": title, "objective": objective, "done_when": done_when,
                "verify": verify.command, "repair_attempts": verify.repair_attempts });
            let sent = send(home, "work_item.create", params, Some(new_key())).await;
            sent.map_err(fail)
        }
        Tasks::Board { kind, json } => {
            let mut items = board(home, None).await?;
            items.retain(|item| kind == "all" || item["kind"] == kind.as_str());
            if json {
                println!("{}", json!(items));
                return Ok(());
            }
            for item in &items {
                let state = match (&item["lifecycle"], item["runs"].get(0)) {
                    (lifecycle, _) if lifecycle != "open" => lifecycle.as_str().unwrap_or("?"),
                    (_, None) => "open",
                    (_, Some(last)) => outcome(last),
                };
                println!(
                    "{}  {:<4}  {state:<9}  {}",
                    text(item, "id"),
                    text(item, "kind"),
                    line(text(item, "title"))
                );
            }
            Ok(())
        }
        Tasks::Run {
            task,
            workspace,
            harness,
            model,
            pass_env,
            fresh_context,
            reviewed,
            no_wait,
        } => {
            let params = json!({ "work_item_id": task, "workspace_id": workspace,
                "harness": harness, "model": model, "pass_env": pass_env,
                "fresh_context": fresh_context, "reviewed": reviewed,
                "background": no_wait, "interactive": attended() });
            exec(home, "work_item.run_again", params).await
        }
    }
}

pub async fn runs(home: &Path, action: Runs) -> Result<(), (u8, String)> {
    let (only, wanted) = match &action {
        Runs::List { task, .. } => (task.as_deref(), None),
        Runs::Show { run_id } => (None, Some(run_id)),
        Runs::Retry {
            run_id,
            pass_env,
            no_wait,
        } => {
            let params = json!({ "run_id": run_id, "pass_env": pass_env, "background": no_wait,
                "interactive": attended() });
            return exec(home, "run.retry", params).await;
        }
    };
    let mut found = Vec::new();
    for item in board(home, only).await? {
        for run in item["runs"].as_array().into_iter().flatten() {
            let mut run = run.clone();
            run["work_item_id"] = item["id"].clone();
            run["session_id"] = item["session_id"].clone();
            found.push(run);
        }
    }
    // An ID starts with its time.
    found.sort_by(|a, b| text(b, "run_id").cmp(text(a, "run_id")));
    if let Some(id) = wanted {
        let run = found.iter().find(|run| text(run, "run_id") == id);
        let run = run.ok_or_else(|| (2, format!("there is no run {id}")))?;
        println!("{}", serde_json::to_string_pretty(run).unwrap_or_default());
        return Ok(());
    }
    if matches!(action, Runs::List { json: true, .. }) {
        println!("{}", json!(found));
        return Ok(());
    }
    for run in &found {
        println!(
            "{}  {:<9}  {}  {}  {}",
            text(run, "run_id"),
            outcome(run),
            text(run, "admitted_at"),
            text(run, "work_item_id"),
            line(text(&run["definition"], "title"))
        );
    }
    Ok(())
}

async fn board(home: &Path, only: Option<&str>) -> Result<Vec<Value>, (u8, String)> {
    all(home, "work_item.board", json!({ "work_item_id": only })).await
}

async fn list(home: &Path, params: Value) -> Result<Vec<Value>, (u8, String)> {
    all(home, "gate.list", params).await
}

async fn all(home: &Path, method: &str, params: Value) -> Result<Vec<Value>, (u8, String)> {
    match call(home, method, params, None).await.map_err(fail)? {
        Value::Array(items) => Ok(items),
        _ => Err((1, "the daemon sent something else than a list".into())),
    }
}

fn outcome(run: &Value) -> &str {
    let steps = run["steps"].as_array();
    match (
        run["outcome"].as_str(),
        steps.and_then(|steps| steps.last()),
    ) {
        (Some(outcome), _) => outcome,
        (None, Some(step)) if step["phase"] == "sleeping" => "resting",
        (None, Some(step)) if step["phase"] == "held" => "waiting",
        _ => "running",
    }
}

fn text<'a>(from: &'a Value, key: &str) -> &'a str {
    from[key].as_str().unwrap_or_default()
}
