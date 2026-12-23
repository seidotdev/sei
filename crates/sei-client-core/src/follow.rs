//! Following one Session over any number of connections: nothing twice, nothing left out.
use crate::{
    Error,
    live::{Applied, LiveView, block_of},
    rpc::Told,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashSet;

/// What a follower gets to see, in order.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Seen {
    /// Something that is in the history for good. If its text was shown live, `block` says where,
    /// and this takes its place.
    Event {
        event: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        block: Option<String>,
    },
    /// Live text. It goes at the end of what `block` shows, or takes its place.
    Text {
        block: String,
        text: String,
        replace: bool,
    },
    /// Part of the history was purged here.
    Purged,
    /// All that was there is shown; what follows happens now.
    CaughtUp,
    /// Forget everything shown so far: the history changed, and comes anew.
    Reset,
    /// The Session does nothing more for now.
    Settled { status: String },
}

/// What to do after a connection that followed has ended.
#[derive(Debug)]
pub enum Next {
    /// Tell this and ask again, with [`Follow::params`].
    Again(Option<Seen>),
    /// Tell this. There is nothing more to follow now.
    End(Seen),
    /// Following cannot go on until somebody does something.
    Stop(Error),
}

pub struct Follow {
    target: String,
    cursor: Option<String>,
    /// Events shown after the cursor. A batch that was cut off comes again as a whole.
    since: HashSet<String>,
    view: LiveView,
    gap: bool,
}

impl Follow {
    /// Follow from after `cursor`, which an earlier follower had reached, or from the start.
    pub fn new(target: &str, cursor: Option<String>) -> Self {
        Self {
            target: target.to_owned(),
            cursor,
            since: HashSet::new(),
            view: LiveView::default(),
            gap: false,
        }
    }

    pub const METHOD: &'static str = "session.attach";

    pub fn params(&mut self) -> Value {
        self.gap = false;
        json!({ "target": self.target, "follow": true, "cursor": self.cursor })
    }

    /// Up to where everything was shown. Keep it to go on from there another time.
    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// What an event of the request means. Topics that are not known mean nothing.
    pub fn told(&mut self, told: Told) -> Option<Seen> {
        let Told {
            topic,
            cursor,
            mut data,
        } = told;
        match topic.as_str() {
            "agent.event" => {
                let event = data["event"].take();
                let fresh = self.since.insert(event["id"].as_str()?.to_owned());
                // The cursor names the end of the batch, of which this may be the start.
                if event["stream_seq"] == event["batch_end_stream_seq"] && cursor.is_some() {
                    self.cursor = cursor;
                    self.since.clear();
                }
                if !fresh {
                    return None;
                }
                let block = (event["kind"] == "message.assistant")
                    .then(|| block_of(event["raw_event_id"].as_str()?))
                    .flatten()
                    .filter(|block| self.view.finish(block))
                    .map(str::to_owned);
                Some(Seen::Event { event, block })
            }
            "agent.delta" => self.delta(&data),
            "stream.purged" => Some(Seen::Purged),
            "stream.caught_up" => {
                if let Some(at) = data["cursor"].as_str() {
                    self.cursor = Some(at.to_owned());
                    self.since.clear();
                }
                Some(Seen::CaughtUp)
            }
            _ => None,
        }
    }

    fn delta(&mut self, data: &Value) -> Option<Seen> {
        let (block, text) = (data["block"].as_str()?, data["text"].as_str()?);
        let revision = data["revision"].as_u64()?;
        let applied = if data["snapshot"] == true {
            self.view.snapshot(block, revision, text)
        } else {
            let offset = usize::try_from(data["offset"].as_u64()?).ok()?;
            self.view.delta(block, revision, offset, text)
        };
        let (text, replace) = match applied {
            Applied::Append(text) => (text, false),
            Applied::Replace(text) => (text, true),
            Applied::Ignored => return None,
            Applied::Gap => {
                self.gap = true;
                return None;
            }
        };
        let block = block.to_owned();
        Some(Seen::Text {
            block,
            text,
            replace,
        })
    }

    /// The request ended. `result` is what the Space answered, or why it did not.
    pub fn ended(&mut self, result: Result<Value, Error>) -> Next {
        match result {
            Ok(result) => {
                let status = result["status"].as_str().unwrap_or_default().to_owned();
                match self.gap && status == "running" {
                    true => Next::Again(None),
                    false => Next::End(Seen::Settled { status }),
                }
            }
            Err(Error::Refused(e)) if e.code == sei_types::error::ErrorCode::ResyncRequired => {
                self.cursor = None;
                self.since.clear();
                self.view.reset();
                Next::Again(Some(Seen::Reset))
            }
            Err(e) if e.passes() => Next::Again(None),
            Err(e) => Next::Stop(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_types::error::{ErrorCode, SeiError};

    fn event(id: &str, seq: u64, end: u64) -> Told {
        Told {
            topic: "agent.event".into(),
            cursor: Some(format!("c{end}")),
            data: json!({ "event": { "id": id, "stream_seq": seq, "batch_end_stream_seq": end,
                "kind": "message.assistant", "raw_event_id": format!("{id}#message") } }),
        }
    }

    fn delta(block: &str, offset: u64, text: &str) -> Told {
        Told {
            topic: "agent.delta".into(),
            cursor: None,
            data: json!({ "block": block, "revision": 0, "offset": offset, "text": text }),
        }
    }

    #[test]
    fn a_batch_cut_off_comes_again_whole_and_is_shown_once() {
        let mut follow = Follow::new("s", None);
        assert!(follow.told(event("a", 1, 3)).is_some());
        assert!(follow.told(event("b", 2, 3)).is_some());
        // The rest of the batch would be lost if the follower went on after its end.
        assert_eq!(follow.params()["cursor"], Value::Null);
        assert!(matches!(
            follow.ended(Err(Error::Unreachable("gone".into()))),
            Next::Again(None)
        ));
        assert_eq!(follow.told(event("a", 1, 3)), None);
        assert_eq!(follow.told(event("b", 2, 3)), None);
        assert!(follow.told(event("c", 3, 3)).is_some());
        assert_eq!(follow.params()["cursor"], "c3");
    }

    #[test]
    fn the_history_takes_the_place_of_live_text_and_a_changed_view_starts_over() {
        let mut follow = Follow::new("s", Some("c0".into()));
        assert!(follow.told(delta("a", 0, "Hel")).is_some());
        let Some(Seen::Event { block, .. }) = follow.told(event("a", 1, 1)) else {
            panic!("the event was not shown");
        };
        assert_eq!(block.as_deref(), Some("a"));
        assert_eq!(follow.told(delta("a", 3, "lo")), None);
        assert!(follow.told(event("d", 2, 3)).is_some());
        let stale = SeiError {
            code: ErrorCode::ResyncRequired,
            message: String::new(),
            retryable: false,
            details: None,
        };
        let next = follow.ended(Err(Error::Refused(stale)));
        assert!(matches!(next, Next::Again(Some(Seen::Reset))), "{next:?}");
        assert_eq!(follow.params()["cursor"], Value::Null);
        assert!(follow.told(event("a", 1, 1)).is_some());
        assert!(follow.told(event("d", 2, 3)).is_some(), "all comes anew");
        // Text is missing here, so the end of the request is not the end yet.
        assert_eq!(follow.told(delta("b", 9, "x")), None);
        let running = || Ok(json!({ "status": "running" }));
        assert!(matches!(follow.ended(running()), Next::Again(None)));
        follow.params();
        assert!(matches!(follow.ended(running()), Next::End(_)));
    }
}
