//! Being asked before, or told after, Sei does something that reaches somebody else. A hook never
//! changes what is done, and never allows anything: it says no, or it only looks.
use crate::{Invalid, no};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// What the manifest says about one, by its name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    /// Goes up when it is asked or answers in another way than before.
    pub version: u32,
    pub about: String,
    pub does: Does,
    pub on: BTreeSet<Act>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Does {
    /// Nothing is done unless it answers in time that it has no objection.
    Veto,
    /// It is told what was done, some time later. Nobody waits for it.
    Observe,
}

/// What leaves Sei.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    /// The work of a Task comes to a branch.
    Deliver,
    /// An agent pushes a commit to a Git host.
    Push,
    /// An answer goes to somebody in a channel.
    Reply,
    /// A request of a plugin goes to a service.
    Request,
}

impl Act {
    pub fn name(self) -> &'static str {
        match self {
            Self::Deliver => "deliver",
            Self::Push => "push",
            Self::Reply => "reply",
            Self::Request => "request",
        }
    }
}

/// What a hook is asked with, as the `input` of a call by its name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Asked {
    pub act: Act,
    /// The same for the question before and what is told after.
    pub id: String,
    /// All that is about to be done, and exactly that.
    pub what: Value,
    /// For one that observes: `done`, `failed`, or `unknown` if nobody can say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub became: Option<String>,
}

/// The `output` of one that may say no.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// `{"ok": true}`
    NoObjection,
    /// `{"refuse": "why"}`
    Refused(String),
}

impl Verdict {
    /// Anything that is not clearly one of the two is neither.
    pub fn read(output: &Value) -> Result<Self, Invalid> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case", deny_unknown_fields)]
        enum Said {
            Ok(bool),
            Refuse(String),
        }
        match serde_json::from_value(output.clone()) {
            Ok(Said::Ok(true)) => Ok(Self::NoObjection),
            Ok(Said::Refuse(why)) if !why.trim().is_empty() && why.len() <= 4 << 10 => {
                Ok(Self::Refused(why))
            }
            _ => no("it says neither {\"ok\": true} nor {\"refuse\": \"why\"}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_clear_answer_is_one() {
        assert_eq!(
            Verdict::read(&json!({ "ok": true })),
            Ok(Verdict::NoObjection)
        );
        assert_eq!(
            Verdict::read(&json!({ "refuse": "red" })),
            Ok(Verdict::Refused("red".into()))
        );
        for unclear in [
            json!({}),
            json!(true),
            json!("ok"),
            json!({ "ok": false }),
            json!({ "ok": 1 }),
            json!({ "refuse": "" }),
            json!({ "ok": true, "refuse": "red" }),
            json!({ "ok": true, "to": "elsewhere" }),
        ] {
            assert!(Verdict::read(&unclear).is_err(), "{unclear}");
        }
    }
}
