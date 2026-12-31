//! Requests to services outside that a plugin wants. Sei makes each from what the user allowed,
//! asks the hooks, and sends it once. If no answer comes, it only looks at what the service says
//! it has, and otherwise leaves it to the user. Nothing is ever sent again.
use super::*;
use crate::interaction::invalid;
use sei_plugin::{
    hook::Act,
    request::{Became, Filled, State, kept},
};
use sei_proxy::Refused;
use sei_store::{EffectStore, PluginStore, RequestStore};
use sei_types::store::{EffectClaim, EffectFact, RequestDraft, RequestLeft, RequestPayload};
use serde_json::Map;
use std::collections::HashSet;

/// How long a service may take.
const WORKING: Duration = Duration::from_secs(60);
const LOOKING: Duration = Duration::from_secs(30);
/// When it is looked for after no answer came. Later only when Sei starts, or the user asks.
const AGAIN: [u64; 4] = [2, 10, 60, 600];

#[derive(Default)]
pub(super) struct Requests(Mutex<HashSet<String>>);

type Answer = (EffectFact, Option<Map<String, Value>>);

fn never(why: impl Into<String>) -> EffectFact {
    EffectFact::NeverArrived(why.into())
}

fn unknown(why: impl Into<String>) -> EffectFact {
    EffectFact::Unknown(why.into())
}

/// Send those that nobody is at work on.
pub(super) async fn look(shared: &Arc<Shared>) -> Result<(), SeiError> {
    for operation in shared.store.unsent_requests().await? {
        begin(shared, operation);
    }
    Ok(())
}

/// Carry one out, apart from whoever waits for it.
fn begin(shared: &Arc<Shared>, operation: String) {
    if !(shared.requests.0.lock().unwrap()).insert(operation.clone()) {
        return;
    }
    shared.update(|life| life.turns += 1);
    let own = shared.clone();
    shared.turns.lock().unwrap().spawn(async move {
        if let Err(e) = carry(&own, &operation).await {
            crate::log!("sei: {operation} was not kept: {}", e.message);
        }
        own.requests.0.lock().unwrap().remove(&operation);
        own.alarm.notify_one();
        own.update(|life| life.turns -= 1);
    });
}

/// A plugin wants one sent while it is at work for somebody. An error means that nothing was sent.
pub(super) async fn send(shared: &Arc<Shared>, new: RequestDraft) -> Result<Became, String> {
    let operation = new.operation.clone();
    // So that nobody else carries it out as well.
    (shared.requests.0.lock().unwrap()).insert(operation.clone());
    let done = async {
        shared.store.intend_request(&new).await?;
        if let Some(became) = carry(shared, &operation).await? {
            return Ok(became);
        }
        // Held back by a stop. Nobody waits for its end, so it is not sent then either.
        let why = "an emergency stop holds";
        shared.store.withdraw_effect(&operation, why).await?;
        let became = shared.store.became(&operation).await?;
        became.ok_or_else(|| error(ErrorCode::Internal, "it is not settled"))
    };
    let done: Result<Became, SeiError> = done.await;
    shared.requests.0.lock().unwrap().remove(&operation);
    match done.map_err(|e| e.message)? {
        Became {
            state: State::Refused,
            why,
            ..
        } => Err(why.unwrap_or_default()),
        became => Ok(became),
    }
}

/// Bring one that was not sent yet to its end. None if a stop holds it back.
async fn carry(shared: &Arc<Shared>, operation: &str) -> Result<Option<Became>, SeiError> {
    let left = shared.store.request_left(operation).await?;
    let Some(payload) = left.payload.as_ref().filter(|_| left.state == "pending") else {
        return shared.store.became(operation).await;
    };
    let what = json!({ "plugin": payload.package, "request": payload.request, "to": left.destination,
        "headers": payload.filled.headers, "body": payload.filled.body });
    let withdraw = async |why: &str| -> Result<Option<Became>, SeiError> {
        shared.store.withdraw_effect(operation, why).await?;
        shared.store.became(operation).await
    };
    // First, because it can take a person's time.
    let way = match shared.proxy.way(payload, &shared.ambient).await {
        Ok(way) => way,
        Err(why) => return withdraw(&why).await,
    };
    let id = payload.project;
    let agreed = match guards::cleared(shared, id, Act::Request, operation, &what).await {
        Ok(agreed) => agreed,
        Err(why) => return withdraw(&why).await,
    };
    // The next daemon finds it still to be sent.
    let Some(_outward) = super::outward(shared).await else {
        return shared.store.became(operation).await;
    };
    // Whatever was taken back until here counts.
    let claimed = shared.store.claim_effect(operation).await?;
    drop(agreed);
    if !matches!(claimed, EffectClaim::Send(_)) {
        return shared.store.became(operation).await;
    }
    let (fact, answer) = shared.proxy.act(&way, &payload.filled).await;
    let became = shared.store.settle_request(operation, fact, answer).await?;
    let state = match became.state {
        State::Done => "sent",
        State::Unknown => "unknown",
        _ => "failed",
    };
    guards::observed(shared, id, Act::Request, operation, &what, state).await;
    if became.state == State::Unknown && payload.filled.look.is_some() {
        let (shared, operation) = (shared.clone(), operation.to_owned());
        tokio::spawn(async move {
            for wait in AGAIN {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                if !matches!(found(&shared, &operation).await, Ok(State::Unknown)) {
                    break;
                }
            }
        });
    }
    Ok(Some(became))
}

