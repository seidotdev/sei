//! What an agent that runs somewhere else asks of the application the user writes in: to use a tool
//! that the application offered with a message, or to answer a question. Sei only passes it on. It
//! hands each to one device, once, and gives all answers back together.
use super::*;
use crate::interaction::invalid;
use sei_store::CallStore;
use sei_types::{
    id::{DeviceId, EffectId, EventId, PhysicalSessionId, QueueItemId},
    policy::IN_PANEL,
    schema::{QueueItemStatus, QueueItemUrgency},
    store::{Attach, CallAnswer, ClientCall, InputOrigin, NewCall, QueueEntry, QueueInput},
};

/// How many tools one message can offer, and how many calls one turn can leave open.
const MOST: usize = 64;
/// The most that the tools of one message may take up, in bytes.
const TOOLS: usize = 256 * 1024;
/// The most that all answers for one turn may take up, in bytes.
const ANSWERS: usize = 8 * 1024 * 1024;
/// How much of an answer is in the history, in bytes.
const SAID: usize = 2000;

fn device(caller: Caller) -> Option<DeviceId> {
    match caller {
        Caller::Local(_) => None,
        Caller::Device(id) => Some(id),
    }
}

/// A tool as an application describes it.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    parameters: Value,
    #[serde(default)]
    version: Option<String>,
    /// For whom it does something, and where.
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    target: Option<String>,
    /// Those with the same group do the same on another device, if the rest is the same as well.
    #[serde(default)]
    group: Option<String>,
    /// `read`, or something that changes what is outside.
    #[serde(default)]
    effect: Option<String>,
}

/// The tools that go with one message to an agent elsewhere, as they are kept with it.
pub(super) fn offered(caller: Caller, given: &Value) -> Result<Value, SeiError> {
    let tools: Vec<Tool> = serde_json::from_value(given["tools"].clone())
        .map_err(|e| invalid(format!("offers.tools: {e}")))?;
    if tools.len() > MOST || given.to_string().len() > TOOLS {
        return Err(invalid("offer 64 tools at most, with 256 KB in all"));
    }
    let mut names = std::collections::HashSet::new();
    let mut kept = Vec::new();
    for mut tool in tools {
        let fits = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        let name = &tool.name;
        if !(1..=128).contains(&name.len()) || !name.chars().all(fits) || name.starts_with("sei.") {
            return Err(invalid(
                "a tool's name has up to 128 letters, digits, dots, dashes and underscores, and \
                 does not start with \"sei.\"",
            ));
        }
        if !names.insert(name.clone()) {
            return Err(invalid(format!("two tools are called {name}")));
        }
        if tool.parameters.is_null() {
            tool.parameters = json!({ "type": "object" });
        }
        jsonschema::validator_for(&tool.parameters)
            .map_err(|e| invalid(format!("the parameters of {name}: {e}")))?;
        // One that does not say what it does may do anything.
        let effect = tool.effect.get_or_insert_with(|| "write".into());
        if !matches!(effect.as_str(), "read" | "write") {
            return Err(invalid("a tool's effect is read or write"));
        }
        if given["read_only"] == true && effect != "read" {
            continue;
        }
        kept.push(tool);
    }
    Ok(json!({ "device": device(caller), "tools": kept }))
}

/// What the message `event` offered.
async fn offer_of(shared: &Shared, event: Option<EventId>) -> Result<Value, SeiError> {
    let Some(event) = event else {
        return Ok(Value::Null);
    };
    let files = attachments::of(shared, event).await?;
    let data = files.iter().find(|file| file["media_type"] == IN_PANEL);
    let data = data.and_then(|file| file["data"].as_str());
    let data = data.and_then(|data| serde_json::from_str::<Value>(data).ok());
    Ok(data.map_or(Value::Null, |mut data| data["tools"].take()))
}

/// Whether this can be used as it is asked for, or why not.
fn fits(offer: &Value, name: &str, given: &str) -> (Value, Value, Option<String>) {
    let tools = offer["tools"].as_array().into_iter().flatten();
    let Some(tool) = tools.into_iter().find(|tool| tool["name"] == name) else {
        let why = format!("nobody offered a tool called {name}");
        return (Value::Null, Value::Null, Some(why));
    };
    let given = if given.trim().is_empty() { "{}" } else { given };
    let input: Value = match serde_json::from_str(given) {
        Ok(input) => input,
        Err(e) => {
            let why = format!("what it was given is not JSON: {e}");
            return (tool.clone(), Value::Null, Some(why));
        }
    };
    let why = match jsonschema::validator_for(&tool["parameters"]) {
        Ok(schema) => schema.validate(&input).err().map(|e| e.to_string()),
        Err(e) => Some(e.to_string()),
    };
    let why = why.map(|why| format!("what it was given does not fit: {why}"));
    (tool.clone(), input, why)
}

