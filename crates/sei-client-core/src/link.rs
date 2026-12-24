//! One connection to a Space, for whoever carries its messages. The carrier sends what
//! [`Link::outgoing`] gives, in that order, and hands over each message that arrives.
use crate::{
    Error,
    hail::{Greeting, Hail, READY, Standing},
    known::Known,
    offer::Offer,
    rpc::{self, Heard, Told},
};
use sei_crypto::{Channel, Secure};
use sei_types::{envelope::Envelope, schema::DeviceKind};
use serde_json::Value;
use std::collections::{BTreeSet, VecDeque};

/// What a message that arrived led to.
pub enum Happened {
    /// The Space let this device in. The connection has done its work.
    Paired,
    /// Requests can be made now. This is the answer to `session.hello`.
    Open(Value),
    /// A connection for HTTP is there.
    Ready,
    /// More of what the Space says in HTTP.
    Http(Vec<u8>),
    Told(u64, Told),
    Done(u64, Result<Value, Error>),
}

enum State {
    Hailing(Hail),
    Pairing(Secure),
    Greeting(Secure),
    Open(Secure),
    Http(Secure),
    Over,
}

/// What a connection is for.
enum Use {
    Pair,
    /// Requests of this kind of client.
    Ask(String),
    Http,
}

pub struct Link {
    state: State,
    for_: Use,
    asked: u64,
    waiting: BTreeSet<u64>,
    outgoing: VecDeque<Vec<u8>>,
}

/// The number of the request that greets.
const HELLO: u64 = 0;
/// How much HTTP is sealed at a time. The other side gets nothing of a piece before all of it.
const PIECE: usize = 60 << 10;

impl Link {
    /// Connect to a Space this device is paired with. `kind` says what sort of client it is.
    pub fn open(known: &Known, kind: &str) -> Result<Self, Error> {
        Self::start(known, Use::Ask(kind.to_owned()), &Greeting::default())
    }

    /// The same, to say HTTP/1.1 over it as over any other byte stream.
    pub fn http(known: &Known) -> Result<Self, Error> {
        Self::start(known, Use::Http, &Greeting::default())
    }

    /// Answer an invitation.
    pub fn pair(
        known: &Known,
        offer: &Offer,
        label: &str,
        kind: DeviceKind,
    ) -> Result<Self, Error> {
        Self::start(known, Use::Pair, &offer.greeting(label, kind))
    }

    fn start(known: &Known, for_: Use, greeting: &Greeting) -> Result<Self, Error> {
        let (me, host) = known.keys().map_err(|e| Error::Broken(e.to_string()))?;
        let hail = Hail::new(&me, &host, greeting)?;
        Ok(Self {
            outgoing: [hail.first.clone()].into(),
            state: State::Hailing(hail),
            for_,
            asked: HELLO,
            waiting: BTreeSet::new(),
        })
    }

    /// The next message to send, until there is none.
    pub fn outgoing(&mut self) -> Option<Vec<u8>> {
        self.outgoing.pop_front()
    }

    /// Say the first message again, if nothing answered yet: a relay may have lost it.
    pub fn repeat(&mut self) {
        if let State::Hailing(hail) = &self.state {
            self.outgoing.push_back(hail.first.clone());
        }
    }

    /// Ask something of an open connection. Returns the request's number.
    pub fn ask(&mut self, method: &str, params: Value, key: Option<String>) -> Result<u64, Error> {
        let State::Open(secure) = &mut self.state else {
            return Err(Error::Unreachable("the connection is not open".into()));
        };
        self.asked += 1;
        let request = rpc::request(self.asked.to_string(), method, params, key);
        self.outgoing.extend(seal(secure, &request)?);
        self.waiting.insert(self.asked);
        Ok(self.asked)
    }