/// Ask the service what became of one, if the user still allows that.
async fn found(shared: &Arc<Shared>, operation: &str) -> Result<State, SeiError> {
    let left = shared.store.request_left(operation).await?;
    let now = shared.store.became(operation).await?;
    let now = now.map_or(State::Unknown, |became| became.state);
    if left.state != "unknown" || !left.may_look {
        return Ok(now);
    }
    let (fact, answer) = look_up(shared, &left).await;
    let became = (shared.store.settle_request(operation, fact, answer)).await?;
    if became.state != State::Unknown {
        shared.alarm.notify_one();
    }
    Ok(became.state)
}

async fn look_up(shared: &Shared, left: &RequestLeft) -> Answer {
    let Some(payload) = &left.payload else {
        return (unknown("what it said was erased"), None);
    };
    match shared.proxy.way(payload, &shared.ambient).await {
        Ok(way) => (shared.proxy).look(&way, payload, &left.operation).await,
        Err(why) => (unknown(why), None),
    }
}

/// Find out about those that an earlier daemon left. Those it never sent go the usual way.
pub(super) fn look_up_left(shared: &Arc<Shared>, left: Vec<String>) {
    let shared = shared.clone();
    tokio::spawn(async move {
        for operation in left {
            if let Err(e) = found(&shared, &operation).await {
                crate::log!("sei: {operation} was not looked up: {}", e.message);
            }
        }
    });
}

/// What the user knows of one that nobody else can tell. What the service can tell goes first,
/// also if the plugin is gone, because it is the user who asks.
pub(super) async fn settle(
    shared: &Arc<Shared>,
    operation: &str,
    arrived: bool,
) -> Result<Became, SeiError> {
    let left = shared.store.request_left(operation).await?;
    let done = match look_up(shared, &left).await {
        (EffectFact::Unknown(_), _) if arrived => {
            (EffectFact::Arrived("a person said so".into()), None)
        }
        (EffectFact::Unknown(_), _) => (never("a person said so"), None),
        known => known,
    };
    let became = (shared.store)
        .settle_request(operation, done.0, done.1)
        .await?;
    shared.alarm.notify_one();
    Ok(became)
}

/// Where it goes, and with what.
pub(super) struct Way {
    credential: String,
    secret: sei_proxy::Secret,
    aws: Option<sei_proxy::Aws>,
    url: url::Url,
    look: Option<url::Url>,
}

impl proxy::Proxy {
    /// Whether this credential may go to `url`: a service, at or below its own address.
    pub(super) fn reaches(&self, name: &str, url: &str) -> Result<url::Url, String> {
        let kept = self.service(name);
        let kept = kept.ok_or_else(|| format!("config.toml has no service {name:?} now"))?;
        let url: url::Url = url.parse().map_err(|_| format!("{url} is no address"))?;
        let base = kept.url.path().trim_end_matches('/');
        let below = (url.path().strip_prefix(base)).is_some_and(|rest| rest.starts_with('/'));
        match url.origin() == kept.url.origin() && below {
            true => Ok(url),
            false => Err(format!("the credential {name} is only for {}", kept.url)),
        }
    }

    async fn way(
        &self,
        of: &RequestPayload,
        ambient: &std::collections::HashMap<String, String>,
    ) -> Result<Way, String> {
        let url = self.reaches(&of.credential, &of.filled.url)?;
        let look = of.filled.look.as_ref();
        let look = look.map(|look| self.reaches(&of.credential, &look.url));
        if self.offline() {
            return Err("this Space is offline".into());
        }
        Ok(Way {
            secret: self.unlocked(&of.credential, ambient).await?,
            credential: of.credential.clone(),
            aws: self
                .service(&of.credential)
                .and_then(|kept| kept.aws.clone()),
            url,
            look: look.transpose()?,
        })
    }

