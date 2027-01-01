//! Which version of Sei a Space uses, and how it comes to a newer one.
use clap::{Subcommand, ValueEnum};
use sei_link::local::Connection;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Subcommand)]
pub enum Update {
    /// Show which version this Space uses, what is known about others, and what stops it from looking.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Look now whether there is a newer version. This downloads none.
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Download a newer version and check it. The one in use goes on.
    Get {
        #[command(flatten)]
        which: Which,
    },
    /// Have this Space use a newer version, and download it first if it is not here. Running turns go
    /// on. This is allowed whatever `sei update set` chose, and only this once.
    Apply {
        #[command(flatten)]
        which: Which,
        /// How many seconds running turns and background jobs may take to end first.
        #[arg(long, default_value_t = 0, value_name = "SECONDS")]
        wait: u64,
    },
    /// Choose what this Space does by itself about newer versions.
    Set {
        #[arg(required_unless_present = "channel")]
        policy: Option<Policy>,
        /// For how long a pause lasts.
        #[arg(long, required_if_eq("policy", "pause"), value_parser = clap::value_parser!(u16).range(1..=365))]
        days: Option<u16>,
        /// Which versions it is offered. Leaving `preview` does not go back to an older version.
        #[arg(long)]
        channel: Option<Channel>,
    },
}

