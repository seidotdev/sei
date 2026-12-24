//! The same for a web page: it brings the WebSocket, and gets and gives JSON as text.
use crate::{
    Error,
    follow::{Follow, Next},
    known::Known,
    link::{self, Happened},
    offer::Offer,
};
use sei_types::{error::ErrorCode, schema::DeviceKind};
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

fn thrown(e: Error) -> String {
    told(&e).to_string()
}

/// What the page itself gave makes no sense.
fn wrong(e: impl std::fmt::Display) -> String {
    thrown(Error::refused(ErrorCode::InvalidParams, &e.to_string()))
}

/// A Space this browser is paired with, as text to keep. It holds a private key.
#[wasm_bindgen]
pub fn invited(link: &str) -> Result<String, String> {
    let offer = Offer::parse(link).map_err(wrong)?;
    let known = Known::new("web", &offer).map_err(wrong)?;
    serde_json::to_string(&known).map_err(wrong)
}

/// What to keep after the Space answered `ready`, and whether it is somewhere else now.
#[wasm_bindgen]
pub fn learned(known: &str, ready: &str) -> Result<String, String> {
    let known: Known = serde_json::from_str(known).map_err(wrong)?;
    let ready: Value = serde_json::from_str(ready).map_err(wrong)?;
    let (known, moved) = known.learned(&ready).map_err(wrong)?;
    let known = serde_json::to_string(&known).map_err(wrong)?;
    Ok(json!({ "known": known, "moved": moved }).to_string())
}

/// The WebSockets to try, as a JSON list. The better ones come first.
#[wasm_bindgen]
pub fn addresses(known: &str) -> Result<String, String> {
    let known: Known = serde_json::from_str(known).map_err(wrong)?;
    let addresses: Vec<_> = known.paths.addresses().map(|(url, _)| url).collect();
    Ok(json!(addresses).to_string())
}

/// Milliseconds to wait after the connection was lost `lost` times in a row.
#[wasm_bindgen]
pub fn backoff(lost: u32) -> u32 {
    crate::backoff(lost).as_millis() as u32
}

fn connect(known: &str) -> Result<link::Link, String> {
    let known: Known = serde_json::from_str(known).map_err(wrong)?;
    link::Link::open(&known, "web").map_err(thrown)
}

/// One connection, for pairing or for requests.
#[wasm_bindgen]
pub struct Link {
    link: link::Link,
    /// What came in HTTP.
    bytes: Vec<u8>,
}

impl From<link::Link> for Link {
    fn from(link: link::Link) -> Self {
        let bytes = Vec::new();
        Self { link, bytes }
    }
}

#[wasm_bindgen]
impl Link {
    #[wasm_bindgen(constructor)]
    pub fn new(known: &str) -> Result<Link, String> {
        connect(known).map(Self::from)
    }

    /// One to say HTTP/1.1 over.
    pub fn http(known: &str) -> Result<Link, String> {
        let known: Known = serde_json::from_str(known).map_err(wrong)?;
        link::Link::http(&known).map(Self::from).map_err(thrown)
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.link.send(bytes).map_err(thrown)
    }

    /// What came since the last call.
    pub fn bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }

    pub fn pair(known: &str, invitation: &str, label: &str) -> Result<Link, String> {
        let known: Known = serde_json::from_str(known).map_err(wrong)?;
        let offer = Offer::parse(invitation).map_err(wrong)?;
        let made = link::Link::pair(&known, &offer, label, DeviceKind::Web);
        made.map(Self::from).map_err(thrown)
    }

    pub fn repeat(&mut self) {
        self.link.repeat();
    }

    /// The next message to send, until there is none.
    pub fn outgoing(&mut self) -> Option<Vec<u8>> {
        self.link.outgoing()
    }

    /// Returns the request's number.
    pub fn ask(&mut self, method: &str, params: &str, key: Option<String>) -> Result<f64, String> {
        let params = serde_json::from_str(params).map_err(wrong)?;
        let id = self.link.ask(method, params, key).map_err(thrown)?;
        Ok(id as f64)
    }

    /// What a message that arrived led to, as JSON, if to anything.
    pub fn take(&mut self, message: &[u8]) -> Result<Option<String>, String> {
        let told = match self.link.take(message).map_err(thrown)? {
            None | Some(Happened::Told(..)) => return Ok(None),
            Some(Happened::Paired) => json!({ "is": "paired" }),
            Some(Happened::Ready) => json!({ "is": "ready" }),
            Some(Happened::Http(bytes)) => {
                self.bytes.extend(bytes);
                json!({ "is": "bytes" })
            }
            Some(Happened::Open(ready)) => json!({ "is": "open", "ready": ready }),
            Some(Happened::Done(id, Ok(result))) => {
                json!({ "is": "done", "id": id, "result": result })
            }
            Some(Happened::Done(id, Err(e))) => {
                json!({ "is": "failed", "id": id, "error": told(&e) })
            }
        };
        Ok(Some(told.to_string()))
    }
}

/// Follows a Session, over one connection after another.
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

    /// Before each connection.
    pub fn connect(&mut self, known: &str) -> Result<(), String> {
        self.link = Some(connect(known)?);
        Ok(())
    }

    pub fn repeat(&mut self) {
        if let Some(link) = &mut self.link {
            link.repeat();
        }
    }

    pub fn outgoing(&mut self) -> Option<Vec<u8>> {
        self.link.as_mut()?.outgoing()
    }

    /// What a message that arrived led to, as JSON, if to anything.
    pub fn take(&mut self, message: &[u8]) -> Option<String> {
        let link = self.link.as_mut()?;
        let told = match link.take(message) {
            Ok(None | Some(Happened::Paired | Happened::Ready | Happened::Http(_))) => return None,
            Ok(Some(Happened::Told(_, told))) => {
                let seen = self.follow.told(told)?;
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
        Some(told.to_string())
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
