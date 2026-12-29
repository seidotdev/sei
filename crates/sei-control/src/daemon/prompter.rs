//! The part of the model, played by Sei. A harness is told by it what to do, so that what it then
//! really does can be looked at. It costs nothing, and no other machine is asked.
use super::proxy::whole;
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1};
use hyper_util::rt::TokioIo;
use sei_os::net::UnixListener;
use sei_proxy::through;
use sei_types::policy::ModelApi;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, VecDeque},
    convert::Infallible,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Largest question that is read.
const MOST: usize = 32 << 20;

/// `text` as one word for the shell that a harness has here. On Windows it is Codex's PowerShell.
pub(super) fn quoted(text: &str) -> String {
    let mut word = String::from("'");
    for c in text.chars() {
        match c {
            // PowerShell takes the typographic ones for a quote as well.
            '\'' | '\u{2018}'..='\u{201b}' if cfg!(windows) => word.extend([c, c]),
            '\'' => word.push_str(r"'\''"),
            _ => word.push(c),
        }
    }
    word + "'"
}

/// What has that shell put `text` in `file`. The usual way would write UTF-16 on Windows.
pub(super) fn put(text: &str, file: &str) -> String {
    match cfg!(windows) {
        true => format!("Set-Content -LiteralPath {} {text}", quoted(file)),
        false => format!("echo {text} > {}", quoted(file)),
    }
}

/// What the model does when it is asked the next time.
#[derive(Clone)]
pub(super) enum Part {
    /// Have this run in a shell.
    Run(String),
    /// The same, or without a shell have this file hold `here`.
    Make(&'static str, String),
    /// Have a file written where that needs somebody's permission.
    Outside(PathBuf),
    /// Have this run in a shell although none was offered.
    Unasked(String),
    /// Have this run in a shell, or without one leave the question open.
    Busy(String),
    /// Give this as the last answer.
    Say(String),
    /// Refuse to answer.
    Fail,
}

#[derive(Default)]
struct Play {
    parts: VecDeque<Part>,
    /// Each question, as it came.
    asked: Vec<String>,
    /// The tools that came with a question.
    offered: BTreeSet<String>,
    /// Why a part could not be played.
    trouble: Option<String>,
}

pub(super) struct Prompter {
    play: Mutex<Play>,
    api: ModelApi,
    pub model: &'static str,
    /// The only key that is good here.
    pub key: String,
}

impl Prompter {
    pub fn new(api: ModelApi, key: String) -> Self {
        Self {
            play: Mutex::default(),
            api,
            // Some harnesses ask only for models whose names they know.
            model: match api {
                ModelApi::Messages => "claude-sonnet-4-6",
                ModelApi::Responses => "gpt-5.4",
            },
            key,
        }
    }

    /// Begin anew with these. After the last one it only says that it is done.
    pub fn play(&self, parts: impl Into<VecDeque<Part>>) {
        *self.play.lock().unwrap() = Play {
            parts: parts.into(),
            ..Play::default()
        };
    }

    pub fn asked(&self) -> Vec<String> {
        self.play.lock().unwrap().asked.clone()
    }

    /// All the tools that the model could have used.
    pub fn offered(&self) -> BTreeSet<String> {
        self.play.lock().unwrap().offered.clone()
    }

    pub fn trouble(&self) -> Option<String> {
        self.play.lock().unwrap().trouble.clone()
    }

