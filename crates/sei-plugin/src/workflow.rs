//! Work that goes on from one event to the next, for days if it has to, while no program of the
//! plugin runs. Sei keeps where it stands. The plugin only says what comes next: Sei gives it what
//! it said last and what happened since, and it answers with one step. It is asked anew for each,
//! maybe twice for the same one, so it keeps nothing and changes nothing itself.
use crate::{
    Invalid, no,
    request::{Became, Send},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// What the manifest says about one, by its name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    /// Goes up when what it kept before no longer means the same.
    pub version: u32,
    pub about: String,
    /// Where an event says what it is about, such as `check_run.head_sha`. There is one piece of
    /// work for each of these, whatever else happens to it. If this is missing, or an event does
    /// not say it, there is one for each event, however often that is told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub once_for: Option<String>,
}

/// What a step is asked with, as the `input` of a call by the workflow's name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Asked {
    pub why: Why,
    /// What it said last, or null.
    pub state: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// This began it.
    Began(Event),
    /// It waited for this.
    Event(Event),
    /// It waited, and nothing came in time.
    Late,
    /// Its Task came this far.
    Task(Ended),
    /// This became of the request that it had sent. It is never `unknown`: until somebody knows, the
    /// work rests.
    Request(Became),
    /// Sei did not do what it said last, and everything is as it was before that.
    Refused(String),
}

/// Something that happened outside, told by a service that proved who it is, about somebody whom
/// the user trusts. What is written in it is still only what somebody wrote.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Such as `check_run.completed`.
    pub kind: String,
    /// Such as `acme/api#42`.
    pub thread: String,
    pub sender: String,
    pub at: String,
    /// All that the service told.
    pub body: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    /// `delivered`: an agent says it is done and the user has not decided yet. `accepted` and
    /// `cancelled` are what the user decided. `failed`: it does not go on by itself.
    pub state: String,
    /// What the agent said at the end, if it said something.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
}

/// What comes next, as the `output` of the call: one of the five, and what to keep for the step
/// after it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Next {
    #[serde(default)]
    pub state: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<Wait>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub again: Option<Again>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<Send>,
    /// It is over. This is for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<String>,
}

/// Rest until such an event comes from the same service, or until the time is over.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    /// Kinds of events. `check_run` stands for `check_run.completed` too.
    pub on: Vec<String>,
    /// What an event has to say at each path in it, such as `check_run.head_sha`.
    #[serde(default, rename = "match", skip_serializing_if = "BTreeMap::is_empty")]
    pub says: BTreeMap<String, String>,
    pub hours: u32,
}

/// Have an agent do this. The user looks at it first, unless they said that these may start by
/// themselves. There is one Task for each piece of work.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub title: String,
    pub objective: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_when: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Have the same Task go on, with this added to what it is told. Another harness gets the
/// conversation as far as it was. If that one cannot take it, all stays where it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Again {
    pub say: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Most bytes of what is kept, and most hours of a wait.
pub const STATE: usize = 64 << 10;
pub const HOURS: u32 = 24 * 90;
const TEXT: usize = 32 << 10;

impl Next {
    /// Read an answer, and make sure that it says exactly one thing that can be done.
    pub fn read(output: &Value) -> Result<Self, Invalid> {
        let next: Self = serde_json::from_value(output.clone())
            .map_err(|e| Invalid(format!("its step cannot be used: {e}")))?;
        let given = [
            next.wait.is_some(),
            next.task.is_some(),
            next.again.is_some(),
            next.request.is_some(),
            next.done.is_some(),
        ];
        if given.iter().filter(|given| **given).count() != 1 {
            return no("a step says exactly one of wait, task, again, request and done");
        }
        if next.state.to_string().len() > STATE {
            return no("it wants to keep more than 64 KB");
        }
        let short = |text: &str, most: usize| !text.trim().is_empty() && text.len() <= most;
        if let Some(wait) = &next.wait {
            let kinds = (1..=20).contains(&wait.on.len()) && wait.on.iter().all(|k| short(k, 100));
            let says = wait.says.len() <= 20
                && wait
                    .says
                    .iter()
                    .all(|(k, v)| short(k, 200) && v.len() <= 1000);
            if !kinds || !says || !(1..=HOURS).contains(&wait.hours) {
                return no("it waits for 1 to 20 kinds of events, for 1 hour to 90 days");
            }
        }
        if let Some(task) = &next.task
            && !(short(&task.title, 200)
                && short(&task.objective, TEXT)
                && task.done_when.as_ref().is_none_or(|text| short(text, TEXT)))
        {
            return no("a Task has a title of at most 200 bytes, and texts of at most 32 KB each");
        }
        let more = next
            .again
            .as_ref()
            .map(|again| &again.say)
            .or(next.done.as_ref());
        if more.is_some_and(|text| !short(text, 4 << 10)) {
            return no("what it says has 1 byte to 4 KB");
        }
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_step_says_exactly_one_thing_that_can_be_done() {
        let wait =
            |hours: u32| json!({ "on": ["check_run"], "match": { "a.b": "1" }, "hours": hours });
        for good in [
            json!({ "wait": wait(1), "state": [1] }),
            json!({ "task": { "title": "Fix it", "objective": "Look", "harness": "codex" } }),
            json!({ "again": { "say": "It failed again" } }),
            json!({ "request": { "name": "build.start", "input": {} } }),
            json!({ "done": "All is well" }),
        ] {
            assert_eq!(
                json!(Next::read(&good).unwrap())["state"],
                good["state"],
                "{good}"
            );
        }
        for bad in [
            json!({}),
            json!({ "done": "a", "again": { "say": "b" } }),
            json!({ "wait": wait(0) }),
            json!({ "wait": wait(HOURS + 1) }),
            json!({ "wait": { "on": [], "hours": 1 } }),
            // Nothing that it might take for understood.
            json!({ "wait": { "on": ["a"], "hours": 1, "unless": "x" } }),
            json!({ "task": { "title": "a", "objective": "b", "approved": true } }),
            json!({ "done": "a", "send": "b" }),
            json!({ "done": "a", "state": "x".repeat(STATE) }),
        ] {
            assert!(Next::read(&bad).is_err(), "{bad}");
        }
    }
}
