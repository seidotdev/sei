//! What Telegram, Slack, Discord, Lark and GitHub say, in Sei's terms: a message to take in, and what became of one of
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

/// The same for what Discord hands over. `me` is the bot, which has to be named in a channel with
/// others. A thread there is a channel of its own.
pub(crate) fn discord(message: &Value, me: &str) -> Option<Incoming> {
    let said = |of: &Value| {
        of.as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    // It becomes part of an address.
    let id = |of: &Value| said(of).filter(|id| id.bytes().all(|b| b.is_ascii_digit()));
    let from = &message["author"];
    // The rest is what Discord itself says, such as that somebody joined.
    let by_a_person = from["bot"] != true && message["webhook_id"].is_null();
    if !by_a_person || !matches!(message["type"].as_u64(), Some(0 | 19)) {
        return None;
    }
    let shared = !message["guild_id"].is_null();
    let mut named = message["mentions"].as_array().into_iter().flatten();
    if shared && !named.any(|one| one["id"] == me) {
        return None;
    }
    let channel = id(&message["channel_id"])?;
    let sent = message["timestamp"].as_str().unwrap_or_default();
    Some(Incoming {
        delivery: id(&message["id"])?,
        cursor: None,
        place: match shared {
            true => format!("channel {channel}"),
            false => "a direct message".into(),
        },
        thread: channel,
        sender: id(&from["id"])?,
        sender_name: said(&from["global_name"]).or(said(&from["username"]))?,
        text: said(&message["content"])?,
        at: (sent.parse::<jiff::Timestamp>()).map_or(at(-1), |sent| sent.to_string()),
    })
}

/// The same for what Lark hands over.
pub(crate) fn lark(told: &Value, me: &str) -> Option<Incoming> {
    let (from, message) = (&told["event"]["sender"], &told["event"]["message"]);
    let said = |of: &Value| {
        of.as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    if told["header"]["event_type"] != "im.message.receive_v1" || from["sender_type"] != "user" {
        return None;
    }
    let shared = message["chat_type"] != "p2p";
    let named = message["mentions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if shared && !named.iter().any(|one| one["id"]["open_id"] == me) {
        return None;
    }
    let content: Value = serde_json::from_str(message["content"].as_str()?).ok()?;
    let mut text = match message["message_type"].as_str()? {
        "text" => said(&content["text"])?,
        // Paragraphs of pieces, of which some are text.
        "post" => {
            let piece = |piece: &Value| said(&piece["text"]).or(said(&piece["user_name"]));
            let lines = content["content"].as_array()?.iter();
            let lines = lines.map(|line| {
                line.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(piece)
                    .collect()
            });
            said(&content["title"])
                .into_iter()
                .chain(lines)
                .collect::<Vec<String>>()
                .join("\n")
        }
        _ => return None,
    };
    // The tenth has the name of the first in its own.
    for one in named.iter().rev() {
        if let (Some(key), Some(name)) = (said(&one["key"]), said(&one["name"])) {
            text = text.replace(&key, &format!("@{name}"));
        }
    }
    let chat = said(&message["chat_id"])?;
    let sender = said(&from["sender_id"]["open_id"])?;
    let sent = message["create_time"]
        .as_str()
        .and_then(|ms| ms.parse::<i64>().ok());
    Some(Incoming {
        delivery: said(&message["message_id"])?,
        cursor: None,
        place: match shared {
            true => format!("group {chat}"),
            false => "a private chat".into(),
        },
        thread: chat,
        sender_name: sender.clone(),
        sender,
        text: Some(text).filter(|text| !text.trim().is_empty())?,
        at: at(sent.map_or(-1, |ms| ms / 1000)),
    })
}

/// The method and its parameters that send `text` to a thread.
pub(crate) fn sending(kind: &str, thread: &str, text: &str) -> (String, Value) {
    if kind == "github" {
        let thread = thread.replace('#', "/issues/");
        return (format!("repos/{thread}/comments"), json!({ "body": text }));
    }
    if kind == "discord" {
        // Without this, a text could call everybody in the channel.
        let params = json!({ "content": text, "allowed_mentions": { "parse": [] } });
        return (format!("channels/{thread}/messages"), params);
    }
    if kind == "lark" {
        // It would call everybody as well, and there is no way to say that it is only text.
        let text = text.replace("<at", "<\u{200b}at");
        let params = json!({ "receive_id": thread, "msg_type": "text", "content": json!({ "text": text }).to_string() });
        let method = "open-apis/im/v1/messages?receive_id_type=chat_id";
        return (method.into(), params);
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
            let named = answer["parameters"]["retry_after"].as_f64();
            let named = named.or(answer["retry_after"].as_f64());
            // Discord says it to the millisecond. What is too much for this ends at the most of it.
            let named = named.map(|seconds| seconds.ceil() as u32);
            PartFact::Later(named.or(later).unwrap_or(LATER).clamp(1, 24 * 3600))
        }
        ("github", 201) => PartFact::Sent(answer["id"].to_string()),
        ("github", 403) if later.is_some() => PartFact::Later(later.unwrap_or(LATER)),
        ("github", 400..=499) if answer["message"].is_string() => PartFact::Refused(why("message")),
        ("telegram", 200) if answer["ok"] == true => {
            PartFact::Sent(answer["result"]["message_id"].to_string())
        }
        ("telegram", 400..=499) if answer["ok"] == false => PartFact::Refused(why("description")),
        ("discord", 200) if answer["id"].is_string() => PartFact::Sent(why("id")),
        ("discord", 400..=499) if answer["message"].is_string() => {
            PartFact::Refused(why("message"))
        }
        ("lark", 200..=499) => match answer["code"].as_i64() {
            Some(0) if status == 200 => PartFact::Sent(
                answer["data"]["message_id"]
                    .as_str()
                    .unwrap_or("sent")
                    .into(),
            ),
            // Too much at once, or a token that ended: nothing was sent.
            Some(99_991_400 | 230_020) => PartFact::Later(later.unwrap_or(LATER)),
            Some(99_991_661 | 99_991_663 | 99_991_664 | 99_991_668 | 99_991_671) => {
                PartFact::Later(1)
            }
            // It is on its way, or something went wrong there.
            None | Some(0 | 1 | 230_049 | 99_991_403) => PartFact::Unknown(why("msg")),
            Some(_) => PartFact::Refused(why("msg")),
        },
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
    fn in_a_channel_with_others_the_bot_has_to_be_named() {
        let with = |mut of: Value, more: Value| {
            let more = more.as_object().unwrap().clone();
            of.as_object_mut().unwrap().extend(more);
            of
        };
        let said = json!({ "id": "11", "channel_id": "7", "type": 0, "content": "Hello?",
            "timestamp": "2027-01-15T08:00:00.250000+00:00",
            "author": { "id": "42", "username": "ann", "global_name": "Ann" } });
        let direct = discord(&said, "9").unwrap();
        assert_eq!(
            (direct.delivery.as_str(), direct.thread.as_str()),
            ("11", "7")
        );
        assert_eq!(
            (direct.sender.as_str(), direct.sender_name.as_str()),
            ("42", "Ann")
        );
        assert_eq!(direct.at, "2027-01-15T08:00:00.25Z");
        let shared = with(
            said.clone(),
            json!({ "guild_id": "5", "mentions": [{ "id": "8" }] }),
        );
        assert!(discord(&shared, "9").is_none());
        let named = with(
            shared,
            json!({ "mentions": [{ "id": "8" }, { "id": "9" }] }),
        );
        assert_eq!(discord(&named, "9").unwrap().place, "channel 7");
        for other in [
            json!({ "author": { "id": "9", "username": "bot", "bot": true } }),
            json!({ "webhook_id": "3" }),
            json!({ "type": 7 }),
            json!({ "content": "" }),
            json!({ "channel_id": "7/../8" }),
        ] {
            assert!(discord(&with(said.clone(), other), "9").is_none());
        }
        let (method, params) = sending("discord", "7", "@everyone");
        assert_eq!(method, "channels/7/messages");
        assert_eq!(params["allowed_mentions"], json!({ "parse": [] }));

        let told = |from: &str, message: Value| {
            let said = json!({ "message_id": "om_1", "chat_id": "oc_1", "chat_type": "p2p",
                "message_type": "text", "create_time": "1800000000250", "content": "{\"text\":\"Hello?\"}" });
            lark(
                &json!({ "header": { "event_type": "im.message.receive_v1" },
                    "event": { "sender": { "sender_type": from, "sender_id": { "open_id": "ou_1" } },
                        "message": with(said, message) } }),
                "ou_me",
            )
        };
        let direct = told("user", json!({})).unwrap();
        assert_eq!(
            (direct.delivery.as_str(), direct.thread.as_str()),
            ("om_1", "oc_1")
        );
        assert_eq!(
            (direct.sender.as_str(), direct.text.as_str()),
            ("ou_1", "Hello?")
        );
        assert_eq!(direct.at, "2027-01-15T08:00:00Z");
        assert!(told("app", json!({})).is_none());
        assert!(told("user", json!({ "message_type": "image" })).is_none());
        let mut names: Vec<_> = (1..=10)
            .map(|n| json!({ "key": format!("@_user_{n}"), "name": format!("N{n}!"), "id": { "open_id": format!("ou_{n}") } }))
            .collect();
        let group = |names: &[Value]| {
            told(
                "user",
                json!({ "chat_type": "group", "mentions": names,
                "message_type": "post", "content": json!({ "title": "Plan", "content": [
                    [{ "tag": "at", "user_name": "Me" }, { "tag": "text", "text": " ask @_user_10" }],
                    [{ "tag": "img" }, { "tag": "a", "text": "here" }] ] }).to_string() }),
            )
        };
        assert!(group(&names).is_none());
        names[3]["id"]["open_id"] = json!("ou_me");
        assert_eq!(group(&names).unwrap().text, "Plan\nMe ask @N10!\nhere");
        let (_, params) = sending("lark", "oc_1", "<at user_id=\"all\">x</at> <b>");
        assert_eq!(params["receive_id"], "oc_1");
        let text: Value = serde_json::from_str(params["content"].as_str().unwrap()).unwrap();
        assert_eq!(text["text"], "<\u{200b}at user_id=\"all\">x</at> <b>");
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
        let discord = |status, answer| became("discord", status, None, &answer);
        assert_eq!(
            discord(200, json!({ "id": "12" })),
            PartFact::Sent("12".into())
        );
        assert_eq!(
            discord(429, json!({ "retry_after": 1.2 })),
            PartFact::Later(2)
        );
        assert_eq!(
            discord(403, json!({ "message": "Missing Access", "code": 50001 })),
            PartFact::Refused("Missing Access".into())
        );
        assert!(unknown(discord(200, json!(null))) && unknown(discord(503, json!(null))));
        let lark = |status, answer| became("lark", status, None, &answer);
        assert_eq!(
            lark(200, json!({ "code": 0, "data": { "message_id": "om_2" } })),
            PartFact::Sent("om_2".into())
        );
        for (code, later) in [(99_991_400, LATER), (99_991_663, 1)] {
            assert_eq!(
                lark(400, json!({ "code": code, "msg": "" })),
                PartFact::Later(later)
            );
        }
        assert_eq!(
            lark(400, json!({ "code": 230_002, "msg": "not in the chat" })),
            PartFact::Refused("not in the chat".into())
        );
        for (status, answer) in [
            (200, json!({ "code": 230_049, "msg": "" })),
            (200, json!(null)),
            (400, json!({ "code": 0 })),
            (502, json!({ "code": 230_002 })),
        ] {
            assert!(unknown(lark(status, answer)));
        }
        assert_eq!(
            sending("github", "acme/api#42", "Hi").0,
            "repos/acme/api/issues/42/comments"
        );
        assert!(unknown(slack(200, json!(null))) && unknown(slack(500, json!({ "ok": false }))));
    }
}
