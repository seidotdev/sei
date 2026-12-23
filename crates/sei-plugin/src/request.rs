//! One request to a service outside that Sei makes for a plugin. The manifest has all of it but
//! what goes in at the marked places, so the user sees what they allow. Sei adds the credential
//! and sends it, once. The plugin never sees the credential, and nothing else can be sent.
use crate::{Invalid, no, schema};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// What the manifest says about one, by its name.
///
/// In `url`, `headers` and `body`, `{name}` stands for what the input says under this name, and
/// `{operation}` for the ID that Sei gives to this one request. In the body, a text that is
/// nothing but such a place becomes the value as it is, or is left out if there is none.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Goes up when what was a right input or a right answer before no longer is.
    pub version: u32,
    pub about: String,
    pub method: Method,
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// A JSON Schema of an object that takes nothing it does not name.
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    /// What the plugin gets of the answer: a name of its own, and where the answer has it. The rest
    /// is thrown away, because it can hold what nobody should keep.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub answer: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<Look>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// How to find out whether one arrived when no answer came. It only reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Look {
    pub url: String,
    /// Where the answer has a list of what there is. Without it, the answer is the one thing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
    /// Where each of them repeats the ID that Sei gave. Nothing else proves that it is this one.
    pub key: String,
    /// Like `answer` of the request, for what is found here. The same if it is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<BTreeMap<String, String>>,
}

/// What a plugin wants sent: as `request` of a step, or while it does something that can change
/// things.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    pub name: String,
    pub input: Value,
}

/// What became of one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Became {
    /// The ID that Sei gave to it.
    pub operation: String,
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// What `answer` named and the service said.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub answer: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Done,
    /// The service refused it.
    Failed,
    /// Nothing was sent.
    Refused,
    /// It may have arrived. Sei sends nothing more of the kind until somebody knows.
    Unknown,
}

/// All that is sent, but the credential.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Filled {
    pub method: Method,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
    pub answer: BTreeMap<String, String>,
    pub look: Option<Look>,
}

/// The place where the ID goes.
const OPERATION: &str = "operation";
/// Most bytes of a body, and of one value that is kept of an answer.
const BODY: usize = 256 << 10;
const KEPT: usize = 1000;
/// Headers that Sei sets, that are about the connection, or that would say who asks.
const OWN: [&str; 19] = [
    "accept-encoding",
    "authorization",
    "connection",
    "content-encoding",
    "content-length",
    "cookie",
    "expect",
    "forwarded",
    "host",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "user-agent",
    "x-amz-content-sha256",
    "x-amz-date",
    "x-amz-security-token",
    "x-api-key",
];

enum Piece<'a> {
    Text(&'a str),
    Place(&'a str),
}

fn pieces(text: &str) -> Result<Vec<Piece<'_>>, Invalid> {
    let mut all = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        let (before, from) = rest.split_at(at);
        let end = from.find('}').filter(|end| *end > 1);
        let (Some(end), true) = (end, from.starts_with('{')) else {
            return no(format!("{text:?} has a brace that marks no place"));
        };
        if !before.is_empty() {
            all.push(Piece::Text(before));
        }
        all.push(Piece::Place(&from[1..end]));
        rest = &from[end + 1..];
    }
    if !rest.is_empty() {
        all.push(Piece::Text(rest));
    }
    Ok(all)
}

/// Every text in a body.
fn texts<'a>(of: &'a Value, all: &mut Vec<&'a str>) {
    match of {
        Value::String(text) => all.push(text),
        Value::Array(of) => of.iter().for_each(|one| texts(one, all)),
        Value::Object(of) => of.values().for_each(|one| texts(one, all)),
        _ => {}
    }
}

/// What a value at a path such as `build.id` or `items.0.id` is.
fn at<'a>(of: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(of, |of, part| match of {
        Value::Array(all) => part
            .parse::<usize>()
            .map_or(&Value::Null, |n| all.get(n).unwrap_or(&Value::Null)),
        _ => &of[part],
    })
}