/// Keep what a turn left open. What cannot be done is refused right away, and the agent hears of it
/// with the rest. If nothing of it can be, nobody waits.
pub(super) async fn ask(
    shared: &Arc<Shared>,
    session: AgentId,
    (turn, event): (PhysicalSessionId, Option<EventId>),
    redactor: &Arc<sei_worker::stream::Redactor>,
    params: &Value,
) -> Result<Value, SeiError> {
    let offer = offer_of(shared, event).await?;
    let mut asked = Vec::new();
    for one in params["calls"].as_array().into_iter().flatten() {
        let name = one["name"].as_str().unwrap_or_default();
        let given = one["arguments"].as_str().unwrap_or_default();
        let (about, input, refused) = fits(&offer, name, given);
        let name: String = name.chars().take(200).collect();
        asked.push(NewCall {
            call: one["id"].as_str().unwrap_or_default().to_owned(),
            question: false,
            name,
            about,
            input: redactor.whole(&input),
            refused,
        });
    }
    let hopeless = asked.iter().find_map(|one| one.refused.clone());
    let any = asked.iter().any(|one| one.refused.is_none());
    for one in params["interrupts"].as_array().into_iter().flatten() {
        asked.push(NewCall {
            call: one["id"].as_str().unwrap_or_default().to_owned(),
            question: true,
            name: one["reason"].as_str().unwrap_or("question").to_owned(),
            about: redactor.whole(one),
            input: Value::Null,
            refused: None,
        });
    }
    if let Some(why) = hopeless
        && !any
        && asked.iter().all(|one| !one.question)
    {
        return Err(error(
            ErrorCode::Conflict,
            &format!("the agent asked for a tool that cannot be used: {why}"),
        ));
    }
    if asked.is_empty() || asked.len() > MOST {
        return Err(error(
            ErrorCode::Conflict,
            "an agent can ask for 1 to 64 things in one turn",
        ));
    }
    let by = serde_json::from_value(offer["device"].clone()).unwrap_or(None);
    let kept = shared.store.ask_client(session, turn, by, asked).await?;
    shared.queues.send_replace(());
    let calls: Vec<_> = (kept.iter())
        .map(|one| json!({ "call_id": one.id, "name": one.name, "input": one.input }))
        .collect();
    Ok(json!({ "calls": calls,
        "said": "The application was asked. The conversation goes on with its answers." }))
}