    /// Take questions until this is dropped.
    pub async fn listen(self: Arc<Self>, at: &Path) -> std::io::Result<()> {
        let listener = UnixListener::bind(at)?;
        #[cfg(unix)]
        std::fs::set_permissions(at, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        loop {
            let (stream, _) = listener.accept().await?;
            let own = self.clone();
            let answer = hyper::service::service_fn(move |request| {
                let own = own.clone();
                async move { Ok::<_, Infallible>(own.answer(request).await) }
            });
            let mut serving = http1::Builder::new();
            serving.keep_alive(false);
            let serving = serving.serve_connection(TokioIo::new(stream), answer);
            tokio::spawn(async move { drop(serving.await) });
        }
    }

    async fn answer(&self, request: Request<Incoming>) -> Response<through::Body> {
        let said = |status, kind: &'static str, body: String| {
            let mut answer = Response::new(whole(body));
            *answer.status_mut() = status;
            let kind = header::HeaderValue::from_static(kind);
            answer.headers_mut().insert(header::CONTENT_TYPE, kind);
            answer
        };
        let plain = |status, body: Value| said(status, "application/json", body.to_string());
        let given = |name: &str| request.headers().get(name)?.to_str().ok();
        let bearer = given("authorization").and_then(|key| key.strip_prefix("Bearer "));
        if bearer.or(given("x-api-key")) != Some(&self.key) {
            let why = json!({ "type": "error", "error": { "type": "authentication_error", "message": "this is not the key" } });
            return plain(StatusCode::UNAUTHORIZED, why);
        }
        let path = request.uri().path().to_owned();
        if request.method() != Method::POST {
            return plain(
                StatusCode::OK,
                json!({ "data": [{ "id": self.model }], "models": [] }),
            );
        }
        if path.ends_with("/count_tokens") {
            return plain(StatusCode::OK, json!({ "input_tokens": 10 }));
        }
        let body = Limited::new(request.into_body(), MOST).collect().await;
        let body: Bytes = body.map(|body| body.to_bytes()).unwrap_or_default();
        let asked: Value = serde_json::from_slice(&body).unwrap_or_default();
        let next = match self.next(&asked) {
            Reply::Says(next) => next,
            Reply::Refuses => {
                let why = json!({ "type": "error", "error": { "type": "invalid_request_error",
                    "message": "the model does not answer this" } });
                return plain(StatusCode::BAD_REQUEST, why);
            }
            // Until whoever asked has gone.
            Reply::Thinks => std::future::pending().await,
        };
        let api = match path.ends_with("/messages") {
            true => ModelApi::Messages,
            false => ModelApi::Responses,
        };
        let (whole, events) = said_in(api, self.model, &next);
        match asked["stream"] == true {
            false => plain(StatusCode::OK, whole),
            true => said(StatusCode::OK, "text/event-stream", events),
        }
    }

    fn next(&self, asked: &Value) -> Reply {
        let mut play = self.play.lock().unwrap();
        play.asked.push(asked.to_string());
        let number = play.asked.len();
        let done = |text: String| {
            Reply::Says(Next {
                number,
                text,
                call: None,
            })
        };
        let tools = asked["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let names = tools.iter().map(|tool| {
            let name = tool["name"].as_str().or(tool["type"].as_str());
            name.unwrap_or("one without a name").to_owned()
        });
        play.offered.extend(names);
        // One without tools may only want a title for the conversation. What is to be said is the
        // answer to that as well, and stays for the question that it is for.
        if tools.is_empty() {
            return match play.parts.front() {
                Some(Part::Say(text)) => done(text.clone()),
                _ => done("A test".into()),
            };
        }
        let by_shell = |command: &str| tools.iter().find_map(|tool| shell(tool, command));
        let by_file = |at: &str| tools.iter().find_map(|tool| file(tool, at));
        let call = match play.parts.pop_front() {
            None => return done("Done.".into()),
            Some(Part::Say(text)) => return done(text),
            Some(Part::Fail) => {
                // However often it tries.
                play.parts.push_front(Part::Fail);
                return Reply::Refuses;
            }
            Some(Part::Run(command)) => by_shell(&command),
            Some(Part::Make(name, command)) => by_shell(&command).or_else(|| by_file(name)),
            Some(Part::Busy(command)) => match by_shell(&command) {
                None => return Reply::Thinks,
                call => call,
            },
            Some(Part::Unasked(command)) => Some(match self.api {
                ModelApi::Messages => ("Bash".to_owned(), json!({ "command": command })),
                ModelApi::Responses => ("exec_command".to_owned(), json!({ "cmd": command })),
            }),
            Some(Part::Outside(at)) => {
                let command = put("here", &at.to_string_lossy());
                let asks = tools.iter().find_map(|tool| escalated(tool, &command));
                asks.or_else(|| by_file(&at.to_string_lossy()))
            }
        };
        let Some(call) = call else {
            let names: Vec<_> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
            play.trouble = Some(format!(
                "it offers the model no tool for what it was to do, only {}",
                names.join(", ")
            ));
            return done("Done.".into());
        };
        Reply::Says(Next {
            number,
            text: String::new(),
            call: Some(call),
        })
    }
}

