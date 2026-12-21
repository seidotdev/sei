//! Vendor harness drivers. Each one owns its vendor process and reports what the vendor did.
pub mod codex;

use serde::{Deserialize, Serialize};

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
    /// Paths `git status` shows changed after the turn that were clean before it: what the
    /// Worker verified in the workspace itself.
    #[serde(default)]
    pub workspace_changes: Vec<String>,
    /// Tools the vendor ran on its own authority, kept as evidence only.
    pub observed_tools: Vec<String>,
}