/// Whether the next message has to wait, because the agent waits for answers to what it asked.
pub(super) async fn hold(shared: &Shared, session: AgentId) -> Result<bool, SeiError> {
    let open = shared.store.open_calls(session).await?;
    Ok(!open.iter().all(ClientCall::settled))
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let text = |part: &Value| match part["text"].as_str() {
                Some(text) => text.to_owned(),
                None => format!("[{}]", part["type"].as_str().unwrap_or("file")),
            };
            parts.iter().map(text).collect::<Vec<_>>().join("\n")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// What became of a call, in words for whoever reads the history.
fn spelled(call: &ClientCall) -> String {
    let given = call.answer.as_ref().map(text_of).unwrap_or_default();
    let short = &given[..given.floor_char_boundary(SAID)];
    let rest = if short.len() < given.len() { "…" } else { "" };
    let why = call.reason.as_deref().unwrap_or_default();
    let what = match (call.state.as_str(), call.question) {
        ("sent", _) => format!("{short}{rest}"),
        (_, true) => format!("declined. {why}"),
        _ => format!("not done: {why} {short}{rest}"),
    };
    format!("- {}: {}", call.name, what.trim())
}

/// If all answers are there, have the agent get them: with the next message, if one waits, or else
/// with one that only says so. Gives the message that they go with.
pub(super) async fn go_on(
    shared: &Arc<Shared>,
    session: AgentId,
    offer: Option<Value>,
) -> Result<Option<QueueItemId>, SeiError> {
    use sei_store::QueueStore;
    let open = shared.store.open_calls(session).await?;
    let Some(first) = open
        .first()
        .filter(|_| open.iter().all(ClientCall::settled))
    else {
        return Ok(None);
    };
    let queue = shared.store.queue(session).await?;
    // One that has just been sent takes them along, and they are here until it does.
    let takes = |one: &&QueueEntry| {
        one.status == QueueItemStatus::Dispatched
            && one.urgency == QueueItemUrgency::Queued
            && one.outcome.is_none()
            && one.physical_session_id != Some(first.turn)
    };
    let waits = |one: &&QueueEntry| one.status == QueueItemStatus::Pending;
    if let Some(next) = queue.iter().find(takes).or(queue.iter().find(waits)) {
        return Ok(Some(next.queue_item_id));
    }
    let by = open.iter().rev().find_map(|one| one.by.as_deref());
    let by: Option<DeviceId> = by.and_then(|by| by.parse().ok());
    let offer = match offer {
        Some(offer) => offer,
        None => {
            let asked = shared.store.prompt_of(first.turn).await?;
            offer_of(shared, asked).await?
        }
    };
    let key = format!("calls:{}", first.set);
    let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
    let said: Vec<_> = open.iter().map(spelled).collect();
    let said = format!("The application answered.\n{}", said.join("\n"));
    let what = json!({ "tools": offer, "alone": true });
    let input = QueueInput {
        attach: vec![Attach::Upload {
            upload: attachments::done(shared, by, &what).await?,
        }],
        idempotency_key: key.clone(),
        session_id: session,
        content: redactor.all(&said).text,
        pass_env: Vec::new(),
        origin: match by {
            Some(device) => InputOrigin::Device(device),
            None => InputOrigin::LocalUser(nix::unistd::geteuid().as_raw()),
        },
        steer: false,
        turn: None,
        attended: false,
    };
    match shared.store.enqueue(&input).await {
        Ok(sent) => Ok(Some(sent.queue_item_id)),
        // The last answer and the one who gave it both come here. One of them was first.
        Err(e) if e.code == ErrorCode::ConflictIdempotency => shared.store.queued_as(&key).await,
        Err(e) => Err(e),
    }
}

/// Put all answers with the message that goes to the agent now. They are gone here after that.
pub(super) async fn along(
    shared: &Shared,
    (session, turn): (AgentId, PhysicalSessionId),
    attached: &mut [Value],
) -> Result<(), SeiError> {
    let at = attached
        .iter_mut()
        .find(|file| file["media_type"] == IN_PANEL);
    let Some(file) = at else {
        return Ok(());
    };
    let data = file["data"].as_str().unwrap_or("{}");
    let mut data: Value = serde_json::from_str(data).map_err(internal)?;
    if hold(shared, session).await? {
        return Err(error(
            ErrorCode::Conflict,
            "the agent waits for answers to what it asked; see `sei tool list`",
        ));
    }
    let Some(all) = shared.store.close_calls(session, turn).await? else {
        return Ok(());
    };
    let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
    let (mut answers, mut resume) = (Vec::new(), Vec::new());
    for one in all {
        let given = one.answer.map(|given| redactor.whole(&given));
        let why = one.reason.map(|why| redactor.all(&why).text);
        if one.question {
            resume.push(match one.state.as_str() {
                "sent" => {
                    json!({ "interruptId": one.call, "status": "resolved", "payload": given })
                }
                _ => json!({ "interruptId": one.call, "status": "cancelled" }),
            });
            continue;
        }
        let content = given.unwrap_or_else(|| json!(why.clone().unwrap_or_default()));
        let error = (one.state != "sent").then(|| why.unwrap_or_else(|| "not done".into()));
        answers.push(json!({ "call": one.call, "content": content, "error": error }));
    }
    data["answers"] = json!(answers);
    data["resume"] = json!(resume);
    file["data"] = json!(data.to_string());
    Ok(())
}

/// The call that a request names, if the caller may use its conversation, and whether they may
/// decide in it.
async fn named(view: &View, params: &Value) -> Result<(ClientCall, bool), SeiError> {
    let none = || invalid("there is no such call");
    let id: Option<EffectId> = params["call_id"].as_str().and_then(|id| id.parse().ok());
    let call = view
        .store
        .client_call(id.ok_or_else(none)?)
        .await
        .map_err(|_| none())?;
    let may = async |method| {
        let mut about = json!({ "target": call.session });
        super::view(view, view.caller, method, &mut about)
            .await
            .map(|_| ())
    };
    may("agent.send").await?;
    let decides = may("panel.allow").await.is_ok();
    Ok((call, decides))
}

/// What the agent of a conversation waits for.
pub(super) async fn list(view: &View, params: &Value) -> Result<Value, SeiError> {
    let target = params["target"].as_str().unwrap_or_default();
    let session = listener(&view.store, target).await?.session_id;
    let open = view.store.open_calls(session).await?;
    Ok(json!({ "session_id": session, "calls": open }))
}

/// Hand a call to the device that asks. What it is given is final, and nobody gets it again.
pub(super) async fn take(view: &View, params: &Value) -> Result<Value, SeiError> {
    let (call, decides) = named(view, params).await?;
    let with = match &params["tool"] {
        Value::Null => None,
        tool => {
            let offer = offered(view.caller, &json!({ "tools": [tool] }))?;
            Some(offer["tools"][0].clone())
        }
    };
    let taken = (view
        .store
        .take_call(call.id, device(view.caller), with, decides))
    .await?;
    view.queues.send_replace(());
    Ok(json!(taken))
}

/// What became of a call, or the answer to a question.
pub(super) async fn answer(view: &View, params: &Value) -> Result<Value, SeiError> {
    let (call, decides) = named(view, params).await?;
    let why = || {
        let why = params["error"].as_str().unwrap_or_default().trim();
        match why.is_empty() {
            true => "it gave no reason".to_owned(),
            false => why.chars().take(4000).collect(),
        }
    };
    let content = params["content"].clone();
    if !call.question {
        sei_worker::harness::fits_answer(&content).map_err(|e| invalid(&e))?;
    }
    let given = match params["status"].as_str() {
        Some("done") => CallAnswer::Done(content),
        Some("failed") => CallAnswer::Failed(why(), Some(content).filter(|c| !c.is_null())),
        Some("refused") => CallAnswer::Refused(why()),
        Some("unknown") => CallAnswer::Unknown(why()),
        _ => return Err(invalid("status is done, failed, refused or unknown")),
    };
    if let (true, CallAnswer::Done(content), form @ Value::Object(_)) =
        (call.question, &given, &call.about["responseSchema"])
    {
        let form = jsonschema::validator_for(form).map_err(|e| invalid(e.to_string()))?;
        (form.validate(content)).map_err(|e| invalid(format!("the answer does not fit: {e}")))?;
    }
    let others = view.store.open_calls(call.session).await?.into_iter();
    let others = others.filter(|one| one.id != call.id);
    let size = others
        .filter_map(|one| one.answer)
        .chain(given.given().cloned());
    if size.map(|one| one.to_string().len()).sum::<usize>() > ANSWERS {
        return Err(invalid("all answers together may hold 8 MB"));
    }
    let done = (view.store).answer_call(call.id, device(view.caller), decides, given);
    let done = done.await?;
    view.queues.send_replace(());
    queue::pump(view, call.session);
    Ok(json!(done))
}

/// Let another device take a call over that nobody has yet.
pub(super) async fn allow(view: &View, params: &Value) -> Result<Value, SeiError> {
    let (call, decides) = named(view, params).await?;
    decided(decides)?;
    let to = match params["device_id"].as_str() {
        None => None,
        Some(id) => Some(id.parse().map_err(|_| invalid("there is no such device"))?),
    };
    let allowed = view.store.allow_call(call.id, to).await?;
    view.queues.send_replace(());
    Ok(json!(allowed))
}

/// The user says whether a call was done that a device had and said nothing of.
pub(super) async fn settle(view: &View, params: &Value) -> Result<Value, SeiError> {
    let (call, decides) = named(view, params).await?;
    decided(decides)?;
    let done = (params["done"].as_bool()).ok_or_else(|| invalid("done is required"))?;
    let settled = view.store.settle_call(call.id, done).await?;
    view.queues.send_replace(());
    queue::pump(view, call.session);
    Ok(json!(settled))
}

fn decided(decides: bool) -> Result<(), SeiError> {
    match decides {
        true => Ok(()),
        false => Err(error(
            ErrorCode::ScopeForbidden,
            "this device may not decide about this",
        )),
    }
}
