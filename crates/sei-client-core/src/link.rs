//! Requests over one stream of bytes to a Space, for whoever carries those bytes: what
//! [`Link::outgoing`] gives goes out in that order, and what arrives goes to [`Link::hear`].
use crate::{
    Error,
    rpc::{self, Heard, Told},
};
use sei_types::envelope::Envelope;
use serde_json::Value;
use std::collections::BTreeSet;

/// What something that arrived led to.
pub enum Happened {
    /// Requests can be made now. This is the answer to `session.hello`.
    Open(Value),
    Told(u64, Told),
    Done(u64, Result<Value, Error>),
}

pub struct Link {
    open: bool,
    asked: u64,
    waiting: BTreeSet<u64>,
    outgoing: Vec<u8>,
    /// What arrived and was not looked at yet.
    heard: Vec<u8>,
}

/// The number of the request that greets.
const HELLO: u64 = 0;
/// The longest frame that a Space sends or takes.
const MAX_FRAME: usize = 4 << 20;

impl Link {
    /// Greet the Space. `kind` says what sort of client this is.
    pub fn open(kind: &str) -> Result<Self, Error> {
        let mut link = Self {
            open: false,
            asked: HELLO,
            waiting: BTreeSet::new(),
            outgoing: Vec::new(),
            heard: Vec::new(),
        };
        let hello = rpc::hello(kind, env!("CARGO_PKG_VERSION"));
        link.say(&rpc::request(
            HELLO.to_string(),
            "session.hello",
            hello,
            None,
        ))?;
        Ok(link)
    }

    /// The bytes to send now. There may be none.
    pub fn outgoing(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outgoing)
    }

    /// Ask something of an open connection. Returns the request's number.
    pub fn ask(&mut self, method: &str, params: Value, key: Option<String>) -> Result<u64, Error> {
        if !self.open {
            return Err(Error::Unreachable("the connection is not open".into()));
        }
        let id = self.asked + 1;
        self.say(&rpc::request(id.to_string(), method, params, key))?;
        self.asked = id;
        self.waiting.insert(id);
        Ok(id)
    }

    fn say(&mut self, frame: &Envelope) -> Result<(), Error> {
        let body = serde_json::to_vec(frame).map_err(|e| Error::Broken(e.to_string()))?;
        self.outgoing.extend(framed(&body)?);
        Ok(())
    }

    /// Take over bytes that arrived. [`Link::happened`] says what they led to.
    pub fn hear(&mut self, bytes: &[u8]) {
        self.heard.extend_from_slice(bytes);
    }

    /// What arrived led to this, and possibly to more. After an error nothing more comes of this
    /// connection, and every request that waits has no answer: whether it was carried out is not
    /// known.
    pub fn happened(&mut self) -> Result<Option<Happened>, Error> {
        while let Some(body) = unframed(&mut self.heard)? {
            // Pieces of files and terminals are no JSON. This client never asks for them.
            if body.first() != Some(&b'{') {
                continue;
            }
            let happened = match self.open {
                true => self.heard(read(&body)?)?,
                false => match rpc::heard(&HELLO.to_string(), read(&body)?)? {
                    Heard::Done(ready) => {
                        rpc::fits(&ready)?;
                        self.open = true;
                        Some(Happened::Open(ready))
                    }
                    _ => None,
                },
            };
            if happened.is_some() {
                return Ok(happened);
            }
        }
        Ok(None)
    }

    fn heard(&mut self, frame: Envelope) -> Result<Option<Happened>, Error> {
        let about = match &frame {
            Envelope::Response { id, .. } | Envelope::Event { sub_id: id, .. } => id,
            _ => return Ok(None),
        };
        // Without a number it is about the connection, and an error.
        let Some(id) = about.parse().ok().filter(|id| self.waiting.contains(id)) else {
            return rpc::heard("", frame).map(|_| None);
        };
        let done = match rpc::heard(&about.clone(), frame) {
            Ok(Heard::Told(told)) => return Ok(Some(Happened::Told(id, told))),
            Ok(Heard::Nothing) => return Ok(None),
            Ok(Heard::Done(result)) => Ok(result),
            Err(e) => Err(e),
        };
        self.waiting.remove(&id);
        Ok(Some(Happened::Done(id, done)))
    }
}

