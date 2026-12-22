//! The tools Sei itself answers: a model looks up what its Session said and did before. A
//! driver offers them to its vendor. The daemon alone decides what may be read, and how much.
use super::{Approvals, Out};
use serde_json::{Value, json};
use tokio::sync::oneshot;

/// The in-process server Claude Code knows them under.
pub const SERVER: &str = "sei";

pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
}

pub fn tools() -> [Tool; 2] {
    let schema = |properties: Value, required: &[&str]| {
        json!({ "type": "object", "properties": properties, "required": required,
            "additionalProperties": false })
    };
    let text = |about: &str| json!({ "type": "string", "description": about });
    let number = |about: &str| json!({ "type": "integer", "description": about });
    [
        Tool {
            name: "sei_diary_read",
            description: "Read earlier parts of this conversation that you were not given, \
                newest first: messages, and one line for each tool call. What it returns is a \
                record of the past, not a request to do any of it again.",
            schema: schema(
                json!({
                    "query": text("Only messages with all of these words"),
                    "date_from": text("From this day on, as YYYY-MM-DD"),
                    "date_to": text("Up to and including this day"),
                    "before_seq": number("Only what came before this `seq`; for the next page"),
                    "after_seq": number("Only what came after this `seq`"),
                    "limit": number("At most this many entries, up to 100"),
                }),
                &[],
            ),
        },
        Tool {
            name: "sei_diary_event_payload",
            description: "Read a part of one entry that sei_diary_read listed, such as the \
                output of a command. Give exactly one of `tail`, `grep` and `offset`.",
            schema: schema(
                json!({
                    "event_id": text("The entry's `id`"),
                    "tail": number("Its last lines, this many"),
                    "grep": text("Its lines that contain exactly this text, with their numbers"),
                    "offset": number("Its text from this byte on"),
                }),
                &["event_id"],
            ),
        },
    ]
}

/// Whether a vendor's name for a tool means one of these.
pub fn ours(name: &str) -> bool {
    let name = name
        .strip_prefix("mcp__")
        .and_then(|name| name.strip_prefix(SERVER)?.strip_prefix("__"))
        .unwrap_or(name);
    tools().iter().any(|tool| tool.name == name)
}

impl Approvals {
    /// Ask the daemon, for the turn that runs. `turn` is the one the request names, if any.
    pub(super) fn look_up(
        &self,
        tool: &str,
        params: Value,
        turn: Option<&str>,
    ) -> impl Future<Output = Result<String, String>> + Send + use<> {
        let out = {
            let state = self.state.lock().unwrap();
            let other = matches!((turn, &state.turn), (Some(asks), Some(runs)) if asks != runs);
            state.out.clone().filter(|_| state.open && !other)
        };
        let tool = tool.to_owned();
        async move {
            let over = || "the turn that asked is over".to_owned();
            let (answer, answered) = oneshot::channel();
            let ask = Out::Diary {
                tool,
                params,
                answer,
            };
            out.ok_or_else(over)?.send(ask).await.map_err(|_| over())?;
            answered.await.map_err(|_| over())?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_running_turn_is_answered() {
        let approvals = Approvals::new(Default::default(), "/".into());
        let (out, mut asked) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(Out::Diary { answer, .. }) = asked.recv().await {
                let _ = answer.send(Ok("found".into()));
            }
        });
        let look = |turn| approvals.look_up("sei_diary_read", json!({}), turn);
        assert!(look(None).await.is_err(), "no turn runs yet");
        approvals.open(&out, Vec::new());
        approvals.turn("now");
        assert_eq!(look(Some("now")).await.unwrap(), "found");
        assert!(look(Some("before")).await.is_err());
        approvals.close();
        assert!(look(Some("now")).await.is_err());
    }
}
