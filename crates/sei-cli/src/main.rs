//! The `sei` command.
use clap::{Parser, Subcommand};
use sei_link::local::{self, Connection, LinkError};
use serde_json::json;
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
};

#[derive(Parser)]
#[command(name = "sei", disable_version_flag = true)]
struct Cli {
    /// Space directory. Overrides SEI_HOME; defaults to ~/.sei.
    #[arg(long, global = true, value_name = "PATH")]
    home: Option<PathBuf>,
    /// Print the version and exit.
    #[arg(short = 'v', long)]
    version: bool,
    #[command(subcommand)]
    command: Option<Command_>,
}

#[derive(Subcommand)]
enum Command_ {
    /// Manage this Space's background service.
    Daemon {
        #[command(subcommand)]
        action: Daemon,
    },
}

#[derive(Subcommand)]
enum Daemon {
    /// Start the service and keep it running until stopped.
    Start,
    /// Stop the service.
    Stop,
    /// Report whether the service runs.
    Status,
    /// Run the service in this process (used when Sei starts it on demand).
    #[command(hide = true)]
    Run {
        #[arg(long)]
        explicit: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.version {
        // A version query never runs a command alongside it.
        if cli.command.is_some() {
            eprintln!("error: --version cannot be combined with a command");
            return ExitCode::from(2);
        }
        println!("sei {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let Some(Command_::Daemon { action }) = cli.command else {
        eprintln!("error: no command given; see `sei --help`");
        return ExitCode::from(2);
    };
    let home = match space_home(cli.home) {
        Some(home) => home,
        None => {
            eprintln!("error: no home directory; set SEI_HOME or pass --home");
            return ExitCode::from(2);
        }
    };
    let runtime = tokio::runtime::Runtime::new().expect("start the async runtime");
    let result = runtime.block_on(async {
        match action {
            Daemon::Run { explicit } => {
                // Detach from the launching terminal's session.
                let _ = nix::unistd::setsid();
                sei_control::daemon::run(&home, explicit)
                    .await
                    .map_err(|e| (e.exit_code(), e.to_string()))
            }
            Daemon::Start => start(&home).await.map_err(fail),
            Daemon::Stop => stop(&home).await.map_err(fail),
            Daemon::Status => status(&home).await.map_err(fail),
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, message)) => {
            eprintln!("error: {message}");
            ExitCode::from(code)
        }
    }
}

fn fail(e: LinkError) -> (u8, String) {
    (e.exit_code(), e.to_string())
}

/// `--home`, then `SEI_HOME`, then `~/.sei`. An explicit choice never falls back.
fn space_home(flag: Option<PathBuf>) -> Option<PathBuf> {
    flag.or_else(|| std::env::var_os("SEI_HOME").map(PathBuf::from))
        .or_else(|| std::env::home_dir().map(|home| home.join(".sei")))
}

/// Start the daemon in the background, detached from this terminal.
fn launch(home: &Path) -> std::io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .arg("--home")
        .arg(home)
        .args(["daemon", "run"])
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

async fn start(home: &Path) -> Result<(), LinkError> {
    let mut connection = local::connect(home, false, Some(&launch))
        .await?
        .expect("started");
    let generation = connection.generation().to_owned();
    connection
        .call("daemon.start", json!({ "generation": generation }))
        .await?;
    println!("Sei daemon running (launch {generation}).");
    Ok(())
}

async fn stop(home: &Path) -> Result<(), LinkError> {
    let Some(mut connection) = local::connect(home, false, None).await? else {
        println!("Sei daemon is not running.");
        return Ok(());
    };
    let generation = connection.generation().to_owned();
    connection
        .call("daemon.stop", json!({ "generation": generation }))
        .await?;
    println!("Sei daemon stopping (launch {generation}).");
    Ok(())
}

async fn status(home: &Path) -> Result<(), LinkError> {
    let Some(mut connection): Option<Connection> = local::connect(home, false, None).await? else {
        println!("Sei daemon is not running.");
        return Ok(());
    };
    let status = connection.call("daemon.status", json!({})).await?;
    println!("Sei daemon running: {status}");
    Ok(())
}
