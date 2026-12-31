//! `sei tasks race` and what follows from it: the same Task given to several, and the one that a
//! person goes on with.
use crate::{by_a_person, call, fail, line, new_key};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

type Done = Result<(), (u8, String)>;

#[derive(clap::Args)]
#[group(requires = "race")]
pub struct RaceRules {
    /// Start from this commit or branch instead of the one that the project's folder is on.
    #[arg(long, value_name = "COMMIT")]
    from: Option<String>,
    /// Let all of them start with this changed file or folder as it is now, although it is not
    /// committed. `.` takes every change. Repeat for each.
    #[arg(long, value_name = "PATH")]
    include: Vec<String>,
    /// The check fails now, and to make it pass is what they are asked for. Otherwise nobody
    /// repairs, or is blamed for, what fails before anybody began.
    #[arg(long)]
    fails_now: bool,
    /// Pick without asking you if exactly one passes the check and all others clearly fail it. It
    /// is not delivered by that.
    #[arg(long)]
    auto_pick: bool,
    /// Let them work in ordinary checkouts instead of sandboxes. These share one Git repository, so
    /// a candidate could look at what another one did.
    #[arg(long)]
    no_sandbox: bool,
}

impl RaceRules {
    pub fn asked(&self, task: &str, with: &[String]) -> Value {
        json!({ "work_item_id": task, "with": with, "from": self.from, "include": self.include,
            "fails_now": self.fails_now, "auto_pick": self.auto_pick, "sandbox": !self.no_sandbox })
    }
}

fn text<'a>(of: &'a Value, key: &str) -> &'a str {
    of[key].as_str().unwrap_or_default()
}

fn list<'a>(of: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    of[key].as_array().into_iter().flatten()
}

/// Start it, and unless `no_wait` say so, wait until nobody works on it any more. Exits 0 only if
/// a candidate did what was asked.
pub async fn start(home: &Path, asked: Value, (no_wait, as_json): (bool, bool)) -> Done {
    let auto = asked["auto_pick"] == true;
    if auto {
        by_a_person().map_err(fail)?;
    }
    let race = call(home, "race.start", asked, Some(new_key())).await;
    let mut race = race.map_err(fail)?;
    if !as_json {
        println!("race {}", text(&race, "task_id"));
        let left: Vec<_> = list(&race, "left_out").filter_map(Value::as_str).collect();
        if !left.is_empty() {
            println!(
                "{} changed files are not in it, since they are not committed; `--include` adds them:",
                left.len()
            );
            for path in left.iter().take(10) {
                println!("    {}", line(path));
            }
        }
    }
    if !no_wait {
        let id = text(&race, "task_id").to_owned();
        while race["over"] != true && race["picked"].is_null() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            race = get(home, &id).await?;
        }
    }
    show(&race, as_json);
    let good = |c: &Value| matches!(text(c, "verdict"), "passed" | "unchecked");
    let never = list(&race, "candidates").all(|c| c["verdict"] == "not_started");
    if never {
        return Err((1, "no candidate started".into()));
    }
    match no_wait || list(&race, "candidates").any(good) {
        true => Ok(()),
        false => Err((1, "no candidate did what was asked".into())),
    }
}

async fn get(home: &Path, race: &str) -> Result<Value, (u8, String)> {
    let race = call(home, "race.get", json!({ "work_item_id": race }), None).await;
    race.map_err(fail)
}

pub async fn compare(home: &Path, race: &str, as_json: bool) -> Done {
    show(&get(home, race).await?, as_json);
    Ok(())
}

pub async fn pick(home: &Path, candidate: &str, seen: &str, stop_others: bool) -> Done {
    by_a_person().map_err(fail)?;
    let asked = json!({ "work_item_id": candidate, "version": seen, "stop_others": stop_others });
    let race = call(home, "race.pick", asked, Some(new_key())).await;
    let race = race.map_err(fail)?;
    let of = list(&race, "candidates").find(|c| c["task_id"] == candidate);
    let session = of.map_or("", |c| text(c, "session_id"));
    println!(
        "picked {candidate}. Go on in its Session with `sei -r {session}`; `sei tasks complete {candidate}` accepts it"
    );
    Ok(())
}

