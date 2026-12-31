//! `sei talk`: which agents may talk to each other, and what they said.
use super::{LinkError, by_a_person, call, line};
use serde_json::{Value, json};
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Talk {
    /// Let the agents that coordinate two projects, or all that work for a Goal, tell and ask each
    /// other things.
    Allow {
        /// The full IDs of the two projects.
        #[arg(
            num_args = 2,
            required_unless_present = "goal",
            conflicts_with = "goal"
        )]
        projects: Vec<String>,
        #[arg(long)]
        goal: Option<String>,
        /// Do it. Without this, you see what they could then read and who pays.
        #[arg(long)]
        yes: bool,
    },
    /// Take one back, by the number that `sei talk list` shows.
    End {
        number: String,
        /// Do it. Without this, you see which questions would end.
        #[arg(long)]
        yes: bool,
    },
    /// Show what is allowed and what agents said to each other, newest first.
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

pub async fn talk(home: &Path, action: Talk) -> Result<(), LinkError> {
    match action {
        Talk::Allow {
            projects,
            goal,
            yes,
        } => {
            by_a_person()?;
            let params = match &goal {
                Some(goal) => json!({ "goal_id": goal, "look": !yes }),
                None => json!({ "project_id": projects[0], "other": projects[1], "look": !yes }),
            };
            let one = call(home, "talk.allow", params, None).await?;
            if yes {
                println!("{}", allowed(&one));
                return Ok(());
            }
            println!("{}", who(&one));
            println!(
                "{}",
                if goal.is_some() {
                    OF_A_GOAL
                } else {
                    OF_PROJECTS
                }
            );
            println!("{NOTHING_YET}");
        }
        Talk::End { number, yes } => {
            by_a_person()?;
            let params = json!({ "grant_id": number, "look": !yes });
            let all = call(home, "talk.end", params, None).await?;
            for one in all["messages"].as_array().into_iter().flatten() {
                let text = |name: &str| line(one[name].as_str().unwrap_or_default());
                let what = match (one["stays"] == true, one["kind"] == "question") {
                    (true, _) => "goes on, because something else that you allowed covers it",
                    (false, true) => "ends without an answer",
                    (false, false) => "is not told",
                };
                println!(
                    "{}  {} -> {}  {what}  {}",
                    text("id"),
                    text("from"),
                    text("to"),
                    text("text")
                );
            }
            match yes {
                true => println!("{number} is over"),
                false => println!("{NOTHING_YET}"),
            }
        }
        Talk::List { project, json } => {
            let params = json!({ "project_id": project });
            let all = call(home, "talk.list", params, None).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&all).unwrap_or_default());
                return Ok(());
            }
            let each = |of: &str| all[of].as_array().cloned().unwrap_or_default();
            for one in each("allowed") {
                println!("{}", allowed(&one));
            }
            for one in each("messages") {
                let text = |value: &Value| line(value.as_str().unwrap_or_default());
                println!(
                    "{}  {}  {} -> {}  {}  {}",
                    text(&one["at"]),
                    text(&one["id"]),
                    text(&one["from"]["name"]),
                    text(&one["to"]["name"]),
                    text(&one["state"]),
                    text(&one["text"])
                );
                if one["answer"].is_string() {
                    let late = if one["late"] == true {
                        "too late: "
                    } else {
                        ""
                    };
                    println!("    {late}{}", text(&one["answer"]));
                }
            }
        }
    }
    Ok(())
}

const OF_A_GOAL: &str = "\
Each of them, and whoever works for this Goal later, could then:
  read the title and state of the Tasks for it in these projects, and what those found and delivered,
    also if the project does not share results
  ask another one, which is answered from that and, within one project, from what was said in its Session
    if that was only ever about this Goal
Answers count for the budget of the Goal. Nobody gets work, a permission or your private conversations.";

const OF_PROJECTS: &str = "\
Each of the two could then ask the other, which is answered only from results that its project shares.
Answers count for the Task or the Bot that asks. Work, permissions, notes and conversations stay apart.";

const NOTHING_YET: &str = "Nothing was changed. Run this again with --yes to do it.";

fn allowed(one: &Value) -> String {
    let id = one["id"].as_str().unwrap_or_default();
    format!("{id}  {} may talk to each other", who(one))
}

fn who(one: &Value) -> String {
    let text = |value: &Value| line(value.as_str().unwrap_or_default());
    let projects = one["projects"].as_array().into_iter().flatten();
    let projects: Vec<_> = projects.map(|project| text(&project["name"])).collect();
    match one["goal"].as_str() {
        Some(goal) => format!(
            "all that work for \"{}\" ({goal}) in {}",
            text(&one["goal_title"]),
            projects.join(", ")
        ),
        None => format!("those that coordinate {}", projects.join(" and ")),
    }
}