    /// Say more in HTTP.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let State::Http(secure) = &mut self.state else {
            return Err(Error::Unreachable("the connection is not open".into()));
        };
        for piece in bytes.chunks(PIECE) {
            self.outgoing.extend(secure.seal(Channel::Http, piece)?);
        }
        Ok(())
    }

    /// Take a message. After an error nothing more comes of this connection, and every request
    /// that waits has no answer: whether it was carried out is not known.
    pub fn take(&mut self, message: &[u8]) -> Result<Option<Happened>, Error> {
        let state = std::mem::replace(&mut self.state, State::Over);
        let (state, happened) = match state {
            State::Hailing(hail) => {
                let (mut secure, standing) = hail.answered(message)?;
                self.outgoing.extend(secure.seal(Channel::Rpc, READY)?);
                match (standing, &self.for_) {
                    (Standing::Pairing, _) => (State::Pairing(secure), None),
                    // An invitation used by this very device: its first answer was lost.
                    (_, Use::Pair) => (State::Over, Some(Happened::Paired)),
                    (_, Use::Http) => (State::Http(secure), Some(Happened::Ready)),
                    (_, Use::Ask(kind)) => {
                        let hello = rpc::hello(kind, env!("CARGO_PKG_VERSION"));
                        let hello = rpc::request(HELLO.to_string(), "session.hello", hello, None);
                        self.outgoing.extend(seal(&mut secure, &hello)?);
                        (State::Greeting(secure), None)
                    }
                }
            }
            State::Pairing(mut secure) => match secure.open(message)? {
                None => (State::Pairing(secure), None),
                Some((_, body)) => {
                    let answer: Value = read(&body)?;
                    if let Ok(refused) = serde_json::from_value(answer["error"].clone()) {
                        return Err(Error::Refused(refused));
                    }
                    (State::Over, Some(Happened::Paired))
                }
            },
            State::Greeting(mut secure) => match secure.open(message)? {
                None => (State::Greeting(secure), None),
                Some((_, body)) => match rpc::heard(&HELLO.to_string(), read(&body)?)? {
                    Heard::Done(ready) => {
                        rpc::fits(&ready)?;
                        (State::Open(secure), Some(Happened::Open(ready)))
                    }
                    _ => (State::Greeting(secure), None),
                },
            },
            State::Open(mut secure) => {
                let opened = secure.open(message)?;
                let happened = match opened {
                    Some((Channel::Rpc, body)) => self.heard(read(&body)?)?,
                    _ => None,
                };
                (State::Open(secure), happened)
            }
            State::Http(mut secure) => {
                let happened = match secure.open(message)? {
                    Some((Channel::Http, body)) => Some(Happened::Http(body)),
                    // It says why the connection ends.
                    Some((Channel::Rpc, body)) => self.heard(read(&body)?)?,
                    _ => None,
                };
                (State::Http(secure), happened)
            }
            State::Over => return Err(Error::Unreachable("the connection is over".into())),
        };
        self.state = state;
        Ok(happened)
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

fn seal(secure: &mut Secure, frame: &Envelope) -> Result<Vec<Vec<u8>>, Error> {
    let body = serde_json::to_vec(frame).map_err(|e| Error::Broken(e.to_string()))?;
    Ok(secure.seal(Channel::Rpc, &body)?)
}

fn read<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(body)
        .map_err(|_| Error::Broken("the Space said something that makes no sense here".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offer::Paths;
    use data_encoding::BASE64;
    use sei_crypto::{Identity, Responder};
    use sei_types::error::ErrorCode;
    use serde_json::json;

    /// A Space that lets the device in as `standing`.
    fn answered(link: &mut Link, host: &Identity, standing: Standing) -> (Secure, Vec<u8>) {
        let first = link.outgoing().unwrap();
        // A relay lost it, so it goes out again, as it was.
        link.repeat();
        assert_eq!(link.outgoing().as_ref(), Some(&first));
        let said = Responder::read(host, &first).unwrap();
        (said.answer(json!(standing).to_string().as_bytes())).unwrap()
    }

    fn known(host: &Identity) -> (Known, Offer) {
        let offer = Offer {
            key: BASE64.encode(&host.public()),
            offer: "o".into(),
            token: "t".into(),
            paths: Paths::default(),
        };
        (Known::new("web", &offer).unwrap(), offer)
    }

    fn heard(space: &mut Secure, link: &mut Link) -> Value {
        let (_, body) = space.open(&link.outgoing().unwrap()).unwrap().unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn say(space: &mut Secure, link: &mut Link, frame: &Value) -> Result<Option<Happened>, Error> {
        let mut sealed = space
            .seal(Channel::Rpc, frame.to_string().as_bytes())
            .unwrap();
        link.take(&sealed.remove(0))
    }

    #[test]
    fn a_connection_opens_only_to_the_space_it_was_paired_with_if_both_understand_each_other() {
        let host = Identity::generate().unwrap();
        let (known, _) = known(&host);
        let ready = |version: u64| {
            json!({ "t": "res", "id": "0", "ok": true,
                "result": { "protocol_version": version, "daemon_version": "9" } })
        };
        let mut link = Link::open(&known, "web").unwrap();
        assert!(link.ask("m", json!({}), None).is_err(), "it is not open");
        let (mut space, answer) = answered(&mut link, &host, Standing::Paired);
        assert!(link.take(&answer).unwrap().is_none());
        assert_eq!(heard(&mut space, &mut link), json!({ "ready": true }));
        assert_eq!(heard(&mut space, &mut link)["method"], "session.hello");
        let opened = say(&mut space, &mut link, &ready(1)).unwrap();
        assert!(matches!(opened, Some(Happened::Open(_))));

        // Two requests at once, answered in the other order.
        let (a, b) = (
            link.ask("a", json!({}), Some("key".into())).unwrap(),
            link.ask("b", json!({}), None).unwrap(),
        );
        assert_eq!(heard(&mut space, &mut link)["idempotency_key"], "key");
        let no = json!({ "t": "res", "id": b.to_string(), "ok": false,
            "error": { "code": "CARD_CLOSED", "message": "no", "retryable": false } });
        let Some(Happened::Done(id, Err(e))) = say(&mut space, &mut link, &no).unwrap() else {
            panic!("it was not refused");
        };
        assert!(id == b && !e.passes());
        let yes = json!({ "t": "res", "id": a.to_string(), "ok": true, "result": 7 });
        let done = say(&mut space, &mut link, &yes).unwrap();
        assert!(matches!(done, Some(Happened::Done(id, Ok(Value::Number(_)))) if id == a));
        // It leaves: that is about no request, and the end of this connection.
        let bye = json!({ "t": "res", "id": "", "ok": false,
            "error": { "code": "DAEMON_SHUTTING_DOWN", "message": "bye", "retryable": true } });
        assert!(say(&mut space, &mut link, &bye).err().unwrap().passes());
        assert!(link.take(b"more").is_err());

        let mut link = Link::open(&known, "web").unwrap();
        let (mut space, answer) = answered(&mut link, &host, Standing::Paired);
        link.take(&answer).unwrap();
        for _ in 0..2 {
            heard(&mut space, &mut link);
        }
        let newer = say(&mut space, &mut link, &ready(9)).err().unwrap();
        assert!(newer.to_string().contains("Upgrade this client"), "{newer}");

        let mut link = Link::open(&known, "web").unwrap();
        let (_, answer) = answered(&mut link, &host, Standing::Revoked);
        let revoked = link.take(&answer).err().unwrap();
        assert!(matches!(&revoked, Error::Refused(e) if e.code == ErrorCode::DeviceRevoked));
        assert!(!revoked.passes());

        let mut link = Link::open(&known, "web").unwrap();
        let stranger = link.take(&answer).err().unwrap();
        assert!(matches!(&stranger, Error::Refused(e) if e.code == ErrorCode::FingerprintMismatch));
        assert!(link.outgoing().is_some() && link.outgoing().is_none());
    }

    #[test]
    fn an_invitation_that_the_space_refuses_pairs_nothing() {
        let host = Identity::generate().unwrap();
        let (known, offer) = known(&host);
        for (answer, paired) in [
            (json!({ "ok": true }), true),
            (
                json!({ "error": { "code": "UNAUTHORIZED", "message": "no", "retryable": false } }),
                false,
            ),
        ] {
            let mut link = Link::pair(&known, &offer, "page", DeviceKind::Web).unwrap();
            let (mut space, hail) = answered(&mut link, &host, Standing::Pairing);
            assert!(link.take(&hail).unwrap().is_none());
            assert_eq!(heard(&mut space, &mut link), json!({ "ready": true }));
            let said = say(&mut space, &mut link, &answer);
            assert_eq!(matches!(said, Ok(Some(Happened::Paired))), paired);
        }
    }
}