    /// Send it once.
    async fn act(&self, way: &Way, what: &Filled) -> Answer {
        let mut headers: Vec<_> = what.headers.clone().into_iter().collect();
        let body = what.body.as_ref().map(Value::to_string);
        if body.is_some() && !what.headers.contains_key("content-type") {
            headers.push(("content-type".into(), "application/json".into()));
        }
        let made = way.made(
            what.method.name(),
            &way.url,
            headers,
            body.unwrap_or_default(),
        );
        let (secret, request) = match made {
            Ok(made) => made,
            Err(why) => return (never(why), None),
        };
        let asked = self.whole_answer(&way.url, &secret, request, WORKING);
        let (status, _, body) = match asked.await {
            Ok(answer) => answer,
            Err(Refused::Unreached(why)) => return (never(why), None),
            Err(Refused::Address(why)) => return (never(why), None),
            Err(Refused::Elsewhere) => {
                return (unknown(proxy::ELSEWHERE), None);
            }
            Err(Refused::Lost(why)) => return (unknown(why), None),
        };
        if status == 401 {
            // It may have been replaced where it is kept.
            self.forget(&way.credential).await;
        }
        let said: Value = serde_json::from_slice(&body).unwrap_or_default();
        let answer = kept(&said, &what.answer);
        let fact = match status {
            200..=299 => EffectFact::Arrived(external(&answer, status)),
            // It gave up waiting for the request, so nobody knows how much of it came.
            400..=499 if status != 408 => never(format!("the service answered {status}")),
            _ => unknown(format!("the service answered {status}")),
        };
        (fact, Some(answer))
    }

    /// Only one that repeats the ID proves anything.
    async fn look(&self, way: &Way, of: &RequestPayload, operation: &str) -> Answer {
        let (Some(url), Some(look)) = (&way.look, &of.filled.look) else {
            return (unknown("the service offers no way to look it up"), None);
        };
        let headers = vec![("accept".into(), "application/json".into())];
        let (secret, request) = match way.made("GET", url, headers, String::new()) {
            Ok(made) => made,
            Err(why) => return (unknown(why), None),
        };
        let why = match (self.whole_answer(url, &secret, request, LOOKING)).await {
            Ok((200, _, body)) => {
                let said: Value = serde_json::from_slice(&body).unwrap_or_default();
                if let Some(it) = look.found(&said, operation) {
                    let answer = kept(it, look.answer.as_ref().unwrap_or(&of.filled.answer));
                    return (EffectFact::Arrived(external(&answer, 200)), Some(answer));
                }
                "the service does not show it".to_owned()
            }
            Ok((status, ..)) => format!("the service answered {status}"),
            Err(Refused::Address(why)) => why.into(),
            Err(Refused::Elsewhere) => proxy::ELSEWHERE.into(),
            Err(Refused::Unreached(why) | Refused::Lost(why)) => why,
        };
        (unknown(why), None)
    }
}

impl Way {
    /// The request as it leaves, signed over all of it if the service wants that.
    fn made(
        &self,
        method: &str,
        url: &url::Url,
        mut headers: Vec<(String, String)>,
        body: String,
    ) -> Result<(sei_proxy::Secret, hyper::Request<sei_proxy::through::Body>), String> {
        let mut secret = self.secret.clone();
        if let Some(aws) = &self.aws {
            let now = std::time::SystemTime::now();
            let (signed, more) =
                (self.secret).signs(aws, method, url, &headers, body.as_bytes(), now)?;
            secret = signed;
            headers.extend(more);
        }
        let mut request = hyper::Request::builder().method(method);
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        let request = request.header("user-agent", "sei").body(proxy::whole(body));
        Ok((secret, request.map_err(|_| "it cannot be sent like this")?))
    }
}

/// How the service calls what it made, for people.
fn external(answer: &Map<String, Value>, status: u16) -> String {
    let id = answer.get("id").or_else(|| answer.values().next());
    match id {
        Some(Value::String(id)) => id.clone(),
        Some(id) => id.to_string(),
        None => format!("HTTP {status}"),
    }
}

/// The user allows one, with a credential that may go there.
pub(super) async fn allow(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let plugin = plugins::plugin_of(params)?;
    let name = |of: &str| params[of].as_str().unwrap_or_default().to_owned();
    let (request, credential) = (name("request"), name("credential"));
    let only = match &params["matches"] {
        Value::Null => Default::default(),
        only => serde_json::from_value(only.clone())
            .map_err(|_| invalid("matches has a text for each path"))?,
    };
    let there = shared.store.plugins(None).await?;
    let said = (there.iter().find(|one| one.id == plugin))
        .map(|one| &one.content.manifest["requests"][&request]);
    let urls = said.map(|said| [&said["url"], &said["look"]["url"]]);
    for url in urls.into_iter().flatten().filter_map(Value::as_str) {
        // Where something goes in, it changes nothing about this.
        let url = url.replace(['{', '}'], "");
        (shared.proxy.reaches(&credential, &url)).map_err(|why| invalid(&why))?;
    }
    let made = shared
        .store
        .allow_request(plugin, &request, &credential, &only);
    Ok(json!(made.await?))
}

pub(super) async fn end(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = params["permission_id"]
        .as_str()
        .and_then(|id| id.parse().ok());
    let id = id.ok_or_else(|| invalid("a full permission ID is required"))?;
    shared.store.end_request(id).await?;
    Ok(json!({}))
}

pub(super) async fn list(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let project = super::project_id(params)?;
    let allowed = shared.store.plugin_requests(project).await?;
    let sent = shared.store.sent_requests(project, 200).await?;
    Ok(json!({ "allowed": allowed, "sent": sent }))
}
