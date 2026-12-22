//! Using a Space from another machine, and letting other machines use this one.
use clap::{Subcommand, ValueEnum};
use sei_link::{local::LinkError, offer::Offer, spaces};
use sei_types::schema::DeviceKind;
use serde_json::json;
use std::{io, path::Path, sync::OnceLock};

/// The Space on another machine this command is for, if any.
static CHOSEN: OnceLock<Option<String>> = OnceLock::new();

pub fn choose(name: Option<String>) {
    let _ = CHOSEN.set(name.filter(|name| name != "local"));
}

pub fn chosen() -> Option<&'static str> {
    CHOSEN.get()?.as_deref()
}

#[derive(Subcommand)]
pub enum Device {
    /// Invite one device. The link works once, for five minutes. Whoever has it gets access.
    Pair {
        /// Also let devices reach this Space through the relay, from now on.
        #[arg(long)]
        relay: bool,
        /// Only `owner`: your own device.
        #[arg(long)]
        preset: Option<String>,
        /// Give access to these projects and Sessions only, by their full IDs.
        #[arg(long, value_delimiter = ',', value_name = "ID,...")]
        scope: Option<Vec<String>>,
        /// What to call the device, instead of what it calls itself.
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List paired devices, also the revoked ones.
    List {
        #[arg(long)]
        json: bool,
    },
    /// End a device's access at once. Work that runs goes on; what it sent that still waits is
    /// paused.
    Revoke {
        device_id: String,
        #[arg(long, value_enum)]
        reason: Option<Reason>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum Reason {
    LostDevice,
    ManualRevoke,
    Rotated,
}

#[derive(Subcommand)]
pub enum Space {
    /// Accept an invitation from `sei device pair` on another machine.
    Add {
        link: String,
        /// What to call that Space here.
        #[arg(long)]
        name: String,
        /// What that Space calls this device.
        #[arg(long)]
        label: Option<String>,
    },
    /// List the paired Spaces.
    List,
    /// Forget a Space here. Revoke this device there as well.
    Remove { name: String },
}

#[derive(Subcommand)]
pub enum Host {
    /// Try every way to a paired Space, and say how each one went.
    Ping { name: String },
}

pub async fn device(home: &Path, action: Device) -> Result<(), LinkError> {
    match action {
        Device::Pair {
            relay,
            preset,
            scope,
            label,
            json: as_json,
        } => {
            let params =
                json!({ "relay": relay, "preset": preset, "scope": scope, "label": label });
            let made = crate::call(home, "device.pair_create", params, None).await?;
            if as_json {
                println!("{made}");
                return Ok(());
            }
            let link = made["link"].as_str().unwrap_or_default();
            use io::IsTerminal;
            if io::stdout().is_terminal()
                && let Ok(code) = qrcode::QrCode::new(link)
            {
                let drawn = code.render::<qrcode::render::unicode::Dense1x2>().build();
                println!("{drawn}\n");
            }
            println!("{link}\n");
            eprintln!(
                "Open it on the device you want to pair, or run `sei space add <link> --name \
                 <name>` there. It works once, for 5 minutes, and gives access to whoever has it."
            );
            if let Some(why) = made["direct_error"].as_str() {
                eprintln!("Only the relay can be used: {why}");
            }
        }
        Device::List { json: as_json } => {
            let found = crate::call(home, "device.list", json!({}), None).await?;
            if as_json {
                println!("{found}");
                return Ok(());
            }
            for device in found["devices"].as_array().into_iter().flatten() {
                let text = |key: &str| device[key].as_str().unwrap_or("-").to_owned();
                let whole = |grant: &serde_json::Value| !grant["target"]["space"].is_null();
                let grants = device["scopes_json"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice);
                let access = match () {
                    _ if !device["revoked_at"].is_null() => "revoked",
                    _ if grants.iter().any(whole) => "whole Space",
                    _ => "limited",
                };
                println!(
                    "{}  {}  {}  {access}  last seen {} ({})",
                    text("id"),
                    text("label"),
                    text("device_kind"),
                    text("last_seen_at"),
                    text("last_transport"),
                );
            }
        }
        Device::Revoke { device_id, reason } => {
            let reason = reason.and_then(|reason| reason.to_possible_value());
            let reason = reason.map(|reason| reason.get_name().to_owned());
            let params = json!({ "device_id": device_id, "reason": reason });
            crate::call(home, "device.revoke", params, None).await?;
            println!("Revoked {device_id}.");
        }
    }
    Ok(())
}

pub async fn space(home: &Path, action: Space) -> Result<(), LinkError> {
    match action {
        Space::Add { link, name, label } => {
            let offer = Offer::parse(&link)?;
            let label = label
                .or_else(|| nix::unistd::gethostname().ok()?.into_string().ok())
                .unwrap_or_else(|| "sei".into());
            spaces::pair(home, &offer, &name, &label, DeviceKind::Cli).await?;
            println!("Paired. Use it with `--host {name}`, such as `sei agents --host {name}`.");
        }
        Space::List => {
            for known in spaces::list(home)? {
                let relay = known.paths.relay.map(|relay| relay.url);
                let ways: Vec<_> = known.paths.direct.into_iter().chain(relay).collect();
                println!("{}  {}", known.name, ways.join("  "));
            }
        }
        Space::Remove { name } => {
            spaces::remove(home, &name)?;
            println!("Forgot {name}. Revoke this device there with `sei device revoke`.");
        }
    }
    Ok(())
}

pub async fn host(home: &Path, action: Host) -> Result<(), LinkError> {
    let Host::Ping { name } = action;
    let (probes, made) = spaces::probe(home, &name).await?;
    for probe in probes {
        println!(
            "{}  {}  {}",
            json!(probe.path).as_str().unwrap_or_default(),
            probe.address,
            probe.result
        );
    }
    made.map(|_| ())
}
