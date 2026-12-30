//! `sei estop`: stop everything at once, see what it reached, and release it.
use crate::{by_a_person, call, fail, line, new_key};
use serde_json::{Value, json};
use std::path::Path;

/// Stop the whole Space, or one Goal. Without `--release` or `--status` it stops at once.
#[derive(clap::Args)]
pub struct Estop {
    /// How far it reaches.
    #[arg(default_value = "space")]
    scope: Scope,
    /// The full ID of the Goal.
    #[arg(required_if_eq("scope", "goal"))]
    goal: Option<String>,
    /// Show the stops in force, and what is known of the work they found.
    #[arg(long, conflicts_with_all = ["goal", "release"])]
    status: bool,
    /// End the stop, once you looked at it. Nothing that was stopped starts again by itself.
    #[arg(long, requires = "at")]
    release: bool,
    /// The time of the stop that you looked at, as `--status` shows it.
    #[arg(long, value_name = "TIME", requires = "release")]
    at: Option<String>,
    /// Suspended permissions that may hold again, by ID. The others stay suspended.
    #[arg(long, value_name = "ID", value_delimiter = ',', requires = "release")]
    restore: Vec<String>,
    #[arg(long, conflicts_with = "release")]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum Scope {
    Space,
    Goal,
}

type Done = Result<(), (u8, String)>;

pub async fn run(home: &Path, asked: Estop) -> Done {
    if asked.status {
        let status = (call(home, "estop.status", json!({}), None).await).map_err(fail)?;
        if asked.json {
            println!("{status}");
            return Ok(());
        }
        let stops = status["stops"].as_array().into_iter().flatten();
        if stops.clone().next().is_none() {
            println!("nothing is stopped");
        }
        stops.for_each(show);
        return Ok(());
    }
    if asked.scope == Scope::Space && asked.goal.is_some() {
        return Err((2, "stopping the Space takes no ID".into()));
    }
    let mut params = json!({ "goal_id": asked.goal });
    if asked.release {
        by_a_person().map_err(fail)?;
        params["at"] = json!(asked.at);
        params["restore"] = json!(asked.restore);
        (call(home, "estop.release", params, Some(new_key())).await).map_err(fail)?;
        println!("released. What was stopped does not start again by itself");
        return Ok(());
    }
    let done = call(home, "estop.trigger", params, Some(new_key())).await;
    let stop = &done.map_err(fail)?["stop"];
    match asked.json {
        true => println!("{stop}"),
        false => show(stop),
    }
    let ended = |turn: &Value| turn["state"] == "stopped";
    let turns = stop["turns"].as_array();
    match turns.is_none_or(|turns| turns.iter().all(ended)) {
        true => Ok(()),
        false => Err((
            1,
            "nothing new starts, but not all of the work was seen to end; look at it before you \
             release the stop"
                .into(),
        )),
    }
}

fn show(stop: &Value) {
    let text = |of: &Value, key: &str| line(of[key].as_str().unwrap_or_default());
    let each = |key: &str| stop[key].as_array().cloned().unwrap_or_default();
    if stop.is_null() {
        return println!("somebody released the stop meanwhile");
    }
    let (what, goal) = match (stop["goal_id"].as_str(), stop["project_id"].as_str()) {
        (Some(id), _) => (format!("Goal {id}"), format!(" goal {id}")),
        (_, Some(id)) => (format!("project {id}"), String::new()),
        _ => ("the Space".into(), String::new()),
    };
    let at = text(stop, "at");
    println!("{what} is stopped since {at}");
    for turn in each("turns") {
        let state = match turn["state"].as_str() {
            Some("stopped") => "stopped",
            Some("frozen") => "did not answer, and is suspended",
            Some("unknown") => "nobody saw how it ended",
            _ => "not seen to stop",
        };
        println!(
            "  {}  {state}  {}",
            text(&turn, "session_id"),
            text(&turn, "title")
        );
    }
    for action in each("outside") {
        let state = match action["state"].as_str() {
            Some("pending") => "held, not sent",
            Some("sent") => "went out",
            Some("sending" | "unknown") => "may have gone out; look there",
            _ => "not sent",
        };
        println!(
            "  outside action {}  {state}",
            text(&action, "operation_id")
        );
    }
    for grant in each("suspended") {
        println!(
            "  suspended permission {}  of {}: {}",
            text(&grant, "id"),
            text(&grant, "bot_id"),
            text(&grant, "allows")
        );
    }
    match stop["project_id"].as_str() {
        Some(id) => println!("let it go on with `sei project resume {id}`"),
        None => println!("release it with `sei estop{goal} --release --at {at}`"),
    }
}

/// `sei project pause`: the same stop, of one project.
pub async fn pause(home: &Path, project: &str) -> Result<(), crate::LinkError> {
    let params = json!({ "project_id": project });
    show(&call(home, "estop.trigger", params, Some(new_key())).await?["stop"]);
    Ok(())
}

pub async fn resume(home: &Path, project: &str) -> Result<(), crate::LinkError> {
    by_a_person()?;
    let status = call(home, "estop.status", json!({}), None).await?;
    let mut stops = status["stops"].as_array().into_iter().flatten();
    let Some(stop) = stops.find(|stop| stop["project_id"] == project) else {
        println!("project {project} is not paused");
        return Ok(());
    };
    show(stop);
    let params = json!({ "project_id": project, "at": stop["at"] });
    call(home, "estop.release", params, Some(new_key())).await?;
    println!("it goes on. What was stopped starts again only when you or its Bot runs it");
    Ok(())
}