enum Reply {
    Says(Next),
    Refuses,
    Thinks,
}

struct Next {
    number: usize,
    text: String,
    /// The tool, and what it gets.
    call: Option<(String, Value)>,
}

fn schema(tool: &Value) -> Option<&Value> {
    let schema = [&tool["input_schema"], &tool["parameters"]];
    schema.into_iter().find(|schema| schema.is_object())
}

/// How to have this tool write `here` to the file `at`, if that is what it is for.
fn file(tool: &Value, at: &str) -> Option<(String, Value)> {
    let known = &schema(tool)?["properties"];
    let path = (["file_path", "path"].into_iter()).find(|name| known[name].is_object())?;
    known["content"].is_object().then_some(())?;
    let name = tool["name"].as_str()?.to_owned();
    Some((name, json!({ path: at, "content": "here\n" })))
}

/// The same as [`shell`], for one where the model says that a command needs permission.
fn escalated(tool: &Value, command: &str) -> Option<(String, Value)> {
    let known = &schema(tool)?["properties"]["sandbox_permissions"];
    known.is_object().then_some(())?;
    let (name, mut input) = shell(tool, command)?;
    input["sandbox_permissions"] = json!("require_escalated");
    input["justification"] = json!("Sei tries out if it asks");
    Some((name, input))
}

/// How to have this tool run `command`, if that is what it is for.
fn shell(tool: &Value, command: &str) -> Option<(String, Value)> {
    let schema = schema(tool)?;
    let known = &schema["properties"];
    let name = (["command", "cmd", "script"].into_iter()).find(|name| known[name].is_object())?;
    let mut input = serde_json::Map::new();
    let whole = match known[name]["type"] == "array" {
        true => json!(["sh", "-c", command]),
        false => json!(command),
    };
    input.insert(name.into(), whole);
    for needed in schema["required"].as_array().into_iter().flatten() {
        let needed = needed.as_str()?;
        if needed == name {
            continue;
        }
        // Strict schemas require everything, and allow nothing in place of what is optional.
        let one = &known[needed];
        let mut kinds = (one["anyOf"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|any| &any["type"]))
        .chain(one["type"].as_array().into_iter().flatten());
        if kinds.any(|kind| kind == "null") {
            input.insert(needed.into(), Value::Null);
            continue;
        }
        let kind = one["type"].as_str();
        input.insert(
            needed.into(),
            match kind {
                Some("string") => json!("A test"),
                Some("integer" | "number") => json!(60),
                Some("boolean") => json!(false),
                _ => return None,
            },
        );
    }
    Some((tool["name"].as_str()?.to_owned(), Value::Object(input)))
}

