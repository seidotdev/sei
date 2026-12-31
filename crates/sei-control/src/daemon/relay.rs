//! Signing in for the official relay. The Owner confirms a short code on a website, in any browser,
//! and this Space then collects a certificate that names its key. Neither the code nor the
//! certificate is ever written to the log.
use super::*;
use crate::interaction::invalid;
use data_encoding::HEXLOWER;
use hyper::{Request, header};
use hyper_util::rt::TokioIo;
use sei_crypto::Signer;
use sei_link::{identity::write_private, peer::RelayState};
use sei_proxy::Refused;

/// Where the Owner signs in.
pub(super) const SERVICE: &str = "https://id.sei.dev";
const ASK: &str = "sei-relay-login-request-v1";
const COLLECT: &str = "sei-relay-login-collect-v1";
const ANSWER: Duration = Duration::from_secs(20);
const LONGEST: usize = 4096;
/// However long the service says that a code works.
const MOST: u64 = 60 * 60;

pub(super) fn now() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |now| now.as_secs())
}

/// What the Space says to ask for a code at `time`, or without one to collect what became of it.
fn asks(space: &Signer, login: &[u8; 16], time: Option<u64>, service: &str) -> Value {
    let when = time.map(u64::to_be_bytes);
    let when = when.as_ref().map_or(&[][..], |when| when);
    let purpose = if time.is_some() { ASK } else { COLLECT };
    let signature = space.sign(purpose, &[login, when, service.as_bytes()].concat());
    let mut asks = json!({ "space": HEXLOWER.encode(&space.public()),
        "login": HEXLOWER.encode(login), "signature": HEXLOWER.encode(&signature) });
    if let Some(time) = time {
        asks["time"] = json!(time);
    }
    asks
}

pub(super) fn unreached(e: Refused) -> String {
    match e {
        Refused::Address(why) => why.to_owned(),
        Refused::Elsewhere => proxy::ELSEWHERE.to_owned(),
        Refused::Unreached(why) | Refused::Lost(why) => why,
    }
}

/// Its status and answer, or why there is none.
pub(super) async fn post(
    shared: &Shared,
    service: &str,
    path: &str,
    body: &Value,
) -> Result<(u16, Value), String> {
    let url: url::Url = (format!("{service}{path}").parse()).map_err(|_| "no valid address")?;
    let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let request = Request::post(path)
        .header(header::HOST, host)
        .header(header::USER_AGENT, "sei")
        .header(header::CONTENT_TYPE, "application/json")
        .body(proxy::whole(body.to_string()))
        .map_err(|e| e.to_string())?;
    let asked = async {
        let stream = shared.proxy.reach(&url).await.map_err(unreached)?;
        let made = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await;
        let (mut send, connection) = made.map_err(|e| e.to_string())?;
        let answered = async {
            let answer = send
                .send_request(request)
                .await
                .map_err(|e| e.to_string())?;
            let status = answer.status().as_u16();
            let body = interaction::whole(answer.into_body(), LONGEST).await;
            let body = body.ok_or("its answer broke off or is too long")?;
            Ok::<_, String>((status, body))
        };
        tokio::pin!(answered);
        tokio::select! {
            answer = &mut answered => answer,
            // What it said last may still be read.
            _ = connection => answered.await,
        }
    };
    let late = |_| "no answer in time".to_owned();
    let (status, body) = (tokio::time::timeout(ANSWER, asked).await).map_err(late)??;
    Ok((status, serde_json::from_slice(&body).unwrap_or_default()))
}

fn offline() -> SeiError {
    let why = "this Space is offline, so it does not sign in anywhere";
    error(ErrorCode::OfflineModeBlocked, why)
}

fn unusable(why: &str) -> SeiError {
    let why = format!("the sign-in service cannot be used now: {why}");
    error(ErrorCode::HostUnreachable, &why)
}

