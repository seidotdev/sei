//! What Sei and a plugin say to each other: one JSON object in each line, on the plugin's standard
//! input and output. Its error output is only for people who look for a fault.
//!
//! Sei starts the program for each call anew and says `call`. The plugin may `ask` for what other
//! plugins offer, have a request `send`, or `keep` something for the next time, and gets `answer`
//! or `refused` for each. It ends with `done` or `failed`, and then leaves.
use crate::request::Send;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What Sei asks for before a version takes the place of another one. Any answer will do, also that
/// it failed; none means that it cannot run.
pub const CHECK: &str = "sei.check";
/// Most bytes of one line, either way.
pub const LINE: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToPlugin {
    Call(Call),
    Answer { id: u64, output: Value },
    Refused { id: u64, why: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub capability: String,
    pub version: u32,
    pub input: Value,
    /// Where its own files are.
    pub plugin: String,
    /// Where the files of the project are, if it may read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum FromPlugin {
    Ask {
        /// Its own number for this, a new one each time.
        id: u64,
        capability: String,
        version: u32,
        input: Value,
    },
    /// Have one of the requests in its manifest sent. The answer is what became of it.
    Send {
        id: u64,
        #[serde(flatten)]
        send: Send,
    },
    /// Read what it kept under this key. With a `revision`, put `value` in the place of exactly
    /// that one, or delete it if there is no value. 0 stands for nothing.
    Keep {
        id: u64,
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Value>,
    },
    Done {
        output: Value,
    },
    Failed {
        why: String,
    },
}
