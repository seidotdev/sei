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
use std::{io, path::PathBuf};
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

/// `codex` from `SEI_CODEX_BIN`, else the first one on `PATH`.
fn codex_program() -> io::Result<PathBuf> {
    if let Some(bin) = std::env::var_os("SEI_CODEX_BIN") {
        return Ok(bin.into());
    }
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("codex"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "codex is not installed on PATH"))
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
    // shortcut: a path already dirty before the turn is not reported again even if the turn
    // changed it further; compare content hashes when results feed review.
    let before = crate::loss::uncommitted(&activity.cwd).unwrap_or_default();
    let cwd = activity.cwd.clone();
    let spec = codex::TurnSpec {
        program: codex_program()?,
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
            outcome.workspace_changes = crate::loss::uncommitted(&cwd)
                .unwrap_or_default()
                .into_iter()
                .filter(|path| !before.contains(path))
                .collect();
            json!({ "outcome": outcome })
        }
        Err(e) => json!({ "outcome": TurnOutcome {
            end: TurnEnd::Failed { reason: e.to_string() },
            thread_id: None, turn_id: None, message: String::new(),
            changed_files: Vec::new(), workspace_changes: Vec::new(), observed_tools: Vec::new(),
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