pub async fn unpick(home: &Path, race: &str) -> Done {
    by_a_person().map_err(fail)?;
    let asked = json!({ "work_item_id": race });
    let race = call(home, "race.unpick", asked, Some(new_key())).await;
    show(&race.map_err(fail)?, false);
    Ok(())
}

pub async fn auto_pick(home: &Path, race: &str, on: bool) -> Done {
    if on {
        by_a_person().map_err(fail)?;
    }
    let asked = json!({ "work_item_id": race, "on": on });
    let done = call(home, "race.auto_pick", asked, Some(new_key())).await;
    done.map(drop).map_err(fail)
}

/// A verdict as a person reads it.
pub fn plain(verdict: &str) -> &str {
    match verdict {
        "not_started" => "not started",
        "failed_at_start" => "fails like the start",
        "changed_check" => "changed the check",
        "conflict" => "passes and fails",
        "timed_out" => "timed out",
        "unverified" => "not verified",
        "unchecked" => "done, no check",
        verdict => verdict,
    }
}

fn show(race: &Value, as_json: bool) {
    if as_json {
        println!("{race}");
        return;
    }
    let version: String = text(race, "version").chars().take(8).collect();
    println!(
        "{}  round {}  version {version}",
        line(text(race, "title")),
        race["round"]
    );
    println!("all started from {}", text(race, "start"));
    if race["sandbox"] == false {
        println!(
            "not independent: they work in ordinary checkouts, where each could see what the others do"
        );
    }
    if let Some(start) = race["baseline"]["status"].as_str() {
        println!("the check at the start: {}", plain(start));
    }
    let mut trees: Vec<&str> = Vec::new();
    for c in list(race, "candidates") {
        let model = c["model"]
            .as_str()
            .map_or(String::new(), |m| format!(" on {m}"));
        let mark = if race["picked"] == c["task_id"] {
            "*"
        } else {
            " "
        };
        println!(
            "{mark} {}  {}{model}: {}",
            text(c, "task_id"),
            text(c, "harness"),
            plain(text(c, "verdict"))
        );
        if let Some(why) = c["reason"].as_str() {
            println!("    {}", line(why));
        }
        if let Some(session) = c["session_id"].as_str() {
            let cost = c["cost_microusd"].as_f64().unwrap_or_default() / 1e6;
            let least = if c["without_cost"] == true {
                "at least "
            } else {
                ""
            };
            println!(
                "    {session}  {} s  {least}${cost:.2}  {} tokens  {} repairs",
                c["duration_ms"].as_i64().unwrap_or_default() / 1000,
                c["tokens"],
                c["repairs"]
            );
        }
        let judged = &c["judged"];
        if let Some(tree) = judged["tree"].as_str().filter(|tree| !tree.is_empty()) {
            match trees.iter().position(|other| *other == tree) {
                Some(_) => println!("    left the same files as one above"),
                None => println!(
                    "    {} files changed, +{} -{}",
                    judged["files"], judged["insertions"], judged["deletions"]
                ),
            }
            trees.push(tree);
        }
        for path in list(judged, "changed").filter_map(Value::as_str).take(10) {
            println!("    changed the check in {}", line(path));
        }
        if let Some(how) = judged["with_added"].as_str() {
            let added = judged["added"].as_array().map_or(0, Vec::len);
            println!(
                "    added {added} test files; with these, the check: {}",
                plain(how)
            );
        }
        if c["review"].is_object() {
            crate::tasks::reviewed(&c["review"], |told| println!("    {told}"));
        }
        match c["stopping"].as_str() {
            Some("asked") => println!("    asked to stop; nobody saw it stop yet"),
            Some("held") => println!("    somebody took it over, so it was not stopped"),
            Some(_) => println!("    stopped"),
            None => {}
        }
    }
}
