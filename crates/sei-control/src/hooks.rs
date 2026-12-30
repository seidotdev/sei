//! What GitHub and other services post when something happened: whether it is really theirs, and
//! what it says in Sei's terms. Nothing in it is read before its signature was checked.
use data_encoding::{BASE64, HEXLOWER_PERMISSIVE};
use hyper::HeaderMap;
use ring::hmac;
use sei_types::{sanitize::canonical_content_sha256, store::ChannelEvent};
use serde_json::Value;

/// How far the clock of the sender may be off, in seconds. An older notice is a repeated one.
const SKEW: i64 = 300;

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    let value = headers.get(name).and_then(|value| value.to_str().ok());
    value.unwrap_or_default()
}

/// Whether whoever knows `secret` sent exactly this. `now` is in seconds.
pub(crate) fn signed(kind: &str, headers: &HeaderMap, body: &[u8], secret: &str, now: i64) -> bool {
    let fits = |key: &[u8], text: &[u8], signature: &[u8]| {
        hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, key), text, signature).is_ok()
    };
    if kind == "github" {
        let given = header(headers, "x-hub-signature-256").strip_prefix("sha256=");
        let given = given.and_then(|hex| HEXLOWER_PERMISSIVE.decode(hex.as_bytes()).ok());
        return given.is_some_and(|given| fits(secret.as_bytes(), body, &given));
    }
    let (id, at) = (
        header(headers, "webhook-id"),
        header(headers, "webhook-timestamp"),
    );
    if id.is_empty()
        || !at
            .parse::<i64>()
            .is_ok_and(|at| now.abs_diff(at) <= SKEW as u64)
    {
        return false;
    }
    let key = secret
        .strip_prefix("whsec_")
        .map(|key| BASE64.decode(key.as_bytes()));
    let key = match key {
        None => secret.as_bytes().to_vec(),
        Some(Ok(key)) => key,
        Some(Err(_)) => return false,
    };
    let text = [id.as_bytes(), b".", at.as_bytes(), b".", body].concat();
    header(headers, "webhook-signature")
        .split(' ')
        .filter_map(|one| BASE64.decode(one.strip_prefix("v1,")?.as_bytes()).ok())
        .any(|given| fits(&key, &text, &given))
}

/// What happened, if that is something a Task could be there for.
pub(crate) fn read(
    kind: &str,
    headers: &HeaderMap,
    body: Value,
    at: String,
) -> Option<ChannelEvent> {
    match kind {
        "github" => github(
            header(headers, "x-github-event"),
            header(headers, "x-github-delivery"),
            body,
            at,
        ),
        _ => {
            let id = header(headers, "webhook-id").to_owned();
            let kind = body["type"].as_str().unwrap_or("event").to_owned();
            Some(ChannelEvent {
                delivery: id.clone(),
                key: id,
                kind,
                thread: "webhook".into(),
                // Whoever has the secret is the only sender there is.
                sender: "service".into(),
                inside: true,
                title: body.get("data").unwrap_or(&body).to_string(),
                link: String::new(),
                said: None,
                pushed: None,
                result: None,
                happened: None,
                at,
                body,
            })
        }
    }
}

