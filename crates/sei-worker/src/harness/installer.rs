//! Which vendor CLIs this machine has, and the vendor's own way to add or update one. A CLI
//! that is already there is never replaced: Sei looks first, and nothing here deletes a file
//! it did not create.
use crate::process::{base_env, command, harness_env};
use sei_types::error::{ErrorCode, SeiError};
use serde::Serialize;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

/// Longest a local question to a CLI, such as its version, may take.
const ASK: Duration = Duration::from_secs(30);
/// Longest a vendor's installer or updater may run.
const RUN: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub struct Harness {
    pub name: &'static str,
    pub program: &'static str,
    /// The vendor's official installer. It decides where the CLI goes.
    pub installer: &'static str,
    package: &'static str,
    /// Asks whether an account is signed in, by exit code, without changing anything.
    account: Option<&'static [&'static str]>,
    /// The oldest version a driver here works with.
    minimum: &'static str,
}

pub const NATIVE: [Harness; 3] = [
    Harness {
        name: "claude",
        program: "claude",
        installer: match cfg!(windows) {
            true => "https://claude.ai/install.ps1",
            false => "https://claude.ai/install.sh",
        },
        package: "@anthropic-ai/claude-code",
        account: Some(&["auth", "status"]),
        // The version whose frames the driver was checked against.
        minimum: "2.1.354",
    },
    Harness {
        name: "codex",
        program: "codex",
        installer: match cfg!(windows) {
            true => "https://chatgpt.com/codex/install.ps1",
            false => "https://chatgpt.com/codex/install.sh",
        },
        package: "@openai/codex",
        account: Some(&["login", "status"]),
        // What the client library was tested against; older servers may lack methods it calls.
        minimum: sei_codex_app_server_client::TESTED_CODEX_CLI_VERSION,
    },
    Harness {
        name: "pi",
        program: "pi",
        installer: match cfg!(windows) {
            true => "https://pi.dev/install.ps1",
            false => "https://pi.dev/install.sh",
        },
        package: "@earendil-works/pi-coding-agent",
        account: None,
        // The version whose frames, and whose handling of the file gate, the driver was checked
        // against.
        minimum: "1.5.0",
    },
];

/// Where OpenCode is, without running it. It is not run outside a sandbox for anything, so its
/// version shows only there.
pub fn opencode() -> Option<PathBuf> {
    found("opencode")
}

/// Where a program is that is only run in a sandbox.
pub fn found(program: &str) -> Option<PathBuf> {
    locate(program)
        .filter(|(_, runs)| *runs)
        .map(|(path, _)| path)
}

pub fn named(name: &str) -> Result<&'static Harness, SeiError> {
    NATIVE.iter().find(|h| h.name == name).ok_or_else(|| {
        let known: Vec<_> = NATIVE.iter().map(|h| h.name).collect();
        error(
            ErrorCode::InvalidParams,
            format!("unknown harness {name}; choose one of {}", known.join(", ")),
        )
    })
}

/// An installed CLI, as found. Nothing here is guessed: what could not be read is `None`.
#[derive(Clone, Debug, Serialize)]
pub struct Found {
    pub path: PathBuf,
    pub installed_version: Option<String>,
    /// Whether an account is signed in and can still be used. `None`: the CLI did not say.
    pub signed_in: Option<bool>,
    /// Why Sei cannot give it work, if it cannot.
    pub unusable: Option<String>,
}

pub(super) fn error(code: ErrorCode, message: impl Into<String>) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

fn internal(e: io::Error) -> SeiError {
    error(ErrorCode::Internal, e.to_string())
}