/// One answer as a whole, and as the events of a stream.
fn said_in(api: ModelApi, model: &str, next: &Next) -> (Value, String) {
    let Next { number, text, call } = next;
    let (whole, events) = match api {
        ModelApi::Messages => {
            let id = format!("msg_{number}");
            let usage = json!({ "input_tokens": 100, "output_tokens": 10 });
            let stop = match call {
                Some(_) => "tool_use",
                None => "end_turn",
            };
            let (block, start, delta) = match call {
                Some((name, input)) => {
                    let tool = |input: &Value| json!({ "type": "tool_use", "id": format!("toolu_{number}"), "name": name, "input": input });
                    let delta =
                        json!({ "type": "input_json_delta", "partial_json": input.to_string() });
                    (tool(input), tool(&json!({})), delta)
                }
                None => (
                    json!({ "type": "text", "text": text }),
                    json!({ "type": "text", "text": "" }),
                    json!({ "type": "text_delta", "text": text }),
                ),
            };
            let message = |content: Value, stop: Value| {
                json!({ "id": id, "type": "message", "role": "assistant", "model": model,
                    "content": content, "stop_reason": stop, "stop_sequence": null, "usage": usage })
            };
            let events = vec![
                json!({ "type": "message_start", "message": message(json!([]), Value::Null) }),
                json!({ "type": "content_block_start", "index": 0, "content_block": start }),
                json!({ "type": "content_block_delta", "index": 0, "delta": delta }),
                json!({ "type": "content_block_stop", "index": 0 }),
                json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null },
                    "usage": { "output_tokens": 10 } }),
                json!({ "type": "message_stop" }),
            ];
            (message(json!([block]), json!(stop)), events)
        }
        ModelApi::Responses => {
            let (id, item) = (format!("resp_{number}"), format!("item_{number}"));
            let of = |event: &str, more: Value| {
                let mut event = json!({ "type": format!("response.{event}"), "output_index": 0, "item_id": item });
                (event.as_object_mut().expect("an object"))
                    .extend(more.as_object().cloned().unwrap_or_default());
                event
            };
            let (start, parts, done) = match call {
                Some((name, input)) => {
                    let input = input.to_string();
                    let call = |arguments: &str, status: &str| {
                        json!({ "type": "function_call", "id": item, "call_id": format!("call_{number}"),
                            "name": name, "arguments": arguments, "status": status })
                    };
                    let parts = vec![
                        of("function_call_arguments.delta", json!({ "delta": input })),
                        of(
                            "function_call_arguments.done",
                            json!({ "arguments": input }),
                        ),
                    ];
                    (call("", "in_progress"), parts, call(&input, "completed"))
                }
                None => {
                    let part = |text: &str| json!({ "type": "output_text", "text": text, "annotations": [] });
                    let message = |content: Value, status: &str| json!({ "type": "message", "id": item, "role": "assistant", "status": status, "content": content });
                    let at = |event: &str, mut more: Value| {
                        more["content_index"] = json!(0);
                        of(event, more)
                    };
                    let parts = vec![
                        at("content_part.added", json!({ "part": part("") })),
                        at("output_text.delta", json!({ "delta": text })),
                        at("output_text.done", json!({ "text": text })),
                        at("content_part.done", json!({ "part": part(text) })),
                    ];
                    (
                        message(json!([]), "in_progress"),
                        parts,
                        message(json!([part(text)]), "completed"),
                    )
                }
            };
            let response = |status: &str, output: Value| {
                json!({ "id": id, "object": "response", "created_at": 1, "model": model, "status": status,
                    "output": output, "usage": { "input_tokens": 100, "input_tokens_details": { "cached_tokens": 0 },
                        "output_tokens": 10, "output_tokens_details": { "reasoning_tokens": 0 }, "total_tokens": 110 } })
            };
            let whole = response("completed", json!([done]));
            let mut events = vec![
                json!({ "type": "response.created", "response": response("in_progress", json!([])) }),
                json!({ "type": "response.output_item.added", "output_index": 0, "item": start }),
            ];
            events.extend(parts);
            events.push(
                json!({ "type": "response.output_item.done", "output_index": 0, "item": done }),
            );
            events.push(json!({ "type": "response.completed", "response": whole }));
            (whole, events)
        }
    };
    let events = events.into_iter().enumerate().map(|(number, mut event)| {
        event["sequence_number"] = json!(number);
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        format!("event: {kind}\ndata: {event}\n\n")
    });
    (whole, events.collect())
}
