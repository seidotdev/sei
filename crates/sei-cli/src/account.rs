//! `sei account`: who pays for models, and which of them are at a limit.
use crate::{by_a_person, call, fail, line, new_key};
use serde_json::{Value, json};
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Account {
    /// Show each account, what was used of it, and until when one is at its limit.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Ask the next account of a harness first from now on. What runs already keeps its own.
    Rotate { harness: String },
    /// Say that an account works again, such as after you paid. What waited for it goes on, a few
    /// at a time.
    Reopen {
        harness: String,
        /// The credential in config.toml. Without one it is the harness's own login.
        credential: Option<String>,
    },
}

pub async fn run(home: &Path, action: Account) -> Result<(), (u8, String)> {
    match action {
        Account::List { json } => {
            let found = call(home, "account.list", json!({}), None).await;
            let found = found.map_err(fail)?;
            if json {
                println!("{found}");
                return Ok(());
            }
            let all = found["accounts"].as_array().map_or(&[][..], Vec::as_slice);
            if all.is_empty() {
                println!("no account was used yet");
            }
            let zone = found["zone"].as_str().unwrap_or("UTC");
            all.iter().for_each(|account| show(account, zone));
        }
        Account::Rotate { harness } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "harness": harness });
            let done = call(home, "account.rotate", params, Some(new_key())).await;
            println!("{} is asked first now", name(&done.map_err(fail)?["first"]));
        }
        Account::Reopen {
            harness,
            credential,
        } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "harness": harness, "account": credential });
            let done = call(home, "account.reopen", params, Some(new_key())).await;
            match done.map_err(fail)?["reopened"] == true {
                true => println!("what waited for it goes on"),
                false => println!("it was not at a limit"),
            }
        }
    }
    Ok(())
}

fn name(account: &Value) -> String {
    account.as_str().map_or("its own login".into(), line)
}

fn time(at: &Value, zone: &str) -> Option<String> {
    let at = jiff::Timestamp::from_second(at.as_i64()?).ok()?;
    let at = at.in_tz(zone).ok()?;
    Some(at.strftime("%Y-%m-%d %H:%M").to_string())
}

fn show(account: &Value, zone: &str) {
    let mut told = format!(
        "{}  {}",
        line(account["harness"].as_str().unwrap_or_default()),
        name(&account["account"])
    );
    if account["fallback"] == true {
        told.push_str("  only while the login is at its limit");
    }
    if account["first"] == true {
        told.push_str("  first");
    }
    match account["cost_microusd"].as_f64() {
        Some(cost) => told.push_str(&format!("  about ${:.2} in 24 hours", cost / 1e6)),
        None if account["without_cost"] == true => told.push_str("  cost unknown"),
        None => {}
    }
    println!("{told}");
    for limit in account["limits"].as_array().into_iter().flatten() {
        let of = limit["model"].as_str();
        let of = of.map_or(String::new(), |model| format!(" for {}", line(model)));
        match time(&limit["until"], zone) {
            Some(until) => println!("    at its limit{of} until {until}"),
            None => println!("    used up{of}, and nobody said until when"),
        }
    }
    for window in account["windows"].as_array().into_iter().flatten() {
        println!(
            "    {}: {}% used, again from {}",
            line(window["name"].as_str().unwrap_or_default()),
            window["used_percent"],
            time(&window["until"], zone).unwrap_or_default()
        );
    }
    if let Some(waiting) = account["waiting"].as_u64().filter(|n| *n > 0) {
        println!("    {waiting} runs wait for it");
    }
}