/// Everything called `program` on the controlled `PATH`, the runnable first. A broken link or a
/// file without the execute bit counts: an installer must not write over that either. On Windows a
/// script that starts it counts like that.
// shortcut: what npm puts on Windows is such a script, so Pi and other CLIs from there do not run.
// Read the program that it starts out of it, once a driver can start Node itself.
fn locate(program: &str) -> Option<(PathBuf, bool)> {
    let env = base_env();
    let path = env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v)?;
    let there: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| {
            let endings: &[&str] = if cfg!(windows) {
                &[".exe", ".cmd"]
            } else {
                &[""]
            };
            endings
                .iter()
                .map(move |end| dir.join(format!("{program}{end}")))
        })
        .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir()))
        .collect();
    #[cfg(unix)]
    let can = |m: &fs::Metadata| m.permissions().mode() & 0o111 != 0;
    #[cfg(windows)]
    let can = |_: &fs::Metadata| true;
    let runs = |p: &PathBuf| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && can(&m)) && check_program(p).is_ok()
    };
    match there.iter().find(|p| runs(p)) {
        Some(p) => Some((p.clone(), true)),
        None => there.into_iter().next().map(|p| (p, false)),
    }
}

async fn ask(program: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    let child = command(program, args, Path::new("/"), &harness_env())?.spawn()?;
    tokio::time::timeout(ASK, child.wait_with_output())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "it did not answer in time"))?
}

/// The first `1.2.3` in `text`, with any pre-release suffix.
fn version_in(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .map(|word| word.trim_start_matches('v'))
        .find(|word| numbers(word).is_some())
        .map(str::to_owned)
}

pub(super) fn numbers(version: &str) -> Option<[u64; 3]> {
    let core = version.split(['-', '+']).next()?;
    let parts: Vec<u64> = core
        .split('.')
        .map(|n| n.parse().ok())
        .collect::<Option<_>>()?;
    parts.try_into().ok()
}

/// Whether a CLI that says somebody is signed in also says that this is over. Claude Code does
/// so for a login that it cannot renew any more. A key or a gateway has no such date.
fn expired(status: &[u8], now: jiff::Timestamp) -> bool {
    let status: serde_json::Value = serde_json::from_slice(status).unwrap_or_default();
    let until = status["loginExpiresAt"].as_str();
    let until = until.and_then(|until| until.parse::<jiff::Timestamp>().ok());
    status["authMethod"] == "claude.ai" && until.is_some_and(|until| until <= now)
}

const ONLY_EXE: &str = "only a program (.exe) can be run here, not a script such as npm makes; the \
                        vendor's own installer brings one";

/// Check both discovered paths and explicit overrides before consulting the version cache.
pub fn check_program(program: &Path) -> Result<(), &'static str> {
    if cfg!(windows)
        && !(program.is_absolute()
            && program
                .extension()
                .is_some_and(|end| end.eq_ignore_ascii_case("exe")))
    {
        return Err(ONLY_EXE);
    }
    Ok(())
}

/// The version `program` reports. On Windows a script would go to a shell that reads a prompt as its
/// own language, so it is not even asked.
pub async fn version(program: &Path) -> Result<String, String> {
    check_program(program)?;
    match ask(program, &["--version"]).await {
        Ok(out) if out.status.success() => version_in(&String::from_utf8_lossy(&out.stdout))
            .ok_or_else(|| "it reports no version".into()),
        Ok(out) => Err(format!("`--version` failed: {}", out.status)),
        Err(e) => Err(format!("`--version` failed: {e}")),
    }
}

impl Harness {
    /// Where it is on this machine, without running it.
    pub fn path(&self) -> Option<PathBuf> {
        locate(self.program).map(|(path, _)| path)
    }

    /// Why it gets no work from a Space on this system, whatever its version. It can still be looked
    /// at and installed, and work on another machine.
    pub fn barred(&self) -> Option<String> {
        (cfg!(windows) && self.name != "codex").then(|| {
            format!(
                "{} has no sandbox for its commands on Windows itself, and Sei does not run it \
                 without one; use a Space in WSL or on another machine",
                self.name
            )
        })
    }

    /// Why a CLI reporting `version` cannot be given work, if it cannot. A pre-release of the
    /// minimum passes: it is what the minimum was tested with.
    pub fn refuses(&self, version: &str) -> Option<String> {
        if let Some(why) = self.barred() {
            return Some(why);
        }
        let minimum = self.minimum;
        (numbers(version) < numbers(minimum)).then(|| {
            format!(
                "{} {version} is older than {minimum}, the oldest version Sei works with; \
                 update it with `sei provider update {}`",
                self.name, self.name
            )
        })
    }