impl Request {
    pub(crate) fn check(&self, name: &str) -> Result<(), Invalid> {
        schema::check(&self.input).map_err(|e| Invalid(format!("{name}: {e}")))?;
        let input = &self.input;
        if input["type"] != "object" || input["additionalProperties"] != false {
            return no(format!(
                "{name}: its input is an object with `\"additionalProperties\": false`"
            ));
        }
        let mut all: Vec<&str> = vec![&self.url];
        all.extend(self.headers.values().map(String::as_str));
        if let Some(body) = &self.body {
            texts(body, &mut all);
        }
        let mut used = BTreeSet::new();
        for text in &all {
            used.extend(pieces(text)?.iter().filter_map(|piece| match piece {
                Piece::Place(name) => Some(*name),
                Piece::Text(_) => None,
            }));
        }
        let takes: BTreeSet<&str> = (input["properties"].as_object().into_iter().flatten())
            .map(|(name, _)| name.as_str())
            .collect();
        let known = |place: &str| place == OPERATION || takes.contains(place);
        if let Some(place) = used.iter().find(|place| !known(place)) {
            return no(format!("{name}: nothing says what goes in at {{{place}}}"));
        }
        if takes.contains(OPERATION) {
            return no(format!("{name}: `operation` is what Sei fills in"));
        }
        if let Some(unused) = takes.iter().find(|one| !used.contains(*one)) {
            return no(format!(
                "{name}: it takes {unused:?} and does nothing with it"
            ));
        }
        place(name, &self.url)?;
        for (header, value) in &self.headers {
            let word = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
            let own = OWN.contains(&header.as_str()) || header.starts_with("proxy-");
            if header.is_empty() || !header.chars().all(word) || own || !plain(value) {
                return no(format!("{name}: it cannot set the header {header:?}"));
            }
        }
        paths(name, self.answer.iter())?;
        if let Some(look) = &self.look {
            place(name, &look.url)?;
            for piece in pieces(&look.url)? {
                if let Piece::Place(place) = piece
                    && !known(place)
                {
                    return no(format!("{name}: nothing says what goes in at {{{place}}}"));
                }
            }
            if !used.contains(OPERATION) {
                return no(format!(
                    "{name}: it sends no {{operation}}, so nothing that it finds could prove anything"
                ));
            }
            let also = [Some(&look.key), look.list.as_ref()].into_iter().flatten();
            paths(name, also.map(|path| (path, path)))?;
            paths(name, look.answer.iter().flatten())?;
        }
        Ok(())
    }

    /// For people: all that is fixed, and where something goes in.
    pub(crate) fn asks(&self, name: &str) -> String {
        let mut line = format!(
            "send {} {} with your credential as {name} {}",
            self.method.name(),
            self.url,
            self.version
        );
        if !self.headers.is_empty() {
            line.push_str(&format!(", headers {}", json!(self.headers)));
        }
        if let Some(body) = &self.body {
            line.push_str(&format!(", body {body}"));
        }
        if !self.answer.is_empty() {
            line.push_str(&format!(", and learn {} of the answer", json!(self.answer)));
        }
        if let Some(look) = &self.look {
            line.push_str(&format!(
                ", and look at {} for whether it arrived: {}",
                look.url,
                json!(look)
            ));
        }
        line
    }

    /// Whether nothing that goes in could make the two the same.
    pub(crate) fn apart(&self, other: &Self) -> bool {
        let parts = |url: &str| -> Vec<Value> {
            let (path, query) = url.split_once('?').unwrap_or((url, ""));
            (path.split('/').chain([query])).map(Value::from).collect()
        };
        let headers = |of: &Self| json!(of.headers);
        self.method != other.method
            || differ(&json!(parts(&self.url)), &json!(parts(&other.url)))
            || differ(&headers(self), &headers(other))
            || differ(&json!(self.body), &json!(other.body))
    }

