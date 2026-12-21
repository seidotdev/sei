//! The daemon's side of a Worker: start `sei worker` with its stdio as the link, serve that link
//! as `WorkerOnly`, and make sure the Worker's process group is gone afterwards.
use sei_link::frame;
use sei_types::{
    envelope::{Envelope, Flag, Reply},
    error::{ErrorCode, SeiError},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite};

/// How long a Worker gets to cancel its turn and stop its harness before it is killed.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(8);

/// Workers by process group, so shutdown can stop every one of them.
pub(crate) type Workers = Arc<Mutex<HashSet<u32>>>;

/// A `WorkerOnly` connection reaches only the Worker methods; every management method is
/// refused whatever the Worker sends.
fn admit(method: &str) -> Result<(), SeiError> {
    match method {
        "worker.claim" | "worker.report" => Ok(()),
        _ => Err(SeiError {
            code: ErrorCode::ScopeForbidden,
            message: format!("a Worker connection cannot call {method}"),
            retryable: false,
            details: None,
        }),
    }
}

/// Serve one Worker link: hand out `activity`, return the report. `None` when the Worker left
/// without reporting.
pub async fn serve_link<R, W>(
    mut reader: R,
    mut writer: W,
    activity: Value,
) -> io::Result<Option<Value>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    while let Some(Envelope::Request {
        id, method, params, ..
    }) = frame::read(&mut reader).await?
    {
        let result = admit(&method).map(|()| match method.as_str() {
            "worker.claim" => activity.clone(),
            _ => json!({}),
        });
        let report = (result.is_ok() && method == "worker.report").then_some(params);
        let reply = match result {
            Ok(result) => Reply::Success { ok: Flag, result },
            Err(error) => Reply::Failure { ok: Flag, error },
        };
        let written = frame::write(&mut writer, &Envelope::Response { id, reply }).await;
        if report.is_some() {
            return Ok(report);
        }
        written?;
    }
    Ok(None)
}

/// Removes the Worker from the registry once its group is gone, waiting for a graceful stop
/// first. Runs on every exit path, including a cancelled request.
struct Reap {
    pid: u32,
    child: Option<tokio::process::Child>,
    workers: Workers,
}

impl Drop for Reap {
    fn drop(&mut self) {
        let (pid, mut child, workers) = (self.pid, self.child.take(), self.workers.clone());
        tokio::spawn(async move {
            if let Some(child) = child.as_mut()
                && tokio::time::timeout(STOP_GRACE, child.wait())
                    .await
                    .is_err()
            {
                sei_worker::process::stop_group(pid, Duration::from_secs(1)).await;
            }
            workers.lock().unwrap().remove(&pid);
        });
    }
}

/// Run `activity` in a new Worker process and return its report. The Worker sees the base
/// environment plus `env`, the approved variables for this activity, and nothing else.
pub(crate) async fn run(
    activity: Value,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    workers: &Workers,
) -> Result<Value, SeiError> {
    let fail = |e: io::Error| SeiError {
        code: ErrorCode::Internal,
        message: e.to_string(),
        retryable: false,
        details: None,
    };
    let mut child = tokio::process::Command::new(std::env::current_exe().map_err(fail)?)
        .arg("worker")
        .env_clear()
        .envs(sei_worker::process::base_env())
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(fail)?;
    let pid = child
        .id()
        .ok_or_else(|| fail(io::Error::other("the Worker exited at start")))?;
    workers.lock().unwrap().insert(pid);
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let _reap = Reap {
        pid,
        child: Some(child),
        workers: workers.clone(),
    };
    // Dropping the link closes the Worker's stdin, which cancels its turn.
    let report = serve_link(stdout.expect("piped"), stdin.expect("piped"), activity)
        .await
        .map_err(fail)?;
    report.ok_or_else(|| fail(io::Error::other("the Worker exited without a report")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_types::envelope::Envelope;

    #[tokio::test]
    async fn worker_role_connection_is_confined_to_worker_only_methods() {
        let (daemon, worker) = tokio::io::duplex(64 * 1024);
        let (daemon_r, daemon_w) = tokio::io::split(daemon);
        let served = tokio::spawn(serve_link(daemon_r, daemon_w, json!({ "prompt": "p" })));
        let (mut r, mut w) = tokio::io::split(worker);
        let mut ask = async |method: &str| {
            let request = Envelope::Request {
                id: method.into(),
                method: method.into(),
                idempotency_key: None,
                traceparent: None,
                params: json!({}),
            };
            frame::write(&mut w, &request).await.unwrap();
            match frame::read(&mut r).await.unwrap() {
                Some(Envelope::Response { reply, .. }) => reply,
                other => panic!("{other:?}"),
            }
        };
        for method in [
            "session.hello",
            "daemon.stop",
            "daemon.status",
            "project.register",
            "project.remove",
            "project.approve_config",
            "workspace.create",
            "workspace.archive",
            "workspace.approve_hooks",
            "session.exec",
            "access.grant",
            "device.list",
            "diary.read",
            "gate.answer",
        ] {
            match ask(method).await {
                Reply::Failure { error, .. } => {
                    assert_eq!(error.code, ErrorCode::ScopeForbidden, "{method}")
                }
                Reply::Success { .. } => panic!("{method} was allowed on a Worker connection"),
            }
        }
        assert!(
            matches!(ask("worker.claim").await, Reply::Success { result, .. } if result["prompt"] == "p")
        );
        assert!(matches!(ask("worker.report").await, Reply::Success { .. }));
        assert_eq!(served.await.unwrap().unwrap(), Some(json!({})));
    }
}