    pub async fn find(&self) -> Option<Found> {
        let (path, runs) = locate(self.program)?;
        if !runs {
            return Some(Found {
                path,
                installed_version: None,
                signed_in: None,
                unusable: Some(match cfg!(windows) {
                    true => ONLY_EXE.into(),
                    false => "the file there cannot be run".into(),
                }),
            });
        }
        let (version, signed_in) = tokio::join!(version(&path), async {
            let said = ask(&path, self.account?).await.ok()?;
            match said.status.code()? {
                0 => Some(!expired(&said.stdout, jiff::Timestamp::now())),
                1 => Some(false),
                _ => None,
            }
        });
        Some(Found {
            unusable: match &version {
                Ok(version) => self.refuses(version),
                Err(why) => Some(why.clone()),
            },
            path,
            installed_version: version.ok(),
            signed_in,
        })
    }

    /// The newest published version, asked for only when the user asks.
    pub async fn latest(&self) -> Result<String, SeiError> {
        let url = format!("https://registry.npmjs.org/{}/latest", self.package);
        let body = download(&url).await?;
        serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| version_in(v["version"].as_str()?))
            .ok_or_else(|| {
                error(
                    ErrorCode::HostUnreachable,
                    format!("{url} did not name a version"),
                )
            })
    }

    /// Run the vendor's installer, unless anything by that name is already here. `scratch` is a
    /// private directory for the download.
    pub async fn install(&self, scratch: &Path) -> Result<Found, SeiError> {
        if let Some(path) = self.path() {
            return Err(error(
                ErrorCode::Conflict,
                format!("{} is already at {}", self.name, path.display()),
            ));
        }
        if cfg!(windows) && self.name == "pi" {
            return Err(error(
                ErrorCode::ProviderPreflightFailed,
                "Pi comes only as a script on Windows, which Sei cannot run yet",
            ));
        }
        let script = download(self.installer).await?;
        // The vendors' scripts for PowerShell end at their first error.
        let is_script = match cfg!(windows) {
            true => String::from_utf8_lossy(&script).contains("$ErrorActionPreference = "),
            false => script.starts_with(b"#!"),
        };
        if !is_script {
            return Err(error(
                ErrorCode::HostUnreachable,
                format!("{} did not return an installer", self.installer),
            ));
        }
        let end = if cfg!(windows) { "ps1" } else { "sh" };
        let file = scratch.join(format!("install-{}.{end}", self.name));
        fs::write(&file, &script).map_err(internal)?;
        #[cfg(unix)]
        let ran = {
            // The vendors' scripts name `sh` or `bash` themselves; both take the file as is.
            let shell = match script.split(|b| *b == b'\n').next() {
                Some(first) if first.ends_with(b"bash") => "bash",
                _ => "sh",
            };
            run(Path::new("/usr/bin/env"), &[shell.as_ref(), file.as_ref()]).await
        };
        #[cfg(windows)]
        let ran = {
            // The policy is for this one process: it would else refuse any script.
            let how = [
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ];
            let mut args: Vec<&OsStr> = how.iter().map(OsStr::new).collect();
            args.push(file.as_ref());
            run(&crate::process::powershell().map_err(internal)?, &args).await
        };
        let _ = fs::remove_file(&file);
        ran?;
        self.find().await.ok_or_else(|| {
            error(
                ErrorCode::ProviderPreflightFailed,
                format!(
                    "the installer finished, but {} is not on PATH or where installers usually \
                     put it",
                    self.program
                ),
            )
        })
    }

    /// Update through the CLI's own command, which knows how it was installed.
    pub async fn update(&self) -> Result<Found, SeiError> {
        let Some((path, true)) = locate(self.program) else {
            return Err(error(
                ErrorCode::Conflict,
                format!(
                    "{} is not installed; add it with `sei provider install {}`",
                    self.name, self.name
                ),
            ));
        };
        let real = fs::canonicalize(&path).map_err(internal)?;
        if let Some(keg) = brewed(&real) {
            return Err(error(
                ErrorCode::Conflict,
                format!("Homebrew installed it; run `brew upgrade {keg}`"),
            ));
        }
        run(&path, &["update".as_ref()]).await?;
        self.find()
            .await
            .ok_or_else(|| error(ErrorCode::Internal, "the CLI is gone after its update"))
    }
}