    /// Put `input` in, for one operation. `input` has to fit the schema already.
    pub fn fill(&self, input: &Value, operation: &str) -> Result<Filled, Invalid> {
        let with = With { input, operation };
        let headers = (self.headers.iter())
            .map(|(name, value)| {
                let value = with.text(value, str::to_owned)?;
                match plain(&value) {
                    true => Ok((name.clone(), value)),
                    false => no(format!("the header {name} cannot have this value")),
                }
            })
            .collect::<Result<_, Invalid>>()?;
        let body = match &self.body {
            Some(body) => with.value(body)?,
            None => None,
        };
        if json!(body).to_string().len() > BODY {
            return no("what it wants to send is larger than 256 KB");
        }
        let look = match &self.look {
            Some(look) => Some(Look {
                url: with.url(&look.url)?,
                answer: Some(look.answer.clone().unwrap_or_else(|| self.answer.clone())),
                ..look.clone()
            }),
            None => None,
        };
        Ok(Filled {
            method: self.method,
            url: with.url(&self.url)?,
            headers,
            body,
            answer: self.answer.clone(),
            look,
        })
    }
}

impl Look {
    /// What `said` tells of this operation, if it has it.
    pub fn found<'a>(&self, said: &'a Value, operation: &str) -> Option<&'a Value> {
        let all = match &self.list {
            Some(list) => at(said, list),
            None => said,
        };
        let all = all
            .as_array()
            .map_or(std::slice::from_ref(all), Vec::as_slice);
        all.iter().find(|one| *at(one, &self.key) == operation)
    }
}

/// What may be kept of an answer. Only short values are.
pub fn kept(of: &Value, names: &BTreeMap<String, String>) -> Map<String, Value> {
    (names.iter())
        .map(|(name, path)| (name.clone(), at(of, path).clone()))
        .filter(|(_, value)| match value {
            Value::String(text) => text.len() <= KEPT,
            Value::Number(_) | Value::Bool(_) => true,
            _ => false,
        })
        .collect()
}

struct With<'a> {
    input: &'a Value,
    operation: &'a str,
}

impl With<'_> {
    fn text(&self, of: &str, how: impl Fn(&str) -> String) -> Result<String, Invalid> {
        let mut text = String::new();
        for piece in pieces(of)? {
            match piece {
                Piece::Text(one) => text.push_str(one),
                Piece::Place(OPERATION) => text.push_str(&how(self.operation)),
                Piece::Place(name) => match &self.input[name] {
                    Value::String(value) => text.push_str(&how(value)),
                    value @ (Value::Number(_) | Value::Bool(_)) => {
                        text.push_str(&how(&value.to_string()));
                    }
                    _ => return no(format!("{name} is missing, or cannot be part of a text")),
                },
            }
        }
        Ok(text)
    }

    /// No value reaches out of the place that it goes in at.
    fn url(&self, of: &str) -> Result<String, Invalid> {
        let url = self.text(of, |value| {
            (value.bytes())
                .map(|b| match b {
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect()
        })?;
        let path = |url: &str| url.split('?').next().unwrap_or_default().to_owned();
        let (made, plan) = (path(&url), path(of));
        let mut parts = made.split('/').zip(plan.split('/'));
        match parts.any(|(part, plan)| plan.contains('{') && matches!(part, "" | "." | "..")) {
            true => no("a part of the address cannot be empty, `.` or `..`"),
            false => Ok(url),
        }
    }

    fn value(&self, of: &Value) -> Result<Option<Value>, Invalid> {
        Ok(match of {
            Value::String(text) => match pieces(text)?[..] {
                [Piece::Place(OPERATION)] => Some(self.operation.into()),
                [Piece::Place(name)] => self.input.get(name).cloned(),
                _ => Some(self.text(text, str::to_owned)?.into()),
            },
            Value::Array(all) => {
                let all: Result<Vec<_>, _> = all.iter().map(|one| self.value(one)).collect();
                Some(all?.into_iter().flatten().collect())
            }
            Value::Object(all) => {
                let mut made = Map::new();
                for (name, one) in all {
                    if let Some(one) = self.value(one)? {
                        made.insert(name.clone(), one);
                    }
                }
                Some(made.into())
            }
            other => Some(other.clone()),
        })
    }
}

/// An address whose host is fixed, and that everybody reads as the same one.
fn place(name: &str, url: &str) -> Result<(), Invalid> {
    let rest = match url.strip_prefix("https://") {
        // Tests have their services on this machine. A release has no such door.
        None if cfg!(debug_assertions) => url.strip_prefix("http://127.0.0.1"),
        rest => rest,
    };
    let (host, path) = rest
        .and_then(|rest| rest.split_once('/'))
        .unwrap_or(("", ""));
    let host_good = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-:".contains(c);
    let path_good = |c: char| c.is_ascii_graphic() && !"\\#\"<>^`|%".contains(c);
    let (parts, query) = path.split_once('?').unwrap_or((path, ""));
    let mut parts = parts.split('/').rev();
    let dots = |part: &str| matches!(part, "." | "..");
    // Only the last part may be empty, which is a slash at the end.
    let last = parts.next().unwrap_or_default();
    if host.is_empty()
        || !host.chars().all(host_good)
        || !path.chars().all(path_good)
        || dots(last)
        || parts.any(|part| part.is_empty() || dots(part))
        || query.contains('?')
    {
        return no(format!(
            "{name}: {url:?} is no address; it starts with https:// and a host that is fixed"
        ));
    }
    Ok(())
}

fn plain(value: &str) -> bool {
    value.len() <= 4096 && value.chars().all(|c| c == ' ' || c.is_ascii_graphic())
}

fn paths<'a>(
    name: &str,
    all: impl Iterator<Item = (&'a String, &'a String)>,
) -> Result<(), Invalid> {
    let good = |text: &str| (1..=200).contains(&text.len()) && !text.contains(char::is_whitespace);
    for (n, (own, path)) in all.enumerate() {
        if n >= 20 || !good(own) || !good(path) {
            return no(format!("{name}: {path:?} is no place in an answer"));
        }
    }
    Ok(())
}

