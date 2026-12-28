//! Signing in for the official relay, once for a Space. Its devices never sign in.
use clap::Subcommand;
use sei_link::local::LinkError;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Subcommand)]
pub enum Relay {
    /// Sign in for the official relay, in any browser on any device. Devices that are paired
    /// already need no new pairing.
    Login,
    /// Leave the official relay. Paired devices, the account and everything else stay.
    Logout,
    /// Show which relay this Space uses and how it goes, and the ID by which a relay of your own
    /// can let it in.
    Status {
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(home: &Path, action: Relay) -> Result<(), LinkError> {
    crate::remote::here_only()?;
    match action {
        Relay::Login => {
            let made = crate::call(home, "relay.login", json!({}), None).await?;
            let text = |key: &str| made[key].as_str().unwrap_or_default();
            println!(
                "Open {} in any browser, also on another device, and sign in.\n\
                 Then enter this code there:\n\n    {}\n\n\
                 Go on only if that page shows the same code and this fingerprint:\n\n    {}\n",
                text("address"),
                text("code"),
                text("fingerprint"),
            );
            println!("Waiting for you. Nobody else can use the code for another Space.");
            let wait = json!({ "login": made["login"], "until": made["until"],
                "interval": made["interval"], "wait": true });
            let done = crate::call(home, "relay.collect", wait, None).await?;
            println!(
                "Signed in. Paired devices can reach this Space through {} from now on. Those that \
                 are connected know it already. One that is away finds it with `sei space retry \
                 <name>`, or when its user has its app try again.",
                done["relay"].as_str().unwrap_or_default()
            );
        }
        Relay::Logout => {
            let done = crate::call(home, "relay.logout", json!({}), None).await?;
            match done["signed_out"] == true {
                true => println!(
                    "Signed out. This Space leaves the official relay within a minute: that long it \
                     tells devices there."
                ),
                false => println!("This Space was not signed in."),
            }
            if let Some(relay) = done["relay"].as_str() {
                println!("Devices reach it through {relay}.");
            }
        }
        Relay::Status { json: as_json } => {
            let is = crate::call(home, "relay.status", json!({}), None).await?;
            if as_json {
                println!("{is}");
                return Ok(());
            }
            let text = |key: &str| is[key].as_str().unwrap_or_default();
            println!("relay        {}", is["relay"].as_str().unwrap_or("none"));
            let signed_in = match (is["signed_in"] == true, is["official"] == true) {
                (true, true) => "yes",
                (true, false) => "yes, and another relay is used",
                (false, _) => "no; `sei relay login` does it",
            };
            println!("signed in    {signed_in}");
            let state = |is: &Value| {
                let state = match is["state"].as_str().unwrap_or_default() {
                    "off" => "no relay is used",
                    "unused" => "not connected, because no device is paired",
                    "failed" => "not connected, because the relay does not answer:",
                    "refused" => "not connected, because the relay says",
                    state => state,
                };
                format!("{state} {}", is["why"].as_str().unwrap_or_default())
            };
            println!("connection   {}", state(&is));
            for other in is["others"].as_array().into_iter().flatten() {
                println!(
                    "relay        {}",
                    other["relay"].as_str().unwrap_or_default()
                );
                println!("connection   {}", state(other));
            }
            println!("endpoint ID  {}", text("endpoint_id"));
        }
    }
    Ok(())
}
