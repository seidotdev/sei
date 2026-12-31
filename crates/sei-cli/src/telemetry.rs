//! What Sei tells its makers about how a Space is used.
use clap::Subcommand;
use sei_link::local::{Connection, LinkError};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Subcommand)]
pub enum Telemetry {
    /// Show whether anything is counted and sent, and what stops it.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Show exactly what waits to be sent. This sends nothing.
    Preview {
        #[arg(long)]
        json: bool,
    },
    /// Turn it on for this Space. Only what happens from now on counts.
    On,
    /// Turn it off for this Space, and delete what waits here.
    Off,
}

/// The first command that finds a Space whose Owner was not told something tells them. An agent that
/// runs `sei` is not who has to know.
pub async fn tell(connection: &mut Connection) {
    if crate::by_agent() {
        return;
    }
    use std::io::Write;
    for (notice, told) in [
        ("telemetry_notice", "telemetry.told"),
        ("update_notice", "update.told"),
    ] {
        let Some(notice) = connection.ready[notice].as_str() else {
            continue;
        };
        if writeln!(std::io::stderr(), "{notice}\n").is_ok() {
            // If this does not arrive, the next command tells them again.
            let _ = connection.call(told, json!({})).await;
        }
    }
}

pub async fn run(home: &Path, action: Telemetry) -> Result<(), LinkError> {
    let (is, as_json) = match action {
        Telemetry::Status { json } => ("telemetry.status", json),
        Telemetry::Preview { json } => ("telemetry.preview", json),
        Telemetry::On | Telemetry::Off => {
            let on = matches!(action, Telemetry::On);
            let is = crate::call(
                home,
                "telemetry.set",
                json!({ "on": on }),
                Some(crate::new_key()),
            )
            .await?;
            match on {
                true => println!("Turned on for this Space."),
                false => println!("Turned off for this Space. What waited here is deleted."),
            }
            if on {
                show(&is);
            }
            return Ok(());
        }
    };
    let is = crate::call(home, is, json!({}), None).await?;
    if as_json {
        println!("{is}");
        return Ok(());
    }
    show(&is);
    for event in is["events"].as_array().into_iter().flatten() {
        println!("{event}");
    }
    Ok(())
}

fn show(is: &Value) {
    match is["active"] == true {
        true => println!(
            "active       sent to {}",
            is["to"].as_str().unwrap_or_default()
        ),
        false => println!("active       no, nothing is counted or sent"),
    }
    let day = |ms: &Value| -> Option<String> {
        let at = jiff::Timestamp::from_millisecond(ms.as_i64()?).ok()?;
        Some(at.strftime("%Y-%m-%d").to_string())
    };
    if let Some(number) = is["number"].as_str() {
        println!("number       {number}");
    }
    if let Some(waiting) = is["waiting"].as_i64().filter(|n| *n > 0) {
        let expires = day(&is["first_expires_ms"]).unwrap_or_default();
        println!("waiting      {waiting}; the oldest is deleted unsent on {expires}");
    }
    if let (Some(later), Some(until)) = (is["later"].as_i64(), day(&is["later_until_ms"])) {
        println!(
            "later        {later} of them, because the service takes no more runs until {until}"
        );
    }
    if let Some(why) = is["failing"].as_str() {
        println!("not sent     {why}; it is tried again");
    }
    for stop in is["stopped_by"].as_array().into_iter().flatten() {
        println!("because      {}", stop["why"].as_str().unwrap_or_default());
    }
}
