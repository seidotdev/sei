//! A protocol of nothing but what the daemon needs, to show in tests that another one can take the
//! place of AG-UI. It also does what a broken one might do.
use crate::interaction::{
    Asked, End, Interaction, Operation, Part, Request, Said, Say, Teller, invalid,
};
use sei_link::{follow::Seen, rpc::Told};
use sei_types::error::SeiError;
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
            }),
            _ => return Err(invalid("either say or do something")),
        };
        let request = Request {
            thread: asks.to,
            asked,
            warnings,
        };
        Ok((request, Box::new(Tells { mine: None, huge })))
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

    fn reached(&mut self, _: &str) -> String {
        String::new()
    }

    fn again(&mut self) {}

    fn end(&mut self, end: End) -> String {
        line(&match end {
            End::Done(result) => json!({ "done": result }),
            End::Cancelled => json!({ "cancelled": true }),
            End::Failed(e) => json!({ "failed": e.message }),
        })
    }
}
