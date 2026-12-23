//! What Telegram, Slack and GitHub say, in Sei's terms: a message to take in, and what became of one of
//! ours. What they say for certain is told apart from everything else, which stays unknown.
use sei_types::store::{Incoming, PartFact};
use serde_json::{Value, json};

/// How long to wait when a service wants that, but does not say how long.
const LATER: u32 = 30;

fn at(seconds: i64) -> String {
    jiff::Timestamp::from_second(seconds)
        .map_or_else(|_| "an unknown time".into(), |t| t.to_string())
}

/// A message with text that a person wrote. An update is anything that happened.
pub(crate) fn telegram(update: &Value) -> Option<Incoming> {
    let id = update["update_id"].as_i64()?;
    let (message, chat) = (&update["message"], &update["message"]["chat"]);
    let from = &message["from"];
    let text = message["text"].as_str().or(message["caption"].as_str())?;
    if from["is_bot"] != false {
        return None;
    }
    let chat_id = chat["id"].as_i64()?;
    let topic = message["message_thread_id"].as_i64();
    let topic = topic.filter(|_| message["is_topic_message"] == true);
    let names = ["first_name", "last_name"].map(|name| from[name].as_str().unwrap_or_default());
    Some(Incoming {
        delivery: id.to_string(),
        cursor: Some((id + 1).to_string()),
        thread: topic.map_or_else(|| chat_id.to_string(), |topic| format!("{chat_id}:{topic}")),
        place: chat["title"].as_str().unwrap_or("a private chat").into(),
        sender: from["id"].as_i64()?.to_string(),
        sender_name: names.join(" ").trim().into(),
        text: text.into(),
        at: at(message["date"].as_i64().unwrap_or(-1)),
    })
}

/// The same for what Slack hands over. It tells of one message more than once if that mentions
/// the bot, so the message itself is what counts, and not the event.
pub(crate) fn slack(envelope: &Value) -> Option<Incoming> {
    let event = &envelope["payload"]["event"];
    let said = |name: &str| event[name].as_str();
    let shared = matches!(
        said("subtype"),
        None | Some("file_share" | "thread_broadcast")
    );
    if !matches!(said("type")?, "message" | "app_mention") || !shared || !event["bot_id"].is_null()
    {
        return None;
    }
    let (channel, user, ts) = (said("channel")?, said("user")?, said("ts")?);
    let direct = channel.starts_with('D');
    let thread = said("thread_ts").or((!direct).then_some(ts));
    let plain = |text: &str| (text.replace("&lt;", "<").replace("&gt;", ">")).replace("&amp;", "&");
    Some(Incoming {
        delivery: format!("{channel}:{ts}"),
        cursor: None,
        thread: thread.map_or_else(|| channel.into(), |thread| format!("{channel}:{thread}")),
        place: match direct {
            true => "a direct message".into(),
            false => format!("channel {channel}"),
        },
        sender: user.into(),
        sender_name: user.into(),
        text: plain(said("text")?),
        at: at(ts
            .split('.')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(-1)),
    })
}

/// The method and its parameters that send `text` to a thread.
pub(crate) fn sending(kind: &str, thread: &str, text: &str) -> (String, Value) {
    if kind == "github" {
        let thread = thread.replace('#', "/issues/");
        return (format!("repos/{thread}/comments"), json!({ "body": text }));
    }
    let (place, thread) = match thread.split_once(':') {
        Some((place, thread)) => (place, Some(thread)),
        None => (thread, None),
    };
    if kind == "telegram" {
        let topic = thread.and_then(|topic| topic.parse::<i64>().ok());
        let mut params = json!({ "chat_id": place, "text": text });
        if let Some(topic) = topic {
            params["message_thread_id"] = json!(topic);
        }
        return ("sendMessage".into(), params);
    }
    // Unmarked, a text could call everybody in the channel.
    let text = (text.replace('&', "&amp;").replace('<', "&lt;")).replace('>', "&gt;");
    let mut params = json!({ "channel": place, "text": text });
    if let Some(thread) = thread {
        params["thread_ts"] = json!(thread);
    }
    ("chat.postMessage".into(), params)
}

