//! `sei mode`: whether you are there, and what may be used up while you are not.
use crate::{by_a_person, call, fail, line, new_key};
use serde_json::{Value, json};
use std::path::Path;

/// Say whether you are there, or show it. It changes when Sei interrupts you and how much starts
/// by itself. Nothing is ever approved for you.
#[derive(clap::Args)]
pub struct Mode {
    to: Option<Presence>,
    /// Start no more turns once this much is used while you are away, as estimated.
    #[arg(long, value_name = "USD", value_parser = crate::tasks::usd)]
    budget_usd: Option<sei_types::policy::SpendingLimit>,
    /// Start nothing more by itself while so many Tasks are being worked on.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    max_workers: Option<u32>,
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum Presence {
    /// You are at this machine, so your other devices stay quiet.
    Active,
    /// You are there, but only what cannot wait interrupts you.
    Quiet,
    /// You are away. Your devices are told what waits for you.
    Afk,
}

pub async fn run(home: &Path, asked: Mode) -> Result<(), (u8, String)> {
    let limited = asked.budget_usd.is_some() || asked.max_workers.is_some();
    if limited && asked.to != Some(Presence::Afk) {
        return Err((
            2,
            "limits are for the time that you are away: `sei mode afk`".into(),
        ));
    }
    let found = match asked.to {
        None => call(home, "attention.get", json!({}), None).await,
        Some(to) => {
            by_a_person().map_err(fail)?;
            let mode = match to {
                Presence::Active => "active",
                Presence::Quiet => "quiet",
                Presence::Afk => "afk",
            };
            let most = asked.budget_usd.map(|usd| (usd.usd() * 1e6).round() as i64);
            let params =
                json!({ "mode": mode, "budget_microusd": most, "max_workers": asked.max_workers });
            call(home, "attention.set_mode", params, Some(new_key())).await
        }
    };
    let found = found.map_err(fail)?;
    if asked.json {
        println!("{found}");
        return Ok(());
    }
    println!("mode: {}", found["mode"].as_str().unwrap_or_default());
    if let Some(most) = found["budget_microusd"].as_f64() {
        println!("  up to about ${:.2} until you are back", most / 1e6);
    }
    if let Some(most) = found["max_workers"].as_u64() {
        println!("  nothing more starts by itself while {most} Tasks are being worked on");
    }
    if found["brief"].is_object() {
        brief(&found["brief"]);
    }
    Ok(())
}

fn brief(of: &Value) {
    println!("since {}:", of["since"].as_str().unwrap_or_default());
    if of["stopped"] == true {
        println!("  an emergency stop is in force: `sei estop --status`");
    }
    match of["decisions"].as_u64() {
        Some(count) if count > 0 => println!("  {count} waiting for you: `sei needs-you`"),
        _ => println!("  nothing waits for you"),
    }
    for one in of["blockers"].as_array().into_iter().flatten() {
        let text = |at: usize| line(one[at].as_str().unwrap_or_default());
        println!("    {}  {}", text(0), text(1));
    }
    let done = &of["finished"];
    let least = if of["without_cost"] == true {
        "at least "
    } else {
        ""
    };
    println!(
        "  {} Tasks completed, {} deliveries, {} failed runs, {least}about ${:.2} used",
        done["tasks"],
        done["delivered"],
        done["failed_runs"],
        of["spent_microusd"].as_f64().unwrap_or_default() / 1e6
    );
    for name in done["names"].as_array().into_iter().flatten() {
        println!("    {}", line(name.as_str().unwrap_or_default()));
    }
}
