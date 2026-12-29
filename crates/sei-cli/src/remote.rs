//! Using a Space from another machine, and letting other machines use this one.
use clap::{Subcommand, ValueEnum};
use sei_control::transfer::{self, Imported, To};
use sei_link::{local::LinkError, notice, offer::Offer, spaces};
use sei_types::schema::DeviceKind;
use serde_json::json;
use std::{
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The Space on another machine this command is for, if any.
static CHOSEN: OnceLock<Option<String>> = OnceLock::new();

/// `--host`, or else what `sei space switch` chose. If that cannot be read, no other Space is
/// used in its place.
pub fn choose(home: &Path, name: Option<String>) -> io::Result<()> {
    let name = match name {
        None => spaces::current(home)?,
        named => named,
    };
    let _ = CHOSEN.set(name.filter(|name| name != "local"));
    Ok(())
}

/// The official relays. Tests have their own.
fn official() -> Vec<String> {
    let test = |name| std::env::var(name).ok().filter(|_| cfg!(debug_assertions));
    let own = test("SEI_TEST_LOOPBACK").and_then(|_| test("SEI_TEST_OFFICIAL"));
    let own = own.map(|all| all.split(' ').skip(1).map(str::to_owned).collect());
    own.unwrap_or_else(|| spaces::OFFICIALS.iter().map(|&url| url.into()).collect())
}

pub fn chosen() -> Option<&'static str> {
    CHOSEN.get()?.as_deref()
}

