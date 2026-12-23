//! A coding agent that is installed on the user's machine and speaks a protocol that Sei knows.
//! What is said here only tells Sei how to start it. What it can do is tried out before it works.
use crate::{Invalid, no};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What the manifest says about one, by its name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Harness {
    /// Goes up when a conversation begun with the version before cannot go on with this one.
    pub version: u32,
    pub about: String,
    pub speaks: Speaks,
    /// The name of its program, which the user installs. It is looked for where a shell would.
    pub command: String,
    /// Its arguments, and what its environment gets besides what every sandbox has. In both, Sei
    /// fills in what [`BLANKS`] names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// How it can ask a model.
    pub models: BTreeSet<Api>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaks {
    /// The Agent Client Protocol, version 1, on standard input and output.
    Acp,
    /// Lines of text of its own. The plugin's program stands between it and Sei, and translates.
    Own,
}

/// What that program reads and writes, one in a line. It lives as long as the engine does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Line {
    /// A message of the Agent Client Protocol, version 1, from Sei or to it. The program has the
    /// part of the agent.
    Sei(serde_json::Value),
    /// A line from the engine or to it, without its end.
    Engine(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Api {
    /// `/v1/messages` of Anthropic.
    Messages,
    /// `/v1/responses` of OpenAI.
    Responses,
}

/// The model, the address where it is asked, the key for that address, what the address speaks,
/// and a port of this machine that is free for the harness's own use.
pub const BLANKS: [&str; 5] = ["{model}", "{url}", "{key}", "{api}", "{port}"];

impl Harness {
    pub(crate) fn check(&self, name: &str) -> Result<(), Invalid> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "._+-".contains(c);
        if name.contains('.')
            || !(1..=64).contains(&self.command.len())
            || self.command.starts_with(['-', '.'])
            || !self.command.chars().all(plain)
        {
            return no(format!(
                "the harness {name:?} has a name without dots, and the plain name of a program as \
                 its command"
            ));
        }
        if self.models.is_empty() {
            return no(format!(
                "the harness {name} does not say how it asks a model"
            ));
        }
        let kept = |name: &str| {
            let own = ["SEI_", "LD_", "DYLD_", "GIT_"];
            ["HOME", "PATH", "TMPDIR"].contains(&name)
                || own.iter().any(|own| name.starts_with(own))
        };
        for variable in self.env.keys() {
            let good = variable.starts_with(|c: char| c.is_ascii_uppercase())
                && (variable.chars())
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !good || kept(variable) {
                return no(format!(
                    "the harness {name} cannot set the variable {variable:?}"
                ));
            }
        }
        let long: usize = (self.args.iter())
            .chain(self.env.values())
            .map(String::len)
            .sum();
        let odd = |text: &String| text.contains('\0');
        if long > 32 << 10 || (self.args.iter()).chain(self.env.values()).any(odd) {
            return no(format!("the arguments of the harness {name} are too long"));
        }
        Ok(())
    }
}
