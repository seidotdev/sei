//! The key that signs what Sei tells its makers, and how another one goes on for it when a Space moves
//! or is recovered. It is used for nothing else, and no copy of a Space has it.
use crate::daemon::error;
use data_encoding::HEXLOWER;
use sei_crypto::Signer;
use sei_link::identity::{read_private, write_private};
use sei_store::sqlite::telemetry::{Telemetry, TelemetryState};
use sei_types::error::{ErrorCode, SeiError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io, path::Path};

/// The private half of the key that a directory waiting for a Space has asked with.
const NEXT: &str = "telemetry-next.json";
const GOES_ON: &str = "sei-telemetry-goes-on-v1";

/// What goes along with a Space that moves, inside of its encrypted package.
#[derive(Serialize, Deserialize)]
pub(crate) struct Passed {
    space: String,
    secret: String,
    asked: bool,
    after: Vec<Value>,
}

fn failed(e: impl std::fmt::Display) -> SeiError {
    let why = format!("the key for telemetry: {e}");
    error(ErrorCode::Internal, &why)
}

pub(crate) fn new_key() -> Result<String, SeiError> {
    let key = Signer::generate().map_err(failed)?;
    Ok(HEXLOWER.encode(&*key.private()))
}

pub(crate) fn signer(key: &str) -> Option<Signer> {
    let key = HEXLOWER.decode(key.as_bytes()).ok()?;
    Some(Signer::from_private(&<[u8; 32]>::try_from(key).ok()?))
}

pub(crate) fn public(key: &str) -> Option<String> {
    signer(key).map(|key| HEXLOWER.encode(&key.public()))
}

/// `text`, signed for one `purpose`. It is sent as text, so that it stays what was signed.
pub(crate) fn sign(key: &Signer, purpose: &str, text: String) -> Value {
    let signature = HEXLOWER.encode(&key.sign(purpose, text.as_bytes()));
    json!({ "key": HEXLOWER.encode(&key.public()), "body": text, "signature": signature })
}

/// The service reads no longer proof than of so many moves. After those it is another Space there.
const MOVES: usize = 32;

/// All that says how the key `to` goes on for the one that the Space has now.
fn goes_on(state: &TelemetryState, to: &str) -> Option<Vec<Value>> {
    if state.after.len() >= MOVES {
        return None;
    }
    let key = signer(&state.key)?;
    let says = json!({ "space": state.space, "to": to }).to_string();
    let mut after = state.after.clone();
    after.push(sign(&key, GOES_ON, says));
    Some(after)
}

/// Before a Space arrives here: the public key that will go on for it.
pub(crate) fn await_space(home: &Path) -> Result<String, SeiError> {
    let key = new_key()?;
    write_private(&home.join(NEXT), &key, true).map_err(failed)?;
    public(&key).ok_or_else(|| failed("it is not one"))
}

pub(crate) fn await_no_more(home: &Path) -> Result<(), SeiError> {
    match std::fs::remove_file(home.join(NEXT)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(()),
    }
}

/// What the Space takes along to the key `to`. One that cannot be passed on is no reason to stop here:
/// it is told of anew where it arrives, under another number.
pub(crate) fn pass(home: &Path, to: Option<&str>) -> Option<Passed> {
    let state = Telemetry::open(home).ok()??.state().ok()?;
    let after = goes_on(&state, to?)?;
    Some(Passed {
        space: state.space,
        secret: state.secret,
        asked: state.asked,
        after,
    })
}

/// The Space has arrived with this. What happened before is none of this key's. The Space is here
/// already, whatever comes of it.
pub(crate) fn take(home: &Path, passed: Option<Passed>) {
    if let Err(e) = try_take(home, passed) {
        crate::log!("sei: {}", e.message);
    }
}

fn try_take(home: &Path, passed: Option<Passed>) -> Result<(), SeiError> {
    let key: Option<String> = read_private(&home.join(NEXT)).ok();
    if let (Some(passed), Some(key)) = (passed, key) {
        let (now_ms, version) = (jiff::Timestamp::now(), env!("CARGO_PKG_VERSION"));
        let now_ms = now_ms.as_millisecond();
        let begun = Telemetry::begin(home, Some(key), passed.asked, now_ms, version);
        begun
            .and_then(|mut file| {
                file.change(|state| {
                    state.space = passed.space;
                    state.secret = passed.secret;
                    state.after = passed.after;
                })
            })
            .map_err(failed)?;
    }
    await_no_more(home)
}

/// The keys of the Space may be known to somebody, so another one goes on for this one too.
pub(crate) fn recovered(home: &Path) -> Result<(), SeiError> {
    let Some(mut file) = Telemetry::open(home).map_err(failed)? else {
        return Ok(());
    };
    let state = file.state().map_err(failed)?;
    let key = new_key()?;
    let to = public(&key).ok_or_else(|| failed("it is not one"))?;
    let Some(after) = goes_on(&state, &to).or((!state.on).then(Vec::new)) else {
        drop(file);
        let now_ms = jiff::Timestamp::now().as_millisecond();
        let version = env!("CARGO_PKG_VERSION");
        return Telemetry::begin(home, Some(key), state.asked, now_ms, version)
            .and_then(|mut file| file.change(|state| state.recovered = true))
            .map(drop)
            .map_err(failed);
    };
    file.change(|state| {
        state.recovered = true;
        if state.on {
            state.after = after;
            state.key = key;
            state.registered = false;
            state.batch = 0;
        }
    })
    .map(drop)
    .map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_more_moves_than_the_service_follows_it_is_another_space_there() {
        let home = tempfile::tempdir().unwrap();
        let state = || {
            Telemetry::open(home.path())
                .unwrap()
                .unwrap()
                .state()
                .unwrap()
        };
        Telemetry::begin(home.path(), Some(new_key().unwrap()), true, 0, "0.2.0").unwrap();
        let first = state();
        for n in 1..=MOVES {
            recovered(home.path()).unwrap();
            assert_eq!(
                (state().after.len(), state().space),
                (n, first.space.clone())
            );
        }
        assert!(pass(home.path(), Some("another")).is_none());
        let last = state();
        recovered(home.path()).unwrap();
        let is = state();
        assert!(is.on && is.asked && is.recovered && !is.registered);
        assert_eq!(is.after, [] as [Value; 0]);
        assert!(is.space != last.space && is.key != last.key);
    }
}