#[derive(Subcommand)]
pub enum Device {
    /// Invite one device. The link works once, for five minutes. Whoever has it gets access.
    Pair {
        /// Let a device that was paired before an upgrade in again, by the ID that `sei device list`
        /// gives. It keeps its name, its rights and all that it set up.
        #[arg(long, value_name = "ID", conflicts_with_all = ["preset", "scope", "allow", "label"])]
        replace: Option<String>,
        /// Only `owner`: your own device.
        #[arg(long)]
        preset: Option<String>,
        /// Give access to these projects and Sessions only, by their full IDs.
        #[arg(long, value_delimiter = ',', value_name = "ID,...")]
        scope: Option<Vec<String>>,
        /// Give exactly these rights, or `all`, instead of the usual ones.
        #[arg(long, value_delimiter = ',', value_name = "RIGHT,...")]
        allow: Option<Vec<String>>,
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
    /// Give a paired device exactly these rights from now on. Its connection ends, and it comes
    /// back with them.
    Access {
        device_id: String,
        /// Such as `workspace.read,gate.approve`, or `all`.
        #[arg(long, value_delimiter = ',', value_name = "RIGHT,...", required = true)]
        allow: Vec<String>,
        /// For these projects and Sessions only, by their full IDs.
        #[arg(long, value_delimiter = ',', value_name = "ID,...")]
        scope: Option<Vec<String>>,
    },
    /// Send no more notices to a phone. Its application can ask for them again.
    Mute { device_id: String },
    /// End a device's access at once, and that of every device it let in. Work that runs goes on;
    /// what it sent that still waits is paused.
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
    /// Accept an invitation from `sei device pair` on another machine, or a new address from
    /// `sei space link` there.
    Add {
        link: String,
        /// What to call that Space here. An invitation needs it.
        #[arg(long)]
        name: Option<String>,
        /// What that Space calls this device.
        #[arg(long)]
        label: Option<String>,
    },
    /// List the paired Spaces.
    List,
    /// Forget a Space here. Revoke this device there as well.
    Remove { name: String },
    /// Use a paired Space whenever `--host` is not given. `local` is the one on this machine.
    Switch { name: String },
    /// Look for a paired Space at the official relay too, once, such as after `sei relay login` was
    /// run on its machine while this one was away.
    Retry { name: String },
    /// Have paired devices reach this Space through another relay. They need no new pairing.
    SetRelay { url: String },
    /// Print where this Space is, for a paired device that lost it. The link gives no access.
    Link,
    /// Have an empty directory (`--home`) wait for a Space. Prints a text for `sei space export`
    /// on the Space's machine.
    Receive {
        /// Give it up. Prints a text for `sei space complete` on the Space's machine.
        #[arg(long)]
        cancel: bool,
    },
    /// Write this Space to an encrypted file. Asks for a passphrase, or reads it from stdin.
    Export {
        file: PathBuf,
        /// Move the Space to the machine that printed this text. It stops here at once, for good
        /// once it has arrived there.
        #[arg(long, value_name = "TEXT", conflicts_with = "clone_to")]
        move_to: Option<String>,
        /// Copy only its history, to the machine that printed this text.
        #[arg(long, value_name = "TEXT")]
        clone_to: Option<String>,
    },
    /// Open such a file in the directory that waited for it.
    Import {
        file: PathBuf,
        /// For a file made for no machine: the directory it was made from. It shows what was
        /// purged or revoked since.
        #[arg(long, value_name = "PATH")]
        records: Option<PathBuf>,
    },
    /// End a move on the machine the Space left, with the text printed where it arrived.
    Complete { text: String },
    /// Print a new code that can bring this Space back when its keys or its machine can no longer
    /// be trusted. Earlier codes end. Keep it away from this machine.
    RecoveryCode,
    /// Go on under new keys, with the recovery code from stdin. Every device has to be paired
    /// again. Only in the Space's own directory in its last state; a copy is refused.
    Recover {
        /// The machine that had this Space is off for good, or no longer has it.
        #[arg(long, required = true)]
        old_host_is_off: bool,
    },
}

#[derive(Subcommand)]
pub enum Host {
    /// Try every way to a paired Space, and say how each one went.
    Ping { name: String },
}

pub async fn device(home: &Path, action: Device) -> Result<(), LinkError> {
    match action {
        Device::Pair {
            replace,
            preset,
            scope,
            allow,
            label,
            json: as_json,
        } => {
            let params = json!({ "replace": replace, "preset": preset, "scope": scope,
                "allow": allow, "label": label });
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
            say_indirect(&made);
        }
        Device::List { json: as_json } => {
            let found = crate::call(home, "device.list", json!({}), None).await?;
            let push = crate::call(home, "push.status", json!({}), None).await?;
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
                let mut rights: Vec<_> = (grants.iter())
                    .filter_map(|grant| grant["permission"].as_str())
                    .collect();
                rights.sort_unstable();
                rights.dedup();
                let access = match () {
                    _ if !device["revoked_at"].is_null() => "revoked".to_owned(),
                    _ if device["needs_pairing"] == true => format!(
                        "has to be paired again since the upgrade: `sei device pair --replace {}`",
                        text("id")
                    ),
                    _ if grants.is_empty() => "none".to_owned(),
                    _ if grants.iter().any(whole) => format!("whole Space: {}", rights.join(",")),
                    _ => format!("limited: {}", rights.join(",")),
                };
                let gets = (push["registrations"].as_array().into_iter().flatten())
                    .any(|one| one["device_id"] == device["id"] && one["state"] == "active");
                println!(
                    "{}  {}  {}  {access}  {}{}",
                    text("id"),
                    text("label"),
                    text("device_kind"),
                    match device["way"].as_str() {
                        Some(way) => format!("connected ({way})"),
                        None => format!("last seen {}", text("last_seen_at")),
                    },
                    if gets { "  gets notices" } else { "" },
                );
            }
        }
        Device::Access {
            device_id,
            allow,
            scope,
        } => {
            let params = json!({ "device_id": device_id, "allow": allow, "scope": scope });
            crate::call(home, "device.set_access", params, None).await?;
            println!(
                "{device_id} has just that from now on: {}.",
                allow.join(", ")
            );
        }
        Device::Mute { device_id } => {
            let params = json!({ "device_id": device_id });
            let done = crate::call(home, "push.unregister", params, None).await?;
            match done["ended"] == true {
                true => println!("{device_id} gets no more notices until it asks for them again."),
                false => println!("{device_id} gets no notices."),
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
            if link.trim().starts_with(notice::LINK) {
                let name = spaces::follow(home, &notice::decode(notice::LINK, &link)?)?;
                println!("{name} is reached at its new address from now on.");
                return Ok(());
            }
            let offer = Offer::parse(&link)?;
            let name = name.ok_or_else(|| {
                let why = "an invitation needs --name, what to call that Space here";
                io::Error::new(io::ErrorKind::InvalidInput, why)
            })?;
            let label = label.or_else(sei_os::name).unwrap_or_else(|| "sei".into());
            spaces::pair(home, &offer, &name, &label, DeviceKind::Cli).await?;
            println!("Paired. Use it with `--host {name}`, such as `sei agents --host {name}`.");
        }
        Space::List => {
            let current = spaces::current(home)?;
            for known in spaces::list(home)? {
                let ways: Vec<_> = match known.endpoint.is_empty() {
                    true => vec![
                        "has to be paired again since the upgrade: use the same name for it".into(),
                    ],
                    false => (known.paths.addresses.iter().map(ToString::to_string))
                        .chain(known.paths.relays().cloned())
                        .collect(),
                };
                let mark = match Some(&known.name) == current.as_ref() {
                    true => "  (in use)",
                    false => "",
                };
                println!("{}{mark}  {}", known.name, ways.join("  "));
            }
        }
        Space::Remove { name } => {
            spaces::remove(home, &name)?;
            println!("Forgot {name}. Revoke this device there with `sei device revoke`.");
        }
        Space::Switch { name } => {
            spaces::switch(home, &name)?;
            match name.as_str() {
                "local" => println!("Commands use the Space on this machine."),
                name => println!("Commands use {name}. `sei space switch local` goes back."),
            }
        }
        Space::Retry { name } => {
            spaces::retry(home, &name, &spaces::Pairing::default(), &official()).await?;
            println!("{name} answers. This device knows where it is from now on.");
        }
        Space::SetRelay { url } => {
            here_only()?;
            crate::call(home, "space.set_relay", json!({ "url": url }), None).await?;
            println!("Devices reach this Space through {url} now.");
            eprintln!(
                "Those that are connected follow at once. For a minute the Space also answers at the \
                 relay it had. After that, a device that was away finds it on the same network, or \
                 with the link that `sei space link` gives."
            );
        }
        Space::Link => {
            here_only()?;
            let made = crate::call(home, "space.address", json!({}), None).await?;
            println!("{}", made["link"].as_str().unwrap_or_default());
            eprintln!(
                "Open it on a device that is paired already, or run `sei space add <link>` there, or \
                 `sei worker join <link>` on a Worker. It lets nobody else into the Space. If the Space uses a relay, whoever has the link \
                 can use that relay for 5 minutes, so do not post it anywhere."
            );
        }
        Space::Receive { cancel: true } => {
            println!("{}", transfer::cancel(home).map_err(LinkError::Refused)?);
            eprintln!(
                "Run `sei space complete <text>` on the Space's machine, and it goes on there."
            );
        }
        Space::Receive { cancel: false } => {
            let request = transfer::receive(home).map_err(LinkError::Refused)?;
            println!("{request}");
            eprintln!(
                "This directory waits for a Space. On the Space's machine, run\n\
                 `sei space export <file> --move-to <text>`, or `--clone-to` for its history only.\n\
                 The same number has to show there: {}",
                transfer::fingerprint(&request).map_err(LinkError::Refused)?
            );
        }
        Space::Export {
            file,
            move_to,
            clone_to,
        } => {
            let to = match (move_to, clone_to) {
                (Some(to), _) => To::Move(to),
                (_, Some(to)) => To::Clone(to),
                _ => To::Backup,
            };
            if let To::Move(to) | To::Clone(to) = &to {
                eprintln!(
                    "For the machine that shows the number {}.",
                    transfer::fingerprint(to).map_err(LinkError::Refused)?
                );
            }
            let passphrase = secret("Passphrase for the file: ", true)?;
            let (moves, backup) = (matches!(to, To::Move(_)), matches!(to, To::Backup));
            transfer::export(home, &file, &passphrase, to).map_err(LinkError::Refused)?;
            println!("Wrote {}.", file.display());
            if moves {
                eprintln!(
                    "This Space has stopped here. Run `sei space import <file>` where it goes, \
                     then `sei space complete <text>` here."
                );
            }
            eprintln!(
                "Not in it: keys, credentials, config.toml, approvals, and the folders of \
                 projects and workspaces. What you purge here later stays in the file and in \
                 every other copy."
            );
            if backup {
                eprintln!(
                    "To open it, Sei needs the records in this Space's directory. If that whole \
                     disk is silently put back to an earlier state, Sei may not notice that they \
                     are old."
                );
            }
        }
        Space::Import { file, records } => {
            let passphrase = secret("Passphrase of the file: ", false)?;
            let done = transfer::import(home, &file, &passphrase, records.as_deref());
            match done.map_err(LinkError::Refused)? {
                Imported::Moved(receipt) => {
                    println!("{receipt}");
                    eprintln!(
                        "The Space goes on here. Run `sei space complete <text>` where it came \
                         from. Inputs that waited are paused; look at them with `sei session queue`."
                    );
                }
                Imported::Copied { space_id } => println!(
                    "The history of {space_id} can be read here with `sei agents --copied`. \
                     Nothing in it goes on, and it does not show what happened there since."
                ),
            }
        }
        Space::Complete { text } => {
            match transfer::complete(home, &text).map_err(LinkError::Refused)? {
                true => println!("The move was given up. This Space goes on here."),
                false => println!(
                    "The Space goes on at its new machine. Leave this one running for a while, \
                     and paired devices are sent there."
                ),
            }
        }
        Space::RecoveryCode => {
            let code = transfer::recovery_code(home).map_err(LinkError::Refused)?;
            println!("{code}");
            eprintln!("Write it down and keep it elsewhere. It is not shown again.");
        }
        Space::Recover { .. } => {
            let code = secret("Recovery code: ", false)?;
            let done = transfer::recover(home, &code).await;
            done.map_err(LinkError::Refused)?;
            println!(
                "The Space goes on here under new keys. Pair every device again, and make a new \
                 recovery code. Inputs that waited are paused, and everything is stopped: look \
                 through `sei estop --status`, then release it."
            );
        }
    }
    Ok(())
}

/// Say why devices cannot connect directly to where they are invited, if so.
pub fn say_indirect(made: &serde_json::Value) {
    if let Some(why) = made["direct_error"].as_str() {
        let left = match made["paths"]["relay_url"].is_null() {
            true => "and there is no relay",
            false => "so they use the relay",
        };
        eprintln!("Devices cannot connect directly, {left}: {why}");
    }
}

/// Some things about a Space are only done on its own machine, not on the one that `switch` chose.
pub fn here_only() -> Result<(), LinkError> {
    match chosen() {
        None => Ok(()),
        Some(_) => Err(LinkError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "this is done on the Space's own machine; for the Space here, add `--host local`",
        ))),
    }
}