/// `owner/name`, and nothing that would lead elsewhere in an address.
fn repository(name: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    name.split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

fn github(event: &str, delivery: &str, body: Value, at: String) -> Option<ChannelEvent> {
    let text = |at: &str| body.pointer(at).and_then(Value::as_str);
    let there = |at: &str| body.pointer(at).is_some_and(|value| !value.is_null());
    let repo = text("/repository/full_name").filter(|name| repository(name))?;
    let sender = text("/sender/login")?;
    let kind = match text("/action") {
        Some(action) => format!("{event}.{action}"),
        None => event.to_owned(),
    };
    let number = [
        "/pull_request/number",
        "/issue/number",
        "/check_run/pull_requests/0/number",
        "/check_suite/pull_requests/0/number",
        "/workflow_run/pull_requests/0/number",
    ]
    .into_iter()
    .find_map(|at| body.pointer(at)?.as_u64());
    // Code of a fork is anybody's. GitHub names no branch for a check of it, and a comment does
    // not say whose code it is about.
    let ours = |at: &str| text(at).is_some_and(|name| name.eq_ignore_ascii_case(repo));
    let fork = (there("/pull_request") && !ours("/pull_request/head/repo/full_name"))
        || (there("/workflow_run") && !ours("/workflow_run/head_repository/full_name"))
        || (there("/check_run") && !there("/check_run/check_suite/head_branch"))
        || (there("/check_suite") && !there("/check_suite/head_branch"))
        || there("/issue/pull_request");
    let written = ["pull_request", "issue", "comment", "review"]
        .into_iter()
        .all(|what| {
            let by = text(&format!("/{what}/user/login"));
            let role = text(&format!("/{what}/author_association"));
            !there(&format!("/{what}"))
                || by == Some(sender)
                || matches!(role, Some("OWNER" | "MEMBER" | "COLLABORATOR"))
        });
    let first = |all: &[&str]| {
        all.iter()
            .find_map(|at| text(at))
            .unwrap_or_default()
            .to_owned()
    };
    let mut title = first(&[
        "/pull_request/title",
        "/issue/title",
        "/check_run/name",
        "/check_suite/head_branch",
        "/workflow_run/name",
        "/head_commit/message",
        "/ref",
    ]);
    let result = first(&[
        "/check_run/conclusion",
        "/check_suite/conclusion",
        "/workflow_run/conclusion",
    ]);
    // Only now can it be told whether a pull request that was closed was merged.
    let merged = (kind == "pull_request.closed").then(|| body.pointer("/pull_request/merged"));
    let how = match merged.flatten().and_then(Value::as_bool) {
        Some(true) => Some("merged".to_owned()),
        Some(false) => Some("not_merged".to_owned()),
        None => Some(result.clone()).filter(|result| !result.is_empty()),
    };
    let ended = kind == "pull_request.closed" || kind.ends_with(".completed");
    let happened = first(&[
        "/check_run/completed_at",
        "/check_suite/updated_at",
        "/workflow_run/updated_at",
        "/pull_request/merged_at",
        "/pull_request/closed_at",
    ]);
    // One of the future is no time that it happened at.
    let happened = (happened.parse::<jiff::Timestamp>().ok())
        .map(|at| format!("{at:.3}"))
        .filter(|happened| ended && *happened <= at);
    if !result.is_empty() {
        title = format!("{title}: {result}");
    }
    let link = first(&[
        "/comment/html_url",
        "/review/html_url",
        "/pull_request/html_url",
        "/issue/html_url",
        "/check_run/html_url",
        "/workflow_run/html_url",
        "/compare",
    ]);
    // Two subscriptions tell of one event in the same words, but for what is about themselves.
    let mut same = body.clone();
    for own in [
        "installation",
        "organization",
        "enterprise",
        "hook",
        "hook_id",
    ] {
        same.as_object_mut()?.remove(own);
    }
    let pushed = match kind.as_str() {
        "pull_request.synchronize" => text("/pull_request/head/sha"),
        "push" => text("/after"),
        _ => None,
    };
    Some(ChannelEvent {
        delivery: delivery.to_owned(),
        key: format!("{kind}:{}", canonical_content_sha256(&same).ok()?),
        thread: number.map_or_else(|| repo.to_owned(), |n| format!("{repo}#{n}")),
        sender: sender.to_owned(),
        inside: !fork && written,
        title,
        link,
        said: ["/comment/body", "/review/body"]
            .into_iter()
            .find_map(text)
            .map(Into::into),
        pushed: pushed.map(Into::into),
        result: how,
        happened,
        at,
        kind,
        body,
    })
    .filter(|event| !event.delivery.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn headers(all: &[(&'static str, &str)]) -> HeaderMap {
        all.iter()
            .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
            .collect()
    }

    #[test]
    fn only_the_right_signature_over_exactly_this_body_counts() {
        // The example in GitHub's documentation, and the one in the Standard Webhooks specification.
        let given = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        let github = |body: &str, given: &str, secret: &str| {
            signed(
                "github",
                &headers(&[("x-hub-signature-256", given)]),
                body.as_bytes(),
                secret,
                0,
            )
        };
        let secret = "It's a Secret to Everybody";
        assert!(github("Hello, World!", given, secret));
        assert!(
            !github("Hello, World?", given, secret) && !github("Hello, World!", given, "other")
        );
        assert!(
            !github("Hello, World!", "", secret) && !github("Hello, World!", "sha256=", secret)
        );
        assert!(!github("Hello, World!", &given[7..], secret));

        let secret = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
        let (at, body) = (1_614_265_330, r#"{"test": 2432232314}"#);
        let service = |id: &str, now: i64, signature: &str| {
            let all = [
                ("webhook-id", id),
                ("webhook-timestamp", "1614265330"),
                ("webhook-signature", signature),
            ];
            signed("webhook", &headers(&all), body.as_bytes(), secret, now)
        };
        let id = "msg_p5jXN8AQM9LWM0D4loKWxJek";
        let right = "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=";
        assert!(service(id, at, right) && service(id, at + 300, &format!("v1,AAAA {right}")));
        assert!(!service(id, at + 301, right) && !service(id, at - 301, right));
        assert!(
            !service("msg_other", at, right)
                && !service(id, at, &right[3..])
                && !service("", at, right)
        );
    }

    #[test]
    fn code_and_words_of_strangers_are_told_apart() {
        let read = |event: &str, body: &Value| {
            super::read(
                "github",
                &headers(&[("x-github-event", event), ("x-github-delivery", "d1")]),
                body.clone(),
                "now".into(),
            )
        };
        let ours = json!({ "full_name": "acme/api" });
        let pull = |head: &str, by: &str, role: &str| {
            json!({ "action": "synchronize", "repository": ours, "sender": { "login": "ann" }, "organization": { "id": 1 },
                "pull_request": { "number": 42, "title": "Fix", "user": { "login": by }, "author_association": role,
                    "head": { "sha": "abc", "repo": { "full_name": head } } } })
        };
        let new = read("pull_request", &pull("acme/api", "ann", "NONE")).unwrap();
        assert_eq!(
            (new.kind.as_str(), new.thread.as_str()),
            ("pull_request.synchronize", "acme/api#42")
        );
        assert_eq!((new.inside, new.pushed.as_deref()), (true, Some("abc")));
        let mut other = pull("acme/api", "ann", "NONE");
        other["organization"] = Value::Null;
        assert_eq!(read("pull_request", &other).unwrap().key, new.key);
        other["pull_request"]["head"]["sha"] = json!("def");
        assert_ne!(read("pull_request", &other).unwrap().key, new.key);
        let inside = |event: &str, body: &Value| read(event, body).unwrap().inside;
        assert!(inside("pull_request", &pull("acme/api", "bob", "MEMBER")));
        assert!(!inside("pull_request", &pull("eve/api", "ann", "OWNER")));
        assert!(!inside(
            "pull_request",
            &pull("acme/api", "eve", "CONTRIBUTOR")
        ));
        other["pull_request"]["head"]["repo"] = Value::Null;
        assert!(!inside("pull_request", &other));

        let with = |more: Value| {
            let mut body = json!({ "repository": ours, "sender": { "login": "ann" } });
            body.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            body
        };
        assert!(inside("push", &with(json!({ "ref": "refs/heads/main" }))));
        let check = |branch: Value| {
            with(
                json!({ "check_run": { "name": "test", "conclusion": "failure",
            "check_suite": { "head_branch": branch } } }),
            )
        };
        assert!(
            inside("check_run", &check(json!("main"))) && !inside("check_run", &check(Value::Null))
        );
        assert_eq!(
            read("check_run", &check(json!("main"))).unwrap().title,
            "test: failure"
        );
        let issue = |more: Value| {
            with(
                json!({ "issue": { "number": 1, "user": { "login": "ann" }, "pull_request": more },
            "comment": { "body": "Hi", "user": { "login": "ann" } } }),
            )
        };
        assert!(
            inside("issue_comment", &issue(Value::Null))
                && !inside("issue_comment", &issue(json!({})))
        );
        for name in ["../x", "acme/..", "acme", "acme/a/b", "acme/a?b"] {
            assert!(
                read(
                    "push",
                    &with(json!({ "repository": { "full_name": name } }))
                )
                .is_none()
            );
        }
    }
}
