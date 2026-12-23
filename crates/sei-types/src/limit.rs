//! What a model's service says when an account may not go on: for a moment, or until somebody pays
//! or a longer time is over. Gateways pack that into errors of their own, so it is looked for
//! inside those as well.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// An account, or one model of it, is at a limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reached {
    /// The plan, balance or spending limit is used up. Asking again does not help.
    pub hard: bool,
    /// When it is over, in seconds since 1970, if that was said.
    pub until: Option<i64>,
    /// It holds for every model of the account.
    pub whole: bool,
}

/// How much of a period's allowance is used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    /// As the vendor calls it, or how long it is.
    pub name: String,
    pub used_percent: u32,
    /// When it starts again, in seconds since 1970.
    pub until: i64,
    /// Only for models with this in their name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Codes and types that say a limit will not go away by waiting a moment.
const HARD: [&str; 9] = [
    "insufficient_quota",
    "organization_usage_limit_exceeded",
    "usage_limit_reached",
    "usage_limit_exceeded",
    "usage_not_included",
    "credit_balance_exhausted",
    "billing_error",
    "billing_hard_limit_reached",
    "spend_limit_reached",
];
const SOON: [&str; 6] = [
    "rate_limit_exceeded",
    "rate_limit_error",
    "too_many_requests",
    "resource_exhausted",
    "model_cooldown",
    "slow_down",
];
/// What Anthropic says in an error that has no type of its own.
const SAID: [&str; 2] = [
    "credit balance is too low",
    "reached your specified api usage limits",
];
/// How deep errors in errors are read.
const DEEP: u8 = 8;

#[derive(Default)]
struct Found {
    hard: bool,
    soon: bool,
    until: Option<i64>,
}

/// Read a refusal: its status, headers and body. `None` when it is about something else.
pub fn refusal<'a>(
    status: u16,
    header: impl Fn(&str) -> Option<&'a str>,
    body: &[u8],
    now: i64,
) -> Option<Reached> {
    if status < 400 {
        return None;
    }
    let mut found = Found::default();
    text(&String::from_utf8_lossy(body), now, DEEP, &mut found);
    let after = header("retry-after").and_then(|after| {
        let date = || {
            time::OffsetDateTime::parse(after, &time::format_description::well_known::Rfc2822).ok()
        };
        let seconds = after.trim().parse::<f64>().ok().filter(|s| s.is_finite());
        (seconds.map(|s| now.saturating_add(s.ceil() as i64)))
            .or_else(|| date().map(|at| at.unix_timestamp()))
    });
    let reset =
        header("anthropic-ratelimit-unified-reset").and_then(|at| at.trim().parse::<i64>().ok());
    let limited = matches!(status, 402 | 429) || found.hard || found.soon;
    let hard = found.hard
        || status == 402
        || (status == 429 && header("x-should-retry") == Some("false") && after.is_none());
    limited.then(|| Reached {
        hard,
        until: found.until.max(after).or(reset).filter(|at| *at > now),
        whole: hard,
    })
}

/// Read how somebody tells of a refusal, as in `API Error: 429 {"error":…}`.
pub fn told(message: &str, now: i64) -> Option<Reached> {
    let mut found = Found::default();
    text(message, now, DEEP, &mut found);
    (found.hard || found.soon).then_some(Reached {
        hard: found.hard,
        until: found.until.filter(|at| *at > now),
        whole: found.hard,
    })
}

fn text(said: &str, now: i64, deep: u8, found: &mut Found) {
    let plain = said.to_ascii_lowercase();
    found.hard |= SAID.iter().any(|phrase| plain.contains(phrase));
    if deep == 0 {
        return;
    }
    // The error may come after some words, and more words after it.
    let Some(start) = said.find(['{', '[']) else {
        return;
    };
    let mut inner = serde_json::Deserializer::from_str(&said[start..]).into_iter::<Value>();
    if let Some(Ok(inner)) = inner.next() {
        value(&inner, now, deep - 1, found);
    }
}

