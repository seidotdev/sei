//! A delegated turn's acceptance check: what was asked for, how each run is recorded, and
//! whether a failure may be repaired.
use sei_types::{
    error::{ErrorCode, SeiError},
    event::Outcome,
    id::{CheckpointId, HostId},
    store::VerificationFact,
};
use sei_worker::{
    stream::Redactor,
    verify::{Check, Status, Verification, freeze},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc, time::Duration};

/// Repairs one request may ask for.
const MAX_REPAIRS: u64 = 3;
/// How long one run of the check may take.
const TIME_LIMIT: Duration = Duration::from_secs(600);

/// A check frozen before the turn was accepted. Every run in the request uses this one.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Gate {
    check: Check,
    id: String,
    /// The command as history may show it.
    shown: String,
    limit: u64,
    /// Never written down. The next daemon sets its own; the Worker redacts in any case.
    #[serde(skip)]
    pub redactor: Arc<Redactor>,
    /// The checkpoint taken before the agent's first change.
    pub start: Option<CheckpointId>,
    runs: Vec<Value>,
    last: Option<Verification>,
}

impl Gate {
    /// The check in `params`, frozen against the files in `root` as they are now.
    pub(crate) async fn requested(
        params: &Value,
        root: &str,
        redactor: &Arc<Redactor>,
    ) -> Result<Option<Self>, SeiError> {
        let invalid = |message: String| SeiError {
            code: ErrorCode::InvalidParams,
            message,
            retryable: false,
            details: None,
        };
        let limit = match &params["repair_attempts"] {
            Value::Null => 0,
            n => n
                .as_u64()
                .filter(|n| *n <= MAX_REPAIRS)
                .ok_or_else(|| invalid(format!("repair_attempts is at most {MAX_REPAIRS}")))?,
        };
        let command = match &params["verify"] {
            Value::Null if limit == 0 => return Ok(None),
            Value::Null => return Err(invalid("repair_attempts needs a check".into())),
            command => command
                .as_str()
                .filter(|c| !c.trim().is_empty())
                .ok_or_else(|| invalid("verify must be a command".into()))?
                .to_owned(),
        };
        let root = PathBuf::from(root);
        let check = tokio::task::spawn_blocking(move || freeze(&command, TIME_LIMIT, &root))
            .await
            .map_err(|e| invalid(e.to_string()))?
            .map_err(|e| invalid(format!("the check cannot be frozen: {e}")))?;
        Ok(Some(Self::frozen(check, limit, redactor)))
    }

    /// The check of a race, which was frozen where all of its candidates started. However often
    /// one goes on, its own changes never become a part of that.
    pub(crate) fn of_race(check: Value, limit: u64, redactor: &Arc<Redactor>) -> Option<Self> {
        let check: Check = serde_json::from_value(check).ok()?;
        Some(Self::frozen(check, limit, redactor))
    }

    fn frozen(check: Check, limit: u64, redactor: &Arc<Redactor>) -> Self {
        let digest = Sha256::digest(serde_json::to_vec(&check).unwrap_or_default());
        Self {
            shown: redactor.all(&check.command).text,
            check,
            id: digest.iter().map(|b| format!("{b:02x}")).collect(),
            limit,
            redactor: redactor.clone(),
            start: None,
            runs: Vec::new(),
            last: None,
        }
    }

    /// Whatever the check says, there is no other repair.
    pub(crate) fn no_repair(&mut self) {
        self.limit = self.runs.len().saturating_sub(1) as u64;
    }

    /// What the idempotency key stands for besides the prompt.
    pub(crate) fn request(&self) -> Value {
        json!({ "command": self.shown, "repair_attempts": self.limit })
    }

    pub(crate) fn check(&self) -> &Check {
        &self.check
    }

    /// Record one turn's check from the Worker's report. Anything but a report that says so
    /// is not a pass.
    pub(crate) fn record(
        &mut self,
        report: Option<&Value>,
        candidate: Option<CheckpointId>,
        turn: &str,
        host: Option<HostId>,
    ) -> VerificationFact {
        let mut run = report
            .and_then(|r| serde_json::from_value::<Verification>(r["verification"].clone()).ok())
            .unwrap_or_else(|| {
                Verification::not_run(Status::Unverified, "the Worker did not report a check")
            });
        if candidate.is_none() && matches!(run.status, Status::Passed | Status::Failed) {
            run.status = Status::Unverified;
            run.reason = "the checked code was not captured".into();
        }
        if let Some(environment) = &mut run.environment {
            environment.host = host;
        }
        run.output = self.redactor.all(&run.output).text;
        let detail = json!({
            "type": "verification", "attempt": self.runs.len(), "command": self.shown,
            "start_revision": self.start, "status": run.status, "exit_code": run.exit_code,
            "duration_ms": run.duration_ms, "output": run.output,
            "changed_files": run.changed_pins, "environment": run.environment,
        });
        // Attempt 0 is the first check; attempt n follows repair n.
        let mut shown = detail.clone();
        shown["reason"] = json!(run.reason);
        shown["candidate_revision"] = json!(candidate);
        self.runs.push(shown);
        let fact = VerificationFact {
            candidate_revision: candidate.map_or(format!("uncaptured:{turn}"), |c| c.to_string()),
            check_id: self.id.clone(),
            outcome: match run.status {
                Status::Passed => Outcome::Succeeded,
                Status::Failed => Outcome::Failed,
                Status::TimedOut => Outcome::TimedOut,
                Status::Cancelled => Outcome::Cancelled,
                Status::Unverified => Outcome::NotRun,
            },
            reason: run.reason.clone(),
            detail,
        };
        self.last = Some(run);
        fact
    }

    /// The next repair and its prompt. Only a check that ran and failed is repaired, never
    /// one that timed out, was cancelled or could not be trusted.
    pub(crate) fn repair(&self) -> Option<(usize, String)> {
        let last = self.last.as_ref()?;
        let done = self.runs.len() - 1;
        if last.status != Status::Failed || done as u64 >= self.limit {
            return None;
        }
        Some((
            done + 1,
            format!(
                "The acceptance check failed: {}.\n\nCommand:\n{}\n\nOutput (its end):\n{}\n\n\
                 Fix the code so that this same check passes. Do not change the check, the \
                 scripts it runs or the existing tests; if one of them has to change, stop and \
                 say so.",
                last.reason, self.shown, last.output
            ),
        ))
    }

    /// The result a client sees. `stopped` says why no further repair ran, if one was due.
    pub(crate) fn result(&self, stopped: Option<String>) -> Value {
        json!({
            "status": self.last.as_ref().map(|v| v.status),
            "reason": self.last.as_ref().map(|v| &v.reason),
            "check_id": self.id, "command": self.shown,
            "repair_attempts": self.limit, "repairs": self.runs.len().saturating_sub(1),
            "stopped": stopped, "runs": self.runs,
        })
    }
}