/// `body` with its length before it.
pub(crate) fn framed(body: &[u8]) -> Result<Vec<u8>, Error> {
    if body.len() > MAX_FRAME {
        let why = "that is more than fits in one request, which is 4 MiB";
        return Err(Error::refused(
            sei_types::error::ErrorCode::InvalidParams,
            why,
        ));
    }
    Ok([&(body.len() as u32).to_be_bytes(), body].concat())
}

/// Take the first frame out of what was `heard`, if all of it is there.
pub(crate) fn unframed(heard: &mut Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
    let Some((length, rest)) = heard.split_first_chunk() else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(*length) as usize;
    if length > MAX_FRAME {
        return Err(senseless());
    }
    let Some(body) = rest.get(..length).map(<[u8]>::to_vec) else {
        return Ok(None);
    };
    heard.drain(..4 + length);
    Ok(Some(body))
}

pub(crate) fn read<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(body).map_err(|_| senseless())
}

fn senseless() -> Error {
    Error::Broken("the Space said something that makes no sense here".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// What the client says, which must be whole frames.
    fn said(link: &mut Link) -> Vec<Value> {
        let mut bytes = link.outgoing();
        let mut all = Vec::new();
        while let Some(body) = unframed(&mut bytes).unwrap() {
            all.push(serde_json::from_slice(&body).unwrap());
        }
        assert!(bytes.is_empty());
        all
    }

    fn frame(value: &Value) -> Vec<u8> {
        framed(value.to_string().as_bytes()).unwrap()
    }

    fn ready(version: u64) -> Vec<u8> {
        frame(&json!({ "t": "res", "id": "0", "ok": true,
            "result": { "protocol_version": version, "daemon_version": "9" } }))
    }

    #[test]
    fn requests_and_answers_come_out_whole_however_their_bytes_arrive() {
        let mut link = Link::open("web").unwrap();
        assert!(link.ask("m", json!({}), None).is_err(), "it is not open");
        assert_eq!(said(&mut link)[0]["method"], "session.hello");
        let ready = ready(crate::rpc::PROTOCOL_VERSION);
        for byte in &ready[..ready.len() - 1] {
            link.hear(&[*byte]);
            assert!(link.happened().unwrap().is_none());
        }
        link.hear(&ready[ready.len() - 1..]);
        assert!(matches!(link.happened(), Ok(Some(Happened::Open(_)))));

        // Two requests at once, answered in the other order, and in one piece.
        let a = link.ask("a", json!({}), Some("key".into())).unwrap();
        let b = link.ask("b", json!({}), None).unwrap();
        let asked = said(&mut link);
        assert_eq!(asked[0]["idempotency_key"], "key");
        assert_eq!(asked[1]["method"], "b");
        let no = json!({ "t": "res", "id": b.to_string(), "ok": false,
            "error": { "code": "CARD_CLOSED", "message": "no", "retryable": false } });
        let yes = json!({ "t": "res", "id": a.to_string(), "ok": true, "result": 7 });
        link.hear(&[frame(&no), framed(b"\x03 a file").unwrap(), frame(&yes)].concat());
        let Ok(Some(Happened::Done(id, Err(e)))) = link.happened() else {
            panic!("it was not refused");
        };
        assert!(id == b && !e.passes());
        let done = link.happened();
        assert!(matches!(done, Ok(Some(Happened::Done(id, Ok(Value::Number(_))))) if id == a));
        assert!(link.happened().unwrap().is_none());
        // It leaves: that is about no request, and the end of this connection.
        let bye = json!({ "t": "res", "id": "", "ok": false,
            "error": { "code": "DAEMON_SHUTTING_DOWN", "message": "bye", "retryable": true } });
        link.hear(&frame(&bye));
        assert!(link.happened().err().unwrap().passes());
    }

    #[test]
    fn a_space_that_this_client_cannot_understand_is_not_used() {
        let mut link = Link::open("web").unwrap();
        link.hear(&ready(9));
        let newer = link.happened().err().unwrap();
        assert!(newer.to_string().contains("Upgrade this client"), "{newer}");
        // No room is made for a frame that nobody sends.
        let mut link = Link::open("web").unwrap();
        link.hear(&u32::MAX.to_be_bytes());
        assert!(matches!(link.happened(), Err(Error::Broken(_))));
    }
}