/// Why the service did not do it, by the word that it says.
fn refused(status: u16, said: &Value) -> SeiError {
    let word = said["error"].as_str().unwrap_or_default();
    let (code, why) = match word {
        "wrong-clock" => (
            ErrorCode::Conflict,
            "the clock of this computer is wrong by five minutes or more; set it, and try again",
        ),
        "too-many" => (
            ErrorCode::RateLimited,
            "too many codes were asked for from this network; try again in ten minutes",
        ),
        "blocked" => (
            ErrorCode::Unauthorized,
            "this account is blocked, so it cannot use the official relay",
        ),
        "unknown" | "used" => (
            ErrorCode::Conflict,
            "the code expired before anybody confirmed it; run `sei relay login` again",
        ),
        _ => {
            // Only words are repeated, since anything can answer at an address.
            let word = Some(word).filter(|word| {
                word.len() < 40 && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            });
            return unusable(&format!(
                "it answered {status} {}",
                word.unwrap_or_default()
            ));
        }
    };
    error(code, why)
}

/// Ask for a code, which the Owner enters on the website.
pub(super) async fn login(shared: &View) -> Result<Value, SeiError> {
    if shared.providers.offline() {
        return Err(offline());
    }
    let network = &shared.network;
    let space = &network
        .host(&shared.path)
        .await
        .map_err(internal)?
        .transport;
    let login = sei_crypto::random::<16>().map_err(internal)?;
    let asks = asks(space, &login, Some(now()), &network.service);
    let (status, said) =
        (post(shared, &network.service, "/v1/login", &asks).await).map_err(|e| unusable(&e))?;
    // It goes to a terminal.
    let fits = |code: &&str| {
        let known = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-';
        !code.is_empty() && code.len() <= 16 && code.bytes().all(known)
    };
    let (Some(code), Some(lasts)) = (
        said["code"].as_str().filter(fits),
        said["expires_in"].as_u64().filter(|_| status == 200),
    ) else {
        return Err(refused(status, &said));
    };
    let key = HEXLOWER.encode(&space.public());
    let groups: Vec<_> = key
        .as_bytes()
        .chunks(4)
        .map(String::from_utf8_lossy)
        .collect();
    Ok(
        json!({ "address": network.service, "code": code, "fingerprint": groups.join(" "),
        "login": HEXLOWER.encode(&login), "until": now() + lasts.min(MOST),
        "interval": said["interval"] }),
    )
}

/// Wait until the Owner has confirmed the code that `login` gave, and use the relay from then on.
/// The request says all there is to know, so another daemon can go on with it.
pub(super) async fn collect(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let network = &shared.network;
    let login = params["login"].as_str().unwrap_or_default();
    let login = HEXLOWER.decode(login.as_bytes()).ok();
    let login: [u8; 16] = (login.and_then(|login| login.try_into().ok()))
        .ok_or_else(|| invalid("login is what `relay.login` gave"))?;
    let until = params["until"].as_u64().unwrap_or_default();
    let until = until.min(now() + MOST);
    let pause = Duration::from_secs(params["interval"].as_u64().unwrap_or(5).clamp(1, 60));
    let space = &network
        .host(&shared.path)
        .await
        .map_err(internal)?
        .transport;
    let asks = asks(space, &login, None, &network.service);
    let waited = async {
        while now() < until {
            if shared.providers.offline() {
                return Err(offline());
            }
            match post(shared, &shared.network.service, "/v1/certificate", &asks).await {
                Ok((200, said)) => return Ok(said),
                // Nobody has confirmed it yet, or nobody can say so now.
                Ok((202 | 429 | 500.., _)) | Err(_) => {}
                Ok((status, said)) => return Err(refused(status, &said)),
            }
            tokio::time::sleep(pause).await;
        }
        Err(refused(404, &json!({ "error": "unknown" })))
    };
    let said = tokio::select! {
        said = waited => said?,
        why = stopping(shared) => return Err(why),
    };
    let certificate = said["certificate"].as_str().unwrap_or_default();
    // The relay is who checks its signature: only that one has the key for it.
    if sei_relay_grant::space_of(certificate) != Some(space.public()) {
        return Err(unusable("what it gave is no certificate for this Space"));
    }
    let lead = network.lead(shared, || {
        write_private(&shared.path.join(peers::CERTIFICATE), &certificate, true)?;
        // What the Owner did last counts, also after choosing a relay of their own.
        match network.meetings(shared).first() {
            Some(at) if at.theirs == network.official[0] => Ok(()),
            _ => network.choose(shared, &network.official[0]),
        }
    });
    lead.await.map_err(internal)?;
    Ok(json!({ "relay": network.official[0] }))
}