/// Whether two texts, or what is made of them, can never become the same.
fn differ(a: &Value, b: &Value) -> bool {
    let open = |of: &Value| of.as_str().is_some_and(|text| text.contains('{'));
    match (a, b) {
        _ if open(a) || open(b) => false,
        (Value::Array(a), Value::Array(b)) => {
            // One that is left out would move the others.
            let moves = a.iter().chain(b).any(open);
            (!moves && a.len() != b.len()) || a.iter().zip(b).any(|(a, b)| differ(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            let only = |a: &Map<String, Value>, b: &Map<String, Value>| {
                a.iter()
                    .any(|(name, one)| !open(one) && !b.contains_key(name))
            };
            only(a, b)
                || only(b, a)
                || (a.iter()).any(|(name, one)| b.get(name).is_some_and(|b| differ(one, b)))
        }
        _ => a != b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build() -> Value {
        json!({ "version": 1, "about": "Start a build", "method": "POST",
            "url": "https://ci.example.com/v1/{project}/builds",
            "headers": { "idempotency-key": "{operation}" },
            "input": { "type": "object", "additionalProperties": false, "properties": {
                "project": { "type": "string" }, "ref": { "type": "string" }, "env": { "type": "object" } } },
            "body": { "action": "build", "ref": "refs/heads/{ref}", "env": "{env}" },
            "answer": { "id": "build.id" },
            "look": { "url": "https://ci.example.com/v1/{project}/builds?key={operation}",
                "list": "builds", "key": "key" } })
    }

    fn with(change: impl FnOnce(&mut Value)) -> Result<Request, String> {
        let mut said = build();
        change(&mut said);
        let read: Request = serde_json::from_value(said).map_err(|e| e.to_string())?;
        read.check("build").map_err(|e| e.0)?;
        Ok(read)
    }

    #[test]
    fn what_goes_in_stays_in_its_place() {
        let build = with(|_| {}).unwrap();
        let fill = |input: Value| build.fill(&input, "op1");
        let made =
            fill(json!({ "project": "a/../b?c", "ref": "x", "env": { "A": "{ref}" } })).unwrap();
        assert_eq!(made.url, "https://ci.example.com/v1/a%2F..%2Fb%3Fc/builds");
        assert_eq!(made.headers["idempotency-key"], "op1");
        // A value is never read for places itself.
        let body = json!({ "action": "build", "ref": "refs/heads/x", "env": { "A": "{ref}" } });
        assert_eq!(made.body, Some(body));
        let made = fill(json!({ "project": "a", "ref": "x" })).unwrap();
        assert_eq!(
            made.body,
            Some(json!({ "action": "build", "ref": "refs/heads/x" }))
        );
        for bad in [
            json!({ "project": "..", "ref": "x" }),
            json!({ "project": "", "ref": "x" }),
            json!({ "ref": "x" }),
            json!({ "project": "a", "ref": ["x"] }),
        ] {
            assert!(fill(bad.clone()).is_err(), "{bad}");
        }
        let line = with(|of| of["headers"]["x"] = json!("{ref}")).unwrap();
        let input = json!({ "project": "a", "ref": "b\r\nauthorization: c" });
        assert!(line.fill(&input, "op1").is_err());
    }

    #[test]
    fn only_a_request_that_is_clear_can_be_offered() {
        let bad: [fn(&mut Value); 16] = [
            |of| of["url"] = json!("http://ci.example.com/v1/{project}"),
            |of| of["url"] = json!("https://{project}/v1/builds"),
            |of| of["url"] = json!("https://me@ci.example.com/{project}"),
            |of| of["url"] = json!("https://ci.example.com/a/../{project}"),
            |of| of["url"] = json!("https://ci.example.com/{project}#a"),
            |of| of["url"] = json!("https://ci.example.com/%2e%2e/{project}"),
            |of| of["url"] = json!("https://ci.example.com/{other}/{project}"),
            |of| of["url"] = json!("https://ci.example.com/{project"),
            |of| of["headers"]["authorization"] = json!("mine"),
            |of| of["headers"]["Host"] = json!("other"),
            |of| of["headers"]["proxy-authorization"] = json!("mine"),
            // A tool that says it takes something has to do something with it.
            |of| of["body"] = json!({ "action": "build", "ref": "{ref}" }),
            |of| of["input"]["additionalProperties"] = json!(true),
            |of| of["method"] = json!("GET"),
            // Nobody could tell this one from another.
            |of| of["headers"] = json!({}),
            |of| of["then"] = json!("delete"),
        ];
        for (n, bad) in bad.into_iter().enumerate() {
            assert!(with(bad).is_err(), "{n}");
        }
    }

    #[test]
    fn two_that_could_be_the_same_are_not_told_apart() {
        let build = with(|_| {}).unwrap();
        let apart = |change: fn(&mut Value)| build.apart(&with(change).unwrap());
        assert!(apart(|of| of["body"]["action"] = json!("delete")));
        assert!(apart(|of| of["method"] = json!("DELETE")));
        assert!(apart(
            |of| of["url"] = json!("https://ci.example.com/v1/{project}/runs")
        ));
        assert!(apart(|of| of["headers"]["x-target"] = json!("Delete")));
        assert!(!apart(|_| {}));
        // `project` could be `all`.
        assert!(!apart(|of| of["body"]["action"] = json!("{project}")));
        assert!(!build.apart(&with(|of| of["about"] = json!("Delete a build")).unwrap()));
        let part = |of: &mut Value| of["url"] = json!("https://ci.example.com/{project}/x/builds");
        assert!(!build.apart(&with(part).unwrap()));
    }

    #[test]
    fn only_what_repeats_the_id_proves_anything() {
        let build = with(|_| {}).unwrap();
        let look = build
            .fill(&json!({ "project": "a", "ref": "x" }), "op1")
            .unwrap()
            .look
            .unwrap();
        assert!(look.url.ends_with("?key=op1"));
        let said = json!({ "builds": [{ "key": "op", "build": { "id": 1 } }, { "key": "op1", "build": { "id": 2, "token": "x" } }] });
        let found = look.found(&said, "op1").unwrap();
        assert_eq!(
            json!(kept(found, look.answer.as_ref().unwrap())),
            json!({ "id": 2 })
        );
        assert_eq!(look.found(&said, "op12"), None);
        assert_eq!(look.found(&json!({ "builds": [] }), "op1"), None);
        assert_eq!(look.found(&json!("op1"), "op1"), None);
        // Where an answer has more than was named, it is not kept.
        let whole = BTreeMap::from([("all".to_owned(), "build".to_owned())]);
        assert!(kept(found, &whole).is_empty());
    }
}