/// Something nobody should see, from the terminal or the first line of stdin.
fn secret(ask: &str, twice: bool) -> io::Result<String> {
    use io::IsTerminal;
    #[cfg(unix)]
    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        let mut line = String::new();
        stdin.read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    // shortcut: a console of Windows would show what is typed; hide it there once that is needed.
    #[cfg(windows)]
    {
        let _ = (ask, twice);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "give it on standard input; what is typed in this window would be seen",
        ))
    }
    #[cfg(unix)]
    {
        let read = |ask: &str| {
            eprint!("{ask}");
            let mut line = String::new();
            let read = stdin.read_line(&mut line);
            eprintln!();
            read.map(|_| line.trim_end_matches(['\r', '\n']).to_owned())
        };
        let before = tcgetattr(&stdin)?;
        let mut silent = before.clone();
        silent.local_flags.remove(LocalFlags::ECHO);
        tcsetattr(&stdin, SetArg::TCSAFLUSH, &silent)?;
        let typed = read(ask).and_then(|first| {
            if twice && read("Once more: ")? != first {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the two were not the same; nothing was written",
                ));
            }
            Ok(first)
        });
        tcsetattr(&stdin, SetArg::TCSAFLUSH, &before)?;
        typed
    }
}

pub async fn host(home: &Path, action: Host) -> Result<(), LinkError> {
    let Host::Ping { name } = action;
    let (probes, made) = spaces::probe(home, &name).await?;
    let name = |way| json!(way).as_str().unwrap_or("?").to_owned();
    for probe in probes {
        println!(
            "{}  {}  {}",
            name(Some(probe.way)),
            probe.address,
            probe.result
        );
    }
    println!("connected ({})", name(made?));
    Ok(())
}