fn value(all: &Value, now: i64, deep: u8, found: &mut Found) {
    if deep == 0 {
        return;
    }
    match all {
        Value::Array(all) => all.iter().for_each(|one| value(one, now, deep - 1, found)),
        Value::Object(all) => {
            for (key, one) in all {
                match (key.as_str(), one) {
                    ("code" | "type" | "status" | "reason", Value::String(code)) => {
                        let code = code.to_ascii_lowercase();
                        found.hard |= HARD.contains(&code.as_str());
                        found.soon |= SOON.contains(&code.as_str());
                    }
                    (
                        "code" | "status" | "status_code" | "upstream_status",
                        Value::Number(code),
                    ) => {
                        found.soon |= code.as_u64() == Some(429);
                    }
                    ("resets_at" | "resetsAt" | "reset_at", Value::Number(at)) => {
                        found.until = found.until.max(at.as_i64());
                    }
                    (
                        "resets_in_seconds" | "reset_seconds" | "retry_after",
                        Value::Number(seconds),
                    ) => {
                        let seconds = seconds.as_f64().unwrap_or_default().ceil() as i64;
                        found.until = found.until.max(Some(now.saturating_add(seconds)));
                    }
                    (_, Value::String(said)) => text(said, now, deep, found),
                    _ => value(one, now, deep - 1, found),
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn read(status: u16, headers: &[(&str, &'static str)], body: &str) -> Option<Reached> {
        let header = |name: &str| headers.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
        refusal(status, header, body.as_bytes(), NOW)
    }

    #[test]
    fn nested_429_is_told_apart_as_soon_over_or_used_up() {
        let soon = |until| {
            Some(Reached {
                hard: false,
                until,
                whole: false,
            })
        };
        let hard = |until| {
            Some(Reached {
                hard: true,
                until,
                whole: true,
            })
        };
        assert_eq!(
            read(429, &[("retry-after", "12")], "{}"),
            soon(Some(NOW + 12))
        );
        assert_eq!(read(429, &[], "busy"), soon(None));
        assert_eq!(
            read(
                429,
                &[],
                r#"{"error":{"code":"insufficient_quota","message":"x"}}"#
            ),
            hard(None)
        );
        assert_eq!(
            read(
                429,
                &[],
                r#"{"error":{"type":"usage_limit_reached","resets_at":1800003600}}"#
            ),
            hard(Some(NOW + 3600))
        );
        // What a gateway makes of it: another status, and the answer as text inside its own.
        let packed = r#"{"error":{"type":"server_error","message":"upstream: {\"status\":429,\"body\":\"{\\\"error\\\":{\\\"type\\\":\\\"rate_limit_error\\\"},\\\"retry_after\\\":7}\"}"}}"#;
        assert_eq!(read(502, &[], packed), soon(Some(NOW + 7)));
        let packed = r#"{"error":{"message":"429 {\"error\":{\"code\":\"insufficient_quota\"}} (request 1)"}}"#;
        assert_eq!(read(500, &[], packed), hard(None));
        let cooling = r#"{"error":{"code":"model_cooldown","reset_seconds":90}}"#;
        assert_eq!(read(503, &[], cooling), soon(Some(NOW + 90)));
        assert_eq!(read(429, &[("x-should-retry", "false")], ""), hard(None));
        assert_eq!(read(402, &[], ""), hard(None));
        let poor = r#"{"error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the API."}}"#;
        assert_eq!(read(400, &[], poor), hard(None));
        // Nothing of it is a limit.
        assert_eq!(read(200, &[], r#"{"type":"rate_limit_error"}"#), None);
        assert_eq!(
            read(
                400,
                &[],
                r#"{"error":{"type":"invalid_request_error","message":"the model said 429"}}"#
            ),
            None
        );
        assert_eq!(read(503, &[("retry-after", "5")], "down"), None);
        assert_eq!(
            told(
                r#"API Error: 429 {"error":{"type":"usage_limit_reached","resets_in_seconds":60}}"#,
                NOW
            ),
            hard(Some(NOW + 60))
        );
        assert_eq!(told("the connection broke", NOW), None);
    }
}
