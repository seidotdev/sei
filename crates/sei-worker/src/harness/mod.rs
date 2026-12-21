//! Vendor harness drivers. Each one owns its vendor process and reports what the vendor did.
pub mod codex;
pub mod installer;

use serde::{Deserialize, Serialize};

/// What a harness driver reports to the daemon, in order.
#[derive(Debug)]
pub enum Out {
    /// The vendor's process group, for the daemon to see gone if the Worker dies first.
    Process(u32),
    /// Safe live text. Never stored.
    Delta(crate::stream::Delta),
    /// Redacted text an event about to be sent refers to by SHA-256.
    Blob { sha256: String, text: String },
    /// One atomic batch of facts, each `{id, turn_id, raw_event_id, occurred_at, content}`.
    Facts(Vec<serde_json::Value>),
}

/// How a turn ended, as the vendor or the Worker observed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum TurnEnd {
    Completed,
    Interrupted,
    Failed {
        reason: String,
    },
    /// The harness asked for something not authorized and nobody could approve it.
    Blocked {
        requests: Vec<String>,
    },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub end: TurnEnd,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    /// The final assistant message.
    pub message: String,
    /// Files the vendor reported changing. A claim, not proof: Codex may also write with shell
    /// commands, which it does not report as file changes.
    pub changed_files: Vec<String>,
    /// Paths whose content the Worker saw change during the turn: new to `git status`, gone
    /// from it, or dirty before and after with different content. `None` when git could not
    /// answer, which never means "nothing changed".
    #[serde(default)]
    pub workspace_changes: Option<Vec<String>>,
    /// Why `workspace_changes` is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_check_error: Option<String>,
    /// Tools the vendor ran on its own authority, kept as evidence only.
    pub observed_tools: Vec<String>,
    /// The prompt was never sent, because the vendor thread could not be continued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_sent: Option<NotSent>,
}

/// Why a prompt was not sent, and whether trying again later can help.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotSent {
    /// The vendor no longer has the thread.
    ThreadGone,
    /// It could not be reached or refused for another reason; the thread may still be there.
    Unavailable,
}

impl TurnOutcome {
    pub fn failed(reason: String) -> Self {
        Self {
            end: TurnEnd::Failed { reason },
            thread_id: None,
            turn_id: None,
            message: String::new(),
            changed_files: Vec::new(),
            workspace_changes: None,
            workspace_check_error: None,
            observed_tools: Vec::new(),
            not_sent: None,
        }
    }
}