/// The formula or cask a path belongs to.
fn brewed(real: &Path) -> Option<String> {
    let mut parts = real.iter();
    parts.find(|p| *p == "Cellar" || *p == "Caskroom")?;
    parts.next().map(|keg| keg.to_string_lossy().into_owned())
}

// shortcut: no proxy settings reach `curl` or an installer; pass them once `config.toml` has a
// proxy entry.
pub(super) async fn download(url: &str) -> Result<Vec<u8>, SeiError> {
    let args = [
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-time",
        "60",
        "--max-filesize",
        "4194304",
        url,
    ];
    let out = command(Path::new("curl"), &args, Path::new("/"), &base_env())
        .map_err(internal)?
        .output()
        .await
        .map_err(internal)?;
    if !out.status.success() {
        return Err(error(
            ErrorCode::HostUnreachable,
            format!(
                "could not fetch {url}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(out.stdout)
}

/// Run a vendor's own program to its end, in a group that never outlives this call.
async fn run(program: &Path, args: &[&OsStr]) -> Result<(), SeiError> {
    let mut command = command(program, &[], Path::new("/"), &harness_env()).map_err(internal)?;
    // The Windows installer checks this even when the parent had a minimal environment.
    #[cfg(windows)]
    command.env("OS", "Windows_NT");
    command.args(args).stdin(std::process::Stdio::null());
    let (child, guard) = crate::process::start(command).map_err(internal)?;
    let ended = tokio::time::timeout(RUN, child.wait_with_output()).await;
    guard.stop(Duration::ZERO, Duration::from_secs(1)).await;
    let failed = |why: String| error(ErrorCode::ProviderPreflightFailed, why);
    match ended {
        Err(_) => Err(failed(
            "it did not finish in 10 minutes and was stopped".into(),
        )),
        Ok(Err(e)) => Err(internal(e)),
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => {
            let said = [out.stdout, out.stderr].concat();
            let said = String::from_utf8_lossy(&said).trim().to_owned();
            let from = said.char_indices().rev().nth(1999).map_or(0, |(i, _)| i);
            Err(failed(format!(
                "it failed ({}): {}",
                out.status,
                &said[from..]
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_what_each_cli_prints_and_compared_by_number() {
        let read = |s: &str| version_in(s).unwrap();
        assert_eq!(read("codex-cli 0.179.0-alpha.5.1\n"), "0.179.0-alpha.5.1");
        assert_eq!(read("2.1.354 (Claude Code)"), "2.1.354");
        assert_eq!(read("v1.0.0"), "1.0.0");
        assert_eq!(version_in("codex 0.x"), None);
        let codex = named("codex").unwrap();
        assert!(codex.refuses("0.99.0").is_some());
        assert_eq!(codex.refuses("0.179.0-alpha.5.1"), None);
        assert_eq!(codex.refuses("1.0.0"), None);
        assert!(named("pi").unwrap().refuses("1.4.9").is_some());
    }

    #[test]
    fn a_login_that_is_over_is_none_and_a_gateway_has_no_end() {
        let now = "2026-12-24T12:00:00Z".parse().unwrap();
        let over = |how: &str, until: &str| {
            let said =
                format!(r#"{{"loggedIn":true,"authMethod":"{how}","loginExpiresAt":{until}}}"#);
            expired(said.as_bytes(), now)
        };
        assert!(over("claude.ai", r#""2026-12-24T03:12:36.000Z""#));
        assert!(!over("claude.ai", r#""2026-12-26T03:12:36.000Z""#));
        assert!(!over("claude.ai", "null"));
        assert!(!over("oauth_token", r#""2026-12-24T03:12:36.000Z""#));
        assert!(!expired(b"Logged in using ChatGPT", now));
    }

    #[test]
    fn homebrew_installs_are_recognized_by_their_real_path() {
        let keg = |p: &str| brewed(Path::new(p));
        assert_eq!(
            keg("/opt/homebrew/Caskroom/codex/0.1.0/codex").as_deref(),
            Some("codex")
        );
        assert_eq!(keg("/Users/me/.local/share/claude/versions/2.1.0"), None);
    }
}
