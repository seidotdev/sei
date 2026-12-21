//! The Worker's side of its link to the daemon: claim one activity, run it, report the outcome.
//! The link is the Worker's own stdin and stdout, which the daemon serves as `WorkerOnly`.
use crate::{
    harness::{TurnEnd, TurnOutcome, codex},
    policy::Policy,
    process::clean_env,
};
use sei_link::frame;
use sei_types::envelope::{Envelope, Reply};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io, path::PathBuf};
use tokio::io::{AsyncRead, AsyncWrite};

/// One activity: a Codex turn in `cwd`.
#[derive(Debug, serde::Deserialize)]
struct Activity {
    cwd: PathBuf,
    prompt: String,
    /// Extra variables the Owner allowed this harness to see, by name.
    #[serde(default)]
    pass_env: Vec<String>,
    run_marker: String,
    /// The `codex` binary, when the daemon was told one; else the first on `PATH`.
    #[serde(default)]
    program: Option<PathBuf>,
}

async fn call<R, W>(
    reader: &mut R,
    writer: &mut W,
    id: &str,
    method: &str,
    params: Value,
) -> io::Result<Value>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let request = Envelope::Request {
        id: id.into(),
        method: method.into(),
        idempotency_key: None,
        traceparent: None,
        params,
    };
    frame::write(writer, &request).await?;
    match frame::read(reader).await? {
        Some(Envelope::Response {
            reply: Reply::Success { result, .. },
            ..
        }) => Ok(result),
        Some(Envelope::Response {
            reply: Reply::Failure { error, .. },
            ..
        }) => Err(io::Error::other(error.message)),
        _ => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

/// The first `codex` on `PATH`.
fn codex_on_path() -> io::Result<PathBuf> {
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("codex"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "codex is not installed on PATH"))
}

/// Each path `git status` lists, with a hash of its content (`None` when it is not a file).
fn snapshot(cwd: &std::path::Path) -> io::Result<BTreeMap<String, Option<[u8; 32]>>> {
    crate::loss::uncommitted(cwd)?
        .into_iter()
        .map(|path| {
            let hash = match std::fs::read(cwd.join(&path)) {
                Ok(bytes) => Some(Sha256::digest(&bytes).into()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
                    ) =>
                {
                    None
                }
                Err(e) => return Err(e),
            };
            Ok((path, hash))
        })
        .collect()
}

/// Paths that appeared, disappeared, or changed content between two snapshots.
fn changed(
    before: &BTreeMap<String, Option<[u8; 32]>>,
    after: &BTreeMap<String, Option<[u8; 32]>>,
) -> Vec<String> {
    let mut paths: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|p| before.get(*p) != after.get(*p))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Serve one activity. The run is cancelled when the daemon closes the link or `stop` resolves.
pub async fn serve<R, W>(
    mut reader: R,
    mut writer: W,
    stop: impl Future<Output = ()>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let activity: Activity = serde_json::from_value(
        call(&mut reader, &mut writer, "1", "worker.claim", json!({})).await?,
    )
    .map_err(io::Error::other)?;
    let before = snapshot(&activity.cwd);
    let cwd = activity.cwd.clone();
    let spec = codex::TurnSpec {
        program: match activity.program.clone() {
            Some(program) => program,
            None => codex_on_path()?,
        },
        env: clean_env(
            std::env::vars_os(),
            &activity.pass_env,
            &activity.run_marker,
        ),
        cwd: activity.cwd,
        prompt: activity.prompt,
        // Nobody answers approvals over this link yet: anything not granted fails closed.
        policy: Policy::default(),
    };
    // The daemon sends nothing until the report, so a readable link means it closed.
    let closed = async {
        let _ = frame::read(&mut reader).await;
    };
    let outcome = {
        let cancel = async {
            tokio::select! {
                () = closed => {}
                () = stop => {}
            }
        };
        codex::run_turn(spec, cancel).await
    };
    let report = match outcome {
        Ok(mut outcome) => {
            match (before, snapshot(&cwd)) {
                (Ok(before), Ok(after)) => {
                    outcome.workspace_changes = Some(changed(&before, &after))
                }
                (Err(e), _) | (_, Err(e)) => outcome.workspace_check_error = Some(e.to_string()),
            }
            json!({ "outcome": outcome })
        }
        Err(e) => json!({ "outcome": TurnOutcome {
            end: TurnEnd::Failed { reason: e.to_string() },
            thread_id: None, turn_id: None, message: String::new(),
            changed_files: Vec::new(), workspace_changes: None,
        workspace_check_error: None, observed_tools: Vec::new(),
        } }),
    };
    // The link may already be gone after a cancel; the daemon then has nothing to record.
    let request = Envelope::Request {
        id: "2".into(),
        method: "worker.report".into(),
        idempotency_key: None,
        traceparent: None,
        params: report,
    };
    let _ = frame::write(&mut writer, &request).await;
    Ok(())
}