/// What an answer means. `later` is what its header says about when to ask again.
pub(crate) fn became(kind: &str, status: u16, later: Option<u32>, answer: &Value) -> PartFact {
    let why = |name: &str| {
        answer[name]
            .as_str()
            .unwrap_or("it did not say why")
            .to_owned()
    };
    match (kind, status) {
        (_, 429) => {
            let named = answer["parameters"]["retry_after"].as_u64();
            let named = named.and_then(|seconds| u32::try_from(seconds).ok());
            PartFact::Later(named.or(later).unwrap_or(LATER).clamp(1, 24 * 3600))
        }
        ("github", 201) => PartFact::Sent(answer["id"].to_string()),
        ("github", 403) if later.is_some() => PartFact::Later(later.unwrap_or(LATER)),
        ("github", 400..=499) if answer["message"].is_string() => PartFact::Refused(why("message")),
        ("telegram", 200) if answer["ok"] == true => {
            PartFact::Sent(answer["result"]["message_id"].to_string())
        }
        ("telegram", 400..=499) if answer["ok"] == false => PartFact::Refused(why("description")),
        ("slack", 200) if answer["ok"] == true => PartFact::Sent(why("ts")),
        ("slack", 200) if answer["ok"] == false => match why("error").as_str() {
            "ratelimited" | "rate_limited" => PartFact::Later(later.unwrap_or(LATER)),
            // It may have been done all the same.
            "internal_error" | "fatal_error" | "request_timeout" | "service_unavailable" => {
                PartFact::Unknown(why("error"))
            }
            _ => PartFact::Refused(why("error")),
        },
        _ => PartFact::Unknown(format!("the service answered {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_a_person_wrote_is_a_message_and_it_is_the_same_one_each_time() {
        let mut update = json!({ "update_id": 7, "message": { "message_id": 1, "date": 1_800_000_000,
            "from": { "id": 42, "is_bot": false, "first_name": "Ann" }, "text": "Hello?",
            "chat": { "id": -100, "title": "Team" }, "message_thread_id": 5, "is_topic_message": true } });
        let new = telegram(&update).unwrap();
        assert_eq!((new.thread.as_str(), new.sender.as_str()), ("-100:5", "42"));
        assert_eq!(
            (new.delivery.as_str(), new.cursor.as_deref()),
            ("7", Some("8"))
        );
        assert_eq!(
            (new.sender_name.as_str(), new.at.as_str()),
            ("Ann", "2027-01-15T08:00:00Z")
        );
        let (method, params) = sending("telegram", &new.thread, "Hi");
        assert_eq!(method, "sendMessage");
        assert_eq!(
            params,
            json!({ "chat_id": "-100", "text": "Hi", "message_thread_id": 5 })
        );
        update["message"]["from"]["is_bot"] = json!(true);
        assert!(telegram(&update).is_none());
        assert!(
            telegram(
                &json!({ "update_id": 8, "message": { "from": { "id": 1, "is_bot": false } } })
            )
            .is_none()
        );

        let event = |more: Value| {
            let mut event = json!({ "type": "message", "channel": "C1", "user": "U1", "ts": "1800000000.0001",
                "text": "a &lt;b&gt; &amp;amp;" });
            event
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            slack(&json!({ "payload": { "event": event } }))
        };
        let new = event(json!({})).unwrap();
        assert_eq!(
            (new.thread.as_str(), new.text.as_str()),
            ("C1:1800000000.0001", "a <b> &amp;")
        );
        let again = event(json!({ "type": "app_mention" })).unwrap();
        assert_eq!(again.delivery, new.delivery);
        assert_eq!(
            event(json!({ "thread_ts": "9.1" })).unwrap().thread,
            "C1:9.1"
        );
        assert_eq!(event(json!({ "channel": "D1" })).unwrap().thread, "D1");
        for other in [
            json!({ "bot_id": "B1" }),
            json!({ "subtype": "message_changed" }),
            json!({ "type": "reaction_added" }),
        ] {
            assert!(event(other).is_none());
        }
        let (_, params) = sending("slack", "C1:9.1", "<!channel> & you");
        assert_eq!(params["text"], "&lt;!channel&gt; &amp; you");
        assert_eq!(params["thread_ts"], "9.1");
    }

    #[test]
    fn only_a_clear_no_counts_as_not_sent() {
        let telegram = |status, answer| became("telegram", status, None, &answer);
        let slack = |status, answer| became("slack", status, Some(9), &answer);
        let unknown = |fact| matches!(fact, PartFact::Unknown(_));
        assert_eq!(
            telegram(200, json!({ "ok": true, "result": { "message_id": 3 } })),
            PartFact::Sent("3".into())
        );
        assert_eq!(
            telegram(
                429,
                json!({ "ok": false, "parameters": { "retry_after": 7 } })
            ),
            PartFact::Later(7)
        );
        assert_eq!(
            telegram(403, json!({ "ok": false, "description": "blocked" })),
            PartFact::Refused("blocked".into())
        );
        assert!(unknown(telegram(502, json!(null))) && unknown(telegram(404, json!(null))));
        assert_eq!(
            slack(200, json!({ "ok": true, "ts": "1.2" })),
            PartFact::Sent("1.2".into())
        );
        assert_eq!(slack(429, json!(null)), PartFact::Later(9));
        assert_eq!(
            slack(200, json!({ "ok": false, "error": "not_in_channel" })),
            PartFact::Refused("not_in_channel".into())
        );
        assert!(unknown(slack(
            200,
            json!({ "ok": false, "error": "internal_error" })
        )));
        let github = |status, later, answer| became("github", status, later, &answer);
        assert_eq!(
            github(201, None, json!({ "id": 5 })),
            PartFact::Sent("5".into())
        );
        assert_eq!(
            github(403, Some(60), json!({ "message": "slow down" })),
            PartFact::Later(60)
        );
        assert_eq!(
            github(404, None, json!({ "message": "Not Found" })),
            PartFact::Refused("Not Found".into())
        );
        assert!(
            unknown(github(502, None, json!({ "message": "" })))
                && unknown(github(404, None, json!(null)))
        );
        assert_eq!(
            sending("github", "acme/api#42", "Hi").0,
            "repos/acme/api/issues/42/comments"
        );
        assert!(unknown(slack(200, json!(null))) && unknown(slack(500, json!({ "ok": false }))));
    }
}
