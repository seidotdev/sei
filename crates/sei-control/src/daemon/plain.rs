//! A protocol of nothing but what the daemon needs, to show in tests that another one can take the
//! place of AG-UI. It also does what a broken one might do.
use crate::{
    interaction::{
        Asked, End, Interaction, Operation, Part, Request, Said, Say, Shown, Teller, invalid,
    },
    ui::{Drawn, Interface, NOTHING, Refusal, Scene, Taken, Up},
};
use sei_link::{follow::Seen, rpc::Told};
use sei_types::{error::SeiError, store::ClientCall};
use serde_json::{Value, json};

pub(super) struct Plain;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Asks {
    to: String,
    #[serde(default)]
    id: String,
    say: Option<String>,
    r#do: Option<Value>,
}

impl Interaction for Plain {
    fn read(&self, body: &[u8]) -> Result<(Request, Box<dyn Teller>), SeiError> {
        let asks: Asks = serde_json::from_slice(body).map_err(|e| invalid(e.to_string()))?;
        match asks.id.as_str() {
            "panics" => panic!("as the test wants"),
            "hangs" => std::thread::sleep(std::time::Duration::from_secs(8)),
            _ => {}
        }
        let huge = asks.id == "huge";
        let mut warnings = Vec::new();
        let asked = match (asks.r#do, asks.say) {
            (Some(what), None) => Asked::Do(Operation::read(what, &mut warnings)?),
            (None, Some(text)) => Asked::Say(Say {
                news: vec![Said {
                    id: asks.id,
                    parts: vec![Part::Text(text)],
                }],
                context: Vec::new(),
                answers: Vec::new(),
                offers: None,
            }),
            _ => return Err(invalid("either say or do something")),
        };
        let request = Request {
            thread: asks.to,
            asked,
            draws: None,
            models: None,
            warnings,
        };
        Ok((request, Box::new(Tells { mine: None, huge })))
    }

    fn carries(&self, _: &str, _: &str) -> bool {
        false
    }
}

/// A way to describe panels that has nothing in common with A2UI but its place.
pub(super) struct Lines;

impl Interface for Lines {
    fn catalogs(&self) -> Vec<String> {
        vec!["lines".into()]
    }

    fn understood(&self, capabilities: &Value) -> Result<Vec<String>, SeiError> {
        Ok(match capabilities["2.0"] == true {
            true => self.catalogs(),
            false => Vec::new(),
        })
    }

    fn draw(&self, _: &str, scene: &Scene, _: &[String]) -> Option<Drawn> {
        let line = match scene {
            Scene::Panel { panel, buttons } => {
                json!({ "lines": [panel.summary], "press": buttons })
            }
            Scene::Diff { title, .. } | Scene::Approval { title, .. } => {
                json!({ "lines": [title] })
            }
        };
        Some(Drawn {
            catalog: "lines".into(),
            operations: vec![line],
        })
    }

    fn model(&self, _: &str, _: &[Value]) -> Value {
        json!({})
    }

    fn filled(&self, operations: &[Value], _: &Value) -> Vec<Value> {
        operations.to_vec()
    }

    fn places(&self, _: &str, _: &[Value]) -> std::collections::BTreeSet<String> {
        Default::default()
    }

    fn agrees(&self, _: &str, _: &[Value], _: &Value) -> bool {
        true
    }

    fn models(&self, _: &Value) -> Result<serde_json::Map<String, Value>, SeiError> {
        Err(invalid(NOTHING))
    }

    fn tells(&self, models: serde_json::Map<String, Value>) -> Value {
        json!(models)
    }

    fn offers(&self) -> Value {
        json!({ "2.0": true })
    }

    fn take(&self, _: &[Value]) -> Result<Taken, Refusal> {
        Err(Refusal {
            error: Box::new(invalid(NOTHING)),
            reply: None,
        })
    }

    fn read(&self, _: &str, _: &[Value], message: &Value) -> Result<Up, SeiError> {
        let button = message["pressed"].as_str();
        let button = button.ok_or_else(|| invalid("only something pressed is understood"))?;
        Ok(Up::Press {
            button: button.into(),
            fields: serde_json::Map::new(),
        })
    }

    fn unknown_function(&self, _: &str, _: &str) -> Value {
        Value::Null
    }
}

struct Tells {
    mine: Option<(String, bool)>,
    huge: bool,
}

fn line(what: &Value) -> String {
    format!("data: {what}\n\n")
}

impl Teller for Tells {
    fn start(&mut self, _: Vec<String>) -> String {
        line(&json!({ "start": true }))
    }

    fn notice(&mut self, told: Told, _: Option<usize>) -> String {
        line(&json!({ "topic": told.topic, "data": told.data }))
    }

    fn panel(&mut self, shown: Shown) -> String {
        line(&json!({ "panel": shown.summary }))
    }

    fn within_panel(&mut self, _: &str, _: Value) -> String {
        String::new()
    }

    fn calls(&mut self, _: &[ClientCall]) -> String {
        String::new()
    }

    fn answers(&mut self, input: &str) {
        self.mine = Some((input.to_owned(), false));
    }

    fn all(&mut self, _: Option<String>) {}

    fn seen(&mut self, seen: Seen) -> String {
        let (Seen::Event { event, .. }, Some((input, mine))) = (seen, &mut self.mine) else {
            return String::new();
        };
        match event["kind"].as_str() {
            Some("message.user") => *mine = event["id"] == **input,
            Some("message.assistant") if *mine && self.huge => {
                return line(&json!({ "said": "x".repeat(17 << 20) }));
            }
            Some("message.assistant") if *mine => {
                return line(&json!({ "said": event["payload_json"]["text"] }));
            }
            _ => {}
        }
        String::new()
    }

    fn panels(&mut self) -> Vec<String> {
        Vec::new()
    }

    fn reached(&mut self, _: &str) -> String {
        String::new()
    }

    fn again(&mut self) {}

    fn end(&mut self, end: End) -> String {
        line(&match end {
            End::Done(result) => json!({ "done": result }),
            End::Waits(calls, questions, _) => json!({ "waits": calls.len() + questions.len() }),
            End::Cancelled => json!({ "cancelled": true }),
            End::Failed(e) => json!({ "failed": e.message }),
        })
    }
}