#[derive(clap::Args)]
pub struct Which {
    /// The newest one that fits, if you name none.
    version: Option<String>,
    /// Agree to what it asks for that the one in use did not have.
    #[arg(long)]
    agree: bool,
    /// Take it from this folder, and not from the network. What is signed is checked all the same.
    #[arg(long, value_name = "FOLDER")]
    from: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Policy {
    /// Look once a day, and download what it finds.
    Auto,
    /// Look once a day, and say what it finds.
    Remind,
    /// Say and download nothing for some days, and then go on as before.
    Pause,
    /// Stay with the version in use. It still looks whether that one was withdrawn.
    Pin,
    /// Do not look at all.
    Off,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Channel {
    Stable,
    Preview,
}

fn named(value: &impl ValueEnum) -> String {
    let value = value.to_possible_value().expect("none is hidden");
    value.get_name().into()
}

fn params(which: &Which) -> std::io::Result<Value> {
    let from = which.from.as_deref().map(std::path::absolute).transpose()?;
    Ok(json!({ "version": which.version, "agree": which.agree, "from": from }))
}

pub async fn run(home: &Path, action: Update) -> Result<(), (u8, String)> {
    if let Update::Apply { which, .. } = &action
        && crate::remote::chosen().is_none()
        && sei_control::handover::restricted(home)
    {
        let wanted = params(which).map_err(|e| (1, e.to_string()))?;
        return crate::renew::repair(home, &wanted).await;
    }
    // One connection for all of it: the daemon that this started may end with the last one.
    let link = &mut crate::open(home).await.map_err(crate::fail)?;
    let (is, as_json) = match action {
        Update::Status { json } => (ask(link, "update.status", json!({})).await?, json),
        Update::Check { json } => (ask(link, "update.check", json!({})).await?, json),
        Update::Get { which } => {
            let params = params(&which).map_err(|e| (1, e.to_string()))?;
            (get(link, params).await?, false)
        }
        Update::Apply { which, wait } => return apply(home, link, &which, wait).await,
        Update::Set {
            policy,
            days,
            channel,
        } => {
            let params = json!({ "policy": policy.as_ref().map(named), "days": days,
                "channel": channel.as_ref().map(named) });
            (ask(link, "update.set", params).await?, false)
        }
    };
    match as_json {
        true => println!("{is}"),
        false => show(&is),
    }
    Ok(())
}

async fn ask(link: &mut Connection, method: &str, params: Value) -> Result<Value, (u8, String)> {
    let key = (method != "update.status").then(crate::new_key);
    let answer = link.call_keyed(method, params, key).await;
    answer.map_err(crate::fail)
}

/// The daemon gets it. If this command ends first, that goes on.
async fn get(link: &mut Connection, params: Value) -> Result<Value, (u8, String)> {
    use std::io::{IsTerminal, Write};
    ask(link, "update.prepare", params).await?;
    let seen = std::io::stderr().is_terminal();
    loop {
        let is = ask(link, "update.status", json!({})).await?;
        let going = &is["going"];
        if let (true, Some(size @ 1..)) = (seen, going["size"].as_u64()) {
            let part = going["got"].as_u64().unwrap_or_default() * 100 / size;
            let version = crate::line(going["version"].as_str().unwrap_or_default());
            let _ = write!(std::io::stderr(), "\rversion {version}: {part}%");
        }
        if going["ended"] == false {
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }
        if seen {
            let _ = writeln!(std::io::stderr());
        }
        return match going["why"].as_str() {
            Some(why) => Err((1, crate::line(why))),
            None => Ok(is),
        };
    }
}

async fn apply(
    home: &Path,
    link: &mut Connection,
    which: &Which,
    wait: u64,
) -> Result<(), (u8, String)> {
    let params = params(which).map_err(|e| (1, e.to_string()))?;
    get(link, params.clone()).await?;
    let to = ask(link, "update.approve", params).await?;
    let program = to["program"].as_str().unwrap_or_default();
    let without = to["workers_without"].as_array().into_iter().flatten();
    for name in without.filter_map(Value::as_str) {
        eprintln!(
            "{} will do no work for this Space until it has a version that fits.",
            crate::line(name)
        );
    }
    let ambient = crate::launch_env(false).map_err(|e| (1, e.to_string()))?;
    // The new one takes over, as with any other program, and says so.
    let done = crate::renew::change(home, program.as_ref(), wait, false, ambient).await;
    done.map_err(|(code, why)| (code, format!("the new version did not take over: {why}")))
}

fn show(is: &Value) {
    let text = |value: &Value| crate::line(value.as_str().unwrap_or_default());
    let time = |ms: &Value| -> Option<String> {
        let at = jiff::Timestamp::from_millisecond(ms.as_i64()?).ok()?;
        let at = at.to_zoned_datetime(jiff::tz::TimeZone::system());
        Some(at.strftime("%Y-%m-%d %H:%M").to_string())
    };
    println!("version      {}", text(&is["program"]["version"]));
    println!("program      {}", text(&is["program"]["path"]));
    if is["keeps_itself"] != true {
        println!(
            "renewed by   whoever installed it. {}",
            text(&is["own_way"])
        );
    }
    if let Some(why) = is["withdrawn"].as_object() {
        println!("withdrawn    yes. {}", text(&why["why"]));
        if why["begins_none_of"]
            .as_str()
            .is_some_and(|all| !all.is_empty())
        {
            println!("begins none  of these: {}", text(&why["begins_none_of"]));
        }
    }
    let until = (time(&is["until_ms"])).map_or_else(String::new, |at| format!(" until {at}"));
    println!(
        "policy       {}{until}, {}",
        text(&is["policy"]),
        text(&is["channel"])
    );
    match is["looks"] == true {
        true => println!("looks        once a day, at {}", text(&is["from"])),
        false => println!("looks        not by itself"),
    }
    for stop in is["stopped_by"].as_array().into_iter().flatten() {
        println!("because      {}", text(&stop["why"]));
    }
    println!(
        "last looked  {}",
        time(&is["looked_ms"]).unwrap_or_else(|| "never".into())
    );
    if let Some(why) = is["why"].as_str() {
        println!(
            "failed       {}: {}",
            time(&is["tried_ms"]).unwrap_or_default(),
            crate::line(why)
        );
    }
    let ready = &is["ready"];
    let found = if ready.is_null() { &is["found"] } else { ready };
    if found.is_null() {
        println!("newer        none is known");
        return;
    }
    let state = match (ready.is_null(), is["policy"] == "auto") {
        (true, _) => "not downloaded yet",
        (false, true) => {
            "downloaded and checked; it takes over by itself, or now with `sei update apply`"
        }
        (false, false) => "downloaded and checked; `sei update apply` changes to it",
    };
    println!("newer        {}, {state}", text(&found["version"]));
    for need in found["needs"].as_array().into_iter().flatten() {
        println!("asks for     {}", text(need));
    }
    if found["agreed"] == false {
        println!("agreed       no; `--agree` with `sei update apply` agrees to that");
    }
    if let Some(waits) = is["waits"].as_object() {
        println!("waits        {}", text(&waits["why"]));
    }
    if let Some(failed) = is["failed"].as_object() {
        let then = match failed["gave_up"] == true {
            true => "it is not tried again by itself",
            false => "it is tried again later",
        };
        println!(
            "did not come {} times: {}; {then}",
            failed["times"],
            text(&failed["why"])
        );
    }
}
