//! Machines that run Sessions for a Space: from the Space's side, and on such a machine.
use clap::Subcommand;
use sei_control::daemon::there;
use sei_link::{local::LinkError, notice, offer::Offer, spaces};
use sei_types::schema::DeviceKind;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Subcommand)]
pub enum Worker {
    /// Invite a machine to run Sessions for this Space. Run `sei worker join` with the link there.
    ///
    /// It gets no access to this Space's history, settings or credentials.
    Invite {
        /// What to call it, instead of its host name.
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Accept such an invitation on the machine that is to run Sessions. Or, with a link that `sei
    /// space link` made, find the Space again that this machine works for.
    Join {
        /// `-` reads it from stdin.
        link: String,
        #[command(flatten)]
        at: At,
    },
    /// Run Sessions for the Space this machine has joined, until it is stopped.
    Run {
        #[command(flatten)]
        at: At,
        /// How many turns it takes at once; half of its processors by default.
        #[arg(long)]
        turns: Option<std::num::NonZeroU32>,
        /// How many processors all of its work may use together.
        #[arg(long, value_name = "N")]
        max_cpus: Option<std::num::NonZeroU32>,
        /// How much memory all of its work may use together, in GiB.
        #[arg(long, value_name = "GIB")]
        max_ram: Option<std::num::NonZeroU32>,
        /// NVIDIA cards that its work may use, such as `0,1`; none by default.
        #[arg(long, value_name = "N", value_delimiter = ',')]
        gpus: Vec<u32>,
        /// By another one that sees changes of the version through.
        #[arg(long, hide = true)]
        launched: bool,
    },
    /// Let this machine take the versions of Sei that its Space names. Run it on the machine itself.
    ///
    /// They have to be signed by the makers of Sei, and a service manager has to run `sei worker run`.
    AllowUpdates {
        #[command(flatten)]
        at: At,
        /// Previews as well.
        #[arg(long)]
        preview: bool,
        /// Never one below this.
        #[arg(long, value_name = "VERSION")]
        least: Option<String>,
        /// It is fine that this version asks for more than the one before.
        #[arg(long, value_name = "VERSION")]
        agree: Option<String>,
        /// None any more.
        #[arg(long, conflicts_with_all = ["preview", "least", "agree"])]
        off: bool,
    },
    /// Install this version of Sei on a machine over SSH, and have it join and run.
    ///
    /// SSH is used only for that, with your own keys, which stay here. If the machine restarts,
    /// start `sei worker run` there again, or have its service manager do it.
    Bootstrap {
        /// Such as `ssh://me@build-1.example.com`.
        target: String,
        #[arg(long)]
        name: Option<String>,
        /// Sei for that machine, if it is of another kind than this one. The signature of the
        /// release has to be beside it, in `<file>.sig`.
        #[arg(long, value_name = "FILE")]
        binary: Option<PathBuf>,
        /// Take a file without a signature if it has exactly this SHA-256.
        #[arg(long, requires = "binary")]
        sha256: Option<String>,
    },
    /// List the machines that run Sessions, and what each one has and does.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Give a machine no more turns; `local` is the Space's own. Turns there go on to their end,
    /// and Sessions that need another one go on elsewhere.
    Drain {
        worker: String,
        /// Give it work again.
        #[arg(long)]
        undo: bool,
    },
    /// Have a machine take the version of Sei that this Space has. That must be allowed there, with
    /// `sei worker allow-updates`.
    Update {
        /// Only this one. Without it, all that are connected and allow it, one after the other.
        worker: Option<String>,
    },
    /// Let a machine go. It cannot connect any more.
    Remove {
        worker: String,
        /// Even if it is at work, or has files that are not here.
        #[arg(long)]
        force: bool,
    },
}

#[derive(clap::Args)]
pub struct At {
    /// Where all of its files go; `worker` in Sei's directory by default.
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

impl At {
    fn dir(self, home: &Path) -> PathBuf {
        self.state_dir.unwrap_or_else(|| home.join("worker"))
    }
}

/// Resolves once whoever started this ended: its input is a pipe from there.
fn launcher_gone() -> tokio::sync::oneshot::Receiver<()> {
    let (gone, hear) = tokio::sync::oneshot::channel();
    // Not a task: a runtime that ends waits for a read that has begun.
    std::thread::spawn(move || {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        let _ = gone.send(());
    });
    hear
}

pub(super) fn invalid(why: impl Into<String>) -> LinkError {
    io::Error::new(io::ErrorKind::InvalidInput, why.into()).into()
}

fn other(why: impl Into<String>) -> LinkError {
    io::Error::other(why.into()).into()
}

pub async fn run(home: &Path, action: Worker) -> Result<(), LinkError> {
    match action {
        Worker::Invite { name, json } => {
            let made = invite(home, name).await?;
            if json {
                println!("{made}");
                return Ok(());
            }
            println!("{}\n", made["link"].as_str().unwrap_or_default());
            eprintln!(
                "On the other machine, run `sei worker join <link>` and then `sei worker run`. The \
                 link works once, for 5 minutes."
            );
            crate::remote::say_indirect(&made);
        }
        Worker::Join { mut link, at } => {
            if link == "-" {
                link.clear();
                io::stdin().take(64 * 1024).read_to_string(&mut link)?;
            }
            let (dir, name) = (at.dir(home), sei_control::host::SPACE);
            if link.trim().starts_with(notice::LINK) {
                spaces::follow(&dir, &notice::decode(notice::LINK, link.trim())?)?;
                println!("The Space is looked for at its new address from now on.");
                return Ok(());
            }
            let offer = Offer::parse(link.trim())?;
            let label = sei_os::name().unwrap_or_else(|| "worker".into());
            spaces::pair(&dir, &offer, name, &label, DeviceKind::Worker).await?;
            println!("Joined. `sei worker run` runs Sessions for that Space.");
        }
        Worker::Run {
            at,
            turns,
            max_cpus,
            max_ram,
            gpus,
            launched,
        } => {
            let mut terminate = sei_os::signal::Terminate::new()?;
            let gone = launched.then(launcher_gone);
            let stop = async move {
                tokio::select! {
                    () = terminate.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                    () = async { gone.unwrap().await.unwrap_or_default() }, if launched => {}
                }
            };
            let dir = at.dir(home);
            if !launched && there::launches(&dir) {
                match there::launch(&dir, stop).await? {
                    0 => return Ok(()),
                    // The one that it started said why.
                    code => std::process::exit(code.into()),
                }
            }
            let turns = turns.map(std::num::NonZeroU32::get);
            let share = sei_control::host::Share {
                cpus: max_cpus.map(std::num::NonZeroU32::get),
                ram_bytes: max_ram.map(|gib| u64::from(gib.get()) << 30),
                gpus,
            };
            let end = sei_control::host::run(&dir, turns, share, launched, stop).await?;
            if end == sei_control::host::End::Changed {
                std::process::exit(there::CHANGED.into());
            }
        }
        Worker::AllowUpdates {
            at,
            preview,
            least,
            agree,
            off,
        } => {
            let dir = at.dir(home);
            let ran = there::launches(&dir);
            let what = match off {
                true => there::Allow::Not,
                false => there::Allow::Yes {
                    preview,
                    least,
                    agree,
                },
            };
            there::allow(&dir, what)?;
            match off {
                true => println!("This machine takes no version of Sei from its Space any more."),
                false => println!(
                    "This machine takes the signed versions of Sei that its Space names from now on. \
                     `sei worker allow-updates --off` ends that."
                ),
            }
            if !off && !ran {
                eprintln!("If `sei worker run` runs here already, start it again.");
            }
        }
        Worker::Bootstrap {
            target,
            name,
            binary,
            sha256,
        } => bootstrap(home, &target, name, binary, sha256).await?,
        Worker::List { json } => {
            let found = crate::call(home, "worker.list", json!({}), None).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for worker in found["workers"].as_array().into_iter().flatten() {
                println!("{}", line(worker));
            }
        }
        Worker::Drain { worker, undo } => {
            let params = json!({ "worker": worker, "undo": undo });
            let done = crate::call(home, "worker.drain", params, None).await?;
            println!("{}", line(&done["worker"]));
        }
        Worker::Update { worker } => {
            let done =
                crate::call(home, "worker.update", json!({ "worker": worker }), None).await?;
            for worker in done["workers"].as_array().into_iter().flatten() {
                if !worker["update"].is_null() {
                    println!("{}", line(worker));
                }
            }
            println!("It goes on by itself; `sei worker list` says how far it is.");
        }
        Worker::Remove { worker, force } => {
            let params = json!({ "worker": worker, "force": force });
            let done = crate::call(home, "worker.remove", params, None).await?;
            println!("Removed {}.", done["worker"].as_str().unwrap_or(&worker));
            if done["was_connected"] != true {
                eprintln!(
                    "It was not connected. Files that a turn left only there are out of reach now; \
                     its own copy is in `worker` in Sei's directory there."
                );
            }
        }
    }
    Ok(())
}

fn line(worker: &Value) -> String {
    let facts = &worker["facts"];
    let here = worker["here"] == true;
    let state = match () {
        () if !worker["drained_at"].is_null() && (here || worker["online"] == true) => "drained",
        () if here => "this machine",
        () if !facts["refused"].is_null() && worker["online"] != true => "not used",
        () if worker["online"] == true => "connected",
        () => "away",
    };
    let id = worker["host_id"].as_str().unwrap_or("-");
    let mut line = format!(
        "{id}  {}  {state}  {} turns running  {} workspaces",
        worker["name"].as_str().unwrap_or("-"),
        worker["running"],
        worker["workspaces"],
    );
    let mut more = Vec::new();
    if facts.is_object() {
        let gib = |name: &str| facts[name].as_u64().unwrap_or(0) >> 30;
        let harnesses = facts["harnesses"].as_object();
        let harnesses: Vec<_> = harnesses.into_iter().flat_map(|all| all.keys()).collect();
        let harnesses = harnesses.into_iter().cloned().collect::<Vec<_>>().join(",");
        line += &format!(
            "  {}/{}  {} CPUs, {} GiB memory, {} GiB free  {harnesses}",
            facts["os"].as_str().unwrap_or("?"),
            facts["arch"].as_str().unwrap_or("?"),
            facts["cpus"],
            gib("ram_bytes"),
            gib("free_bytes"),
        );
        if facts["gpus"].as_u64().is_some_and(|cards| cards > 0) {
            line += &format!("  {} graphics cards", facts["gpus"]);
        }
        if let Some(version) = facts["version"].as_str() {
            line += &format!("  Sei {version}");
        }
        if let Some(why) = facts["refused"].as_str() {
            more.push(why.to_owned());
        }
    }
    let step = &worker["update"];
    if let Some(to) = step["version"].as_str() {
        let stage = match step["stage"].as_str() {
            Some("wanted") => "is to come",
            Some("prepared") => "is ready there",
            Some("waits") => "waits",
            Some("changing") if step["late"] == true => {
                "may have taken over or not; it has not connected since"
            }
            Some("changing") => "takes over",
            _ => "did not stay",
        };
        let why = step["why"].as_str();
        let why = why.map(|why| format!(": {why}")).unwrap_or_default();
        more.push(format!("version {to} {stage}{why}"));
    }
    // All of it but the ID is what that machine says.
    let all = [line].into_iter().chain(more);
    all.map(|part| crate::line(&part))
        .collect::<Vec<_>>()
        .join("\n    ")
}

async fn invite(home: &Path, name: Option<String>) -> Result<Value, LinkError> {
    let params = json!({ "worker": true, "label": name });
    crate::call(home, "device.pair_create", params, None).await
}

/// Where everything goes that this puts on the machine.
const THERE: &str = "$HOME/.sei-worker";

/// Run a command there. Nothing of this machine is lent to it: no keys, no ports,
/// no variables.
fn ssh(target: &str, command: &str, input: Stdio) -> Result<Vec<u8>, LinkError> {
    let agent = ["SSH_AUTH_SOCK", "KRB5CCNAME"];
    let agent = agent.map(|name| std::env::var_os(name).map(|value| (name, value)));
    let out = Command::new("ssh")
        .env_clear()
        .envs(sei_worker::process::base_env())
        .envs(agent.into_iter().flatten())
        .args(["-o", "BatchMode=yes", "-o", "ForwardAgent=no"])
        .args(["-o", "ClearAllForwardings=yes", "-o", "ForwardX11=no"])
        .args(["-o", "PermitLocalCommand=no", target, command])
        .stdin(input)
        .stderr(Stdio::inherit())
        .output()?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(other(format!("SSH to {target} failed: {}", out.status))),
    }
}

async fn bootstrap(
    home: &Path,
    target: &str,
    name: Option<String>,
    binary: Option<PathBuf>,
    sha256: Option<String>,
) -> Result<(), LinkError> {
    // SSH reads anything else as one of its options, or as a name from its settings.
    if !target.starts_with("ssh://") || target.chars().any(char::is_whitespace) {
        return Err(invalid("name the machine as ssh://<user>@<host>"));
    }
    let kind = ssh(target, "uname -sm", Stdio::null())?;
    let kind = String::from_utf8_lossy(&kind).trim().to_owned();
    let own = sei_os::kind()?;
    let own = [own.system, own.machine];
    if !kind.starts_with("Linux ") && !cfg!(debug_assertions) {
        return Err(invalid(format!(
            "only Linux machines can run Sessions for another; that is {kind}"
        )));
    }
    let (file, sum) = match binary {
        Some(file) => {
            let bytes = std::fs::read(&file)?;
            let sum = format!("{:x}", Sha256::digest(&bytes));
            match sha256 {
                Some(expected) if expected.eq_ignore_ascii_case(&sum) => {}
                Some(_) => return Err(invalid(format!("the file has the SHA-256 {sum}"))),
                None => {
                    let mut signature = file.clone().into_os_string();
                    signature.push(".sig");
                    let signature = std::fs::read_to_string(&signature).map_err(|e| {
                        invalid(format!(
                            "{}: {e}; without a signature, name the file's --sha256",
                            Path::new(&signature).display()
                        ))
                    })?;
                    sei_control::host::check_release(&bytes, &signature).map_err(invalid)?;
                }
            }
            (file, sum)
        }
        None if kind == own.join(" ") => {
            let file = std::env::current_exe()?;
            let sum = format!("{:x}", Sha256::digest(std::fs::read(&file)?));
            (file, sum)
        }
        None => {
            return Err(invalid(format!(
                "that machine is {kind}, and this one is not; give it Sei with --binary"
            )));
        }
    };
    let take = format!(
        "umask 077 && mkdir -p {THERE} && cat >{THERE}/sei.new && \
         (sha256sum {THERE}/sei.new 2>/dev/null || shasum -a 256 {THERE}/sei.new)"
    );
    let got = ssh(target, &take, std::fs::File::open(&file)?.into())?;
    if String::from_utf8_lossy(&got).split_whitespace().next() != Some(&sum) {
        return Err(other(
            "the file did not arrive as it was sent; nothing was started",
        ));
    }
    let known = crate::call(home, "worker.list", json!({}), None).await?;
    let known: Vec<_> = known["workers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|worker| worker["host_id"].clone())
        .collect();
    let made = invite(home, name).await?;
    // Not an argument: every user of that machine can read those.
    let mut link = tempfile::tempfile()?;
    link.write_all(made["link"].as_str().unwrap_or_default().as_bytes())?;
    io::Seek::rewind(&mut link)?;
    let start = format!(
        "chmod 700 {THERE}/sei.new && mv {THERE}/sei.new {THERE}/sei && \
         {THERE}/sei worker join - --state-dir {THERE}/state >&2 && \
         (nohup {THERE}/sei worker run --state-dir {THERE}/state \
         </dev/null >{THERE}/log 2>&1 & )"
    );
    ssh(target, &start, link.into())?;
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let now = crate::call(home, "worker.list", json!({}), None).await?;
        let new = now["workers"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|worker| !known.contains(&worker["host_id"]));
        if let Some(new) = new
            && (new["online"] == true || new["facts"]["refused"] != "just connected")
        {
            println!("{}", line(new));
            return match new["online"] == true {
                true => Ok(()),
                false => Err(other("it is there, but cannot be used")),
            };
        }
        if Instant::now() > until {
            return Err(other(format!(
                "it joined but has not connected; {THERE}/log there says why"
            )));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}