/// Leave the official relay, and forget the certificate.
pub(super) fn logout(shared: &View) -> Result<Value, SeiError> {
    let network = &shared.network;
    let gone = |file: &str| match std::fs::remove_file(shared.path.join(file)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        gone => gone.map(|()| true).map_err(internal),
    };
    let was = gone(peers::CERTIFICATE)?;
    if (network.chosen(shared)).is_some_and(|url| network.official.contains(&url)) {
        gone(network::RELAY_ON)?;
    }
    network.changed.send_replace(());
    let relay = network.meetings(shared).into_iter().next();
    Ok(json!({ "signed_out": was, "relay": relay.map(|at| at.theirs) }))
}

fn told(now: RelayState) -> (&'static str, Option<String>) {
    match now {
        RelayState::Connected => ("connected", None),
        RelayState::Refused(why) => ("refused", Some(why)),
        RelayState::Off | RelayState::Connecting => ("connecting", None),
        RelayState::Failed(why) => ("failed", Some(why)),
    }
}

pub(super) async fn status(shared: &View) -> Result<Value, SeiError> {
    let network = &shared.network;
    let key = network.host(&shared.path).await.map_err(internal)?;
    let mut relays = network.meetings(shared).into_iter().map(|at| at.theirs);
    let (relay, others) = (relays.next(), relays);
    let (state, why) = if relay.is_none() {
        ("off", None)
    } else if !network::wanted(shared).await? {
        // Nobody could come.
        ("unused", None)
    } else {
        let now = match network.reached().await {
            Some(now) => now.peer.relay_answer().await,
            None => RelayState::Failed("the Space opened no way to it".into()),
        };
        told(now)
    };
    let mut beside = Vec::new();
    for url in others.filter(|_| state != "unused") {
        let all = network.beside.lock().unwrap().clone();
        let (state, why) = match all.into_iter().find(|(at, _)| *at == url) {
            Some((_, peer)) => told(peer.relay_answer().await),
            None => told(RelayState::Connecting),
        };
        beside.push(json!({ "relay": url, "state": state, "why": why }));
    }
    let official = relay.as_ref() == Some(&network.official[0]);
    Ok(
        json!({ "relay": relay, "official": official, "others": beside,
        "signed_in": network.certificate(shared).is_some(), "state": state, "why": why,
        "endpoint_id": HEXLOWER.encode(&key.transport.public()) }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example that the sign-in service publishes for its interface.
    #[test]
    fn a_space_signs_exactly_what_the_service_checks() {
        let count = |from: u8| std::array::from_fn(|n| from + n as u8);
        let space = Signer::from_private(&count(0x20));
        let login: [u8; 16] = std::array::from_fn(|n| 0x60 + n as u8);
        let ask = asks(&space, &login, Some(1_800_000_000), SERVICE);
        assert_eq!(
            ask,
            json!({
                "space": "29acbae141bccaf0b22e1a94d34d0bc7361e526d0bfe12c89794bc9322966dd7",
                "login": "606162636465666768696a6b6c6d6e6f",
                "time": 1_800_000_000,
                "signature": "4af4094b852a18e13e8e7aa1d1823967e6ec3302fce46eae0249df4449add958\
                              aa613f9027f842f3a7503ccf3b745084a325503cc0069b497ba7c91f54fca802",
            })
        );
        let collect = asks(&space, &login, None, SERVICE);
        assert_eq!(collect.get("time"), None);
        assert_eq!(
            collect["signature"],
            "f011055789cd6e19e8dad24dbfa26d8e48b61bf2031d47f2b85bae5c498c89cc\
             f013f240dbc47b485e12da0f06322d1841e36e1be85e980edb922b4b4fe1750d"
        );
    }
}
