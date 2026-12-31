//! `sei_team`: whom an agent can reach, what they found, and what it tells or asks them. The store
//! decides who that is, each time anew.
use crate::{daemon::error, interaction::invalid};
use sei_store::{TalkStore, sqlite::StorePool};
use sei_types::{error::ErrorCode, error::SeiError, id::PhysicalSessionId, store::Say};
use sei_worker::stream::Redactor;
use serde_json::{Value, json};

/// How long a question is open if whoever asks does not say.
const MINUTES: u32 = 60;

pub async fn answer(
    store: &StorePool,
    turn: PhysicalSessionId,
    clean: &std::sync::Arc<Redactor>,
    asked: &Value,
) -> Result<Value, SeiError> {
    let given = |name: &str| {
        asked[name]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let list = |name: &str| -> Vec<String> {
        let all = asked[name].as_array().into_iter().flatten();
        all.filter_map(|one| one.as_str().map(|text| clean.all(text).text))
            .collect()
    };
    let what = ["to", "open", "cancel"].map(|name| given(name).is_some());
    if what.iter().filter(|given| **given).count() > 1 {
        return Err(invalid("do one thing at a time: `to`, `open` or `cancel`"));
    }
    if let Some(result) = given("open") {
        return store.open_result(turn, result).await;
    }
    if let Some(question) = given("cancel") {
        store.call_off(turn, question).await?;
        return Ok(json!({ "state": "cancelled" }));
    }
    let Some(to) = given("to") else {
        return store.team(turn).await;
    };
    let minutes = match &asked["minutes"] {
        Value::Null => Some(MINUTES),
        minutes => minutes.as_u64().and_then(|n| u32::try_from(n).ok()),
    };
    let new = Say {
        to: to.to_owned(),
        text: clean.all(given("text").unwrap_or_default()).text,
        results: list("results"),
        ask: asked["ask"] == true,
        wait: asked["wait"] == true,
        minutes: minutes.ok_or_else(|| invalid("minutes is a whole number from 1 to 1440"))?,
    };
    // The same twice in one turn is one thing.
    let key = sei_types::sanitize::canonical_content_sha256(asked)
        .map_err(|_| invalid("the arguments cannot be read"))?;
    let said = store.say(turn, &key, &new).await?;
    let note = match (new.ask, new.wait) {
        (false, _) => "It is told this in its next turn, or when it looks. It need not answer.",
        (true, false) => {
            "It is answered beside that one's own work. Go on; you are told what came of it with one of your next steps."
        }
        (true, true) => {
            "End your turn when you have nothing else to do. You go on by yourself once this is settled."
        }
    };
    Ok(json!({ "id": said.id, "state": said.state, "note": note }))
}

/// What a tool's answer says besides, when there is something new for this turn. None of it is in
/// here: what others wrote can be erased, and this answer stays with another call.
pub async fn hint(store: &StorePool, turn: PhysicalSessionId, answer: &mut Value) {
    let news = store.team_news(turn, false).await;
    if let (Ok(Some(_)), Some(answer)) = (news, answer.as_object_mut()) {
        answer.insert(
            "from_others".into(),
            json!("there is something new for you from other agents; read it with `sei_team` before you decide what comes next"),
        );
    }
}

/// How it is given at the start of a turn.
pub fn news(news: &Value) -> String {
    format!(
        "<from-other-agents>\n{}\n</from-other-agents>",
        news.to_string().replace('<', "\\u003c")
    )
}

/// The user lets agents talk to each other, takes that back, or looks at it.
pub async fn command(store: &StorePool, method: &str, params: &Value) -> Result<Value, SeiError> {
    use sei_types::store::TalkBetween;
    // With `look` it only says what would change.
    let really = params["look"] != true;
    let id = |name: &str| params[name].as_str().unwrap_or_default().to_owned();
    let project = |name: &str| {
        let id = id(name).parse();
        id.map_err(|_| error(ErrorCode::InvalidParams, "name each project by its full ID"))
    };
    match method {
        "talk.allow" => {
            let between = match params["goal_id"].is_null() {
                true => TalkBetween::Projects(project("project_id")?, project("other")?),
                false => TalkBetween::Goal(
                    id("goal_id")
                        .parse()
                        .map_err(|_| invalid("name the Goal by its full ID"))?,
                ),
            };
            Ok(json!(store.let_talk(between, really).await?))
        }
        "talk.end" => {
            let messages = store.end_talk(&id("grant_id"), really).await?;
            Ok(json!({ "messages": messages }))
        }
        _ => {
            let project = match params["project_id"].is_null() {
                true => None,
                false => Some(project("project_id")?),
            };
            let (allowed, messages) = store.talks(project).await?;
            Ok(json!({ "allowed": allowed, "messages": messages }))
        }
    }
}
