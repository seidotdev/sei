//! The same for a web page, which gets and gives JSON as text.
use crate::{
    Error,
    follow::{Follow, Next},
    known::Known,
    link::{self, Happened},
    notice::{self, Notice},
};
use sei_types::error::ErrorCode;
use serde_json::{Value, json};
use wasm_bindgen::prelude::*;

/// An error as a page gets it: `passes` says whether to try again without asking anybody.
fn told(e: &Error) -> Value {
    let (code, message, details) = match e {
        Error::Refused(e) => (json!(e.code), e.message.clone(), e.details.clone()),
        Error::Unreachable(why) | Error::Broken(why) => {
            (json!("HOST_UNREACHABLE"), why.clone(), None)
        }
    };
    json!({ "code": code, "message": message, "details": details, "passes": e.passes() })
}

pub(crate) fn thrown(e: Error) -> String {
    told(&e).to_string()
}

/// What the page itself gave makes no sense.
pub(crate) fn wrong(e: impl std::fmt::Display) -> String {
    thrown(Error::refused(ErrorCode::InvalidParams, &e.to_string()))
}

/// What to keep after the Space answered `ready` to a page that knew `known`, and that has `kept` by
/// now.
#[wasm_bindgen]
pub fn learned(known: &str, ready: &str, kept: &str) -> Result<String, String> {
    let known: Known = serde_json::from_str(known).map_err(wrong)?;
    let ready: Value = serde_json::from_str(ready).map_err(wrong)?;
    let kept: Known = serde_json::from_str(kept).map_err(wrong)?;
    let (now, _) = known.learned(&ready).map_err(wrong)?;
    let known = now.or_newer(&known, &kept);
    serde_json::to_string(&known).map_err(wrong)
}

/// The Space where the link from `sei space link` says it is now.
#[wasm_bindgen]
pub fn moved(known: &str, link: &str) -> Result<String, String> {
    let known: Known = serde_json::from_str(known).map_err(wrong)?;
    let notice: Notice = notice::decode(notice::LINK, link).map_err(wrong)?;
    let known = known.follow(&notice).map_err(wrong)?;
    serde_json::to_string(&known).map_err(wrong)
}

/// Milliseconds to wait after the connection was lost `lost` times in a row.
#[wasm_bindgen]
pub fn backoff(lost: u32) -> u32 {
    crate::backoff(lost).as_millis() as u32
}

/// Requests over one stream.
#[wasm_bindgen]
pub struct Link(link::Link);

#[wasm_bindgen]
impl Link {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Result<Link, String> {
        link::Link::open("web").map(Self).map_err(thrown)
    }

    /// The bytes to send now. There may be none.
    pub fn outgoing(&mut self) -> Vec<u8> {
        self.0.outgoing()
    }

    /// Returns the request's number.
    pub fn ask(&mut self, method: &str, params: &str, key: Option<String>) -> Result<f64, String> {
        let params = serde_json::from_str(params).map_err(wrong)?;
        let id = self.0.ask(method, params, key).map_err(thrown)?;
        Ok(id as f64)
    }

    /// Take over bytes that arrived.
    pub fn hear(&mut self, bytes: &[u8]) {
        self.0.hear(bytes);
    }

    /// What they led to, as JSON, until there is nothing more.
    pub fn happened(&mut self) -> Result<Option<String>, String> {
        loop {
            let told = match self.0.happened().map_err(thrown)? {
                None => return Ok(None),
                Some(Happened::Told(..)) => continue,
                Some(Happened::Open(ready)) => json!({ "is": "open", "ready": ready }),
                Some(Happened::Done(id, Ok(result))) => {
                    json!({ "is": "done", "id": id, "result": result })
                }
                Some(Happened::Done(id, Err(e))) => {
                    json!({ "is": "failed", "id": id, "error": told(&e) })
                }
            };
            return Ok(Some(told.to_string()));
        }
    }
}

/// Follows a Session, over one stream after another.
#[wasm_bindgen]
pub struct Follower {
    follow: Follow,
    link: Option<link::Link>,
}

#[wasm_bindgen]
impl Follower {
    #[wasm_bindgen(constructor)]
    pub fn new(session: &str, cursor: Option<String>) -> Self {
        Self {
            follow: Follow::new(session, cursor),
            link: None,
        }
    }

    /// Before each stream.
    pub fn connect(&mut self) -> Result<(), String> {
        self.link = Some(link::Link::open("web").map_err(thrown)?);
        Ok(())
    }

    pub fn outgoing(&mut self) -> Vec<u8> {
        (self.link.as_mut()).map_or_else(Vec::new, link::Link::outgoing)
    }

    pub fn hear(&mut self, bytes: &[u8]) {
        if let Some(link) = &mut self.link {
            link.hear(bytes);
        }
    }

    /// What arrived led to this, as JSON, until there is nothing more.
    pub fn happened(&mut self) -> Option<String> {
        loop {
            let link = self.link.as_mut()?;
            let told = match link.happened() {
                Ok(None) => return None,
                Ok(Some(Happened::Told(_, told))) => {
                    let Some(seen) = self.follow.told(told) else {
                        continue;
                    };
                    json!({ "is": "seen", "seen": seen, "cursor": self.follow.cursor() })
                }
                Ok(Some(Happened::Done(_, result))) => return Some(self.ended(result)),
                Err(e) => return Some(self.ended(Err(e))),
                Ok(Some(Happened::Open(ready))) => {
                    let asked = link.ask(Follow::METHOD, self.follow.params(), None);
                    if let Err(e) = asked {
                        return Some(self.ended(Err(e)));
                    }
                    json!({ "is": "open", "ready": ready })
                }
            };
            return Some(told.to_string());
        }
    }

    /// The connection is gone.
    pub fn lost(&mut self) -> String {
        self.ended(Err(Error::Unreachable("the connection was lost".into())))
    }

    fn ended(&mut self, result: Result<Value, Error>) -> String {
        self.link = None;
        match self.follow.ended(result) {
            Next::Again(seen) => json!({ "is": "again", "seen": seen }),
            Next::End(seen) => {
                json!({ "is": "end", "seen": seen, "cursor": self.follow.cursor() })
            }
            Next::Stop(e) => json!({ "is": "stop", "error": told(&e) }),
        }
        .to_string()
    }
}
