//! Examples for evaluating or training a model, out of what was finished here. Only somebody on
//! this machine gets them, as files. Those are copies: a later purge does not reach them.
use super::*;
use sei_store::{CorpusStore, NativeStore};
use sei_types::{
    event::LossManifest,
    store::Corpus,
    transcript::{Content, Dialogue, Event, ToolArguments},
};
use sei_worker::{native, stream::Redactor};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write as _,
    path::PathBuf,
};

/// How often it starts again because something was purged meanwhile.
const TRIES: usize = 3;

pub(super) async fn export(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let invalid = |message: &str| error(ErrorCode::InvalidParams, message);
    let format = params["format"].as_str().unwrap_or_default();
    if !["eval", "sft", "dpo"].contains(&format) {
        return Err(invalid("format is eval, sft or dpo"));
    }
    let out = params["out"].as_str().map(PathBuf::from);
    let out = out.filter(|out| out.is_absolute());
    let out = out.ok_or_else(|| invalid("out has to be an absolute path"))?;
    let project = match &params["project_id"] {
        Value::Null => None,
        id => Some(serde_json::from_value(id.clone()).map_err(|_| invalid("no such project_id"))?),
    };
    let known = shared.proxy.known(&shared.ambient).await;
    let clean = Clean {
        secrets: Redactor::new(known),
        home: std::env::home_dir().map(|home| home.display().to_string()),
    };
    let made = gather(&shared.store, format, project, &clean, || ()).await?;
    let format = format.to_owned();
    let written = move || write(&out, &format, made);
    tokio::task::spawn_blocking(written)
        .await
        .map_err(internal)?
}

async fn gather(
    store: &StorePool,
    format: &str,
    project: Option<ProjectId>,
    clean: &Clean,
    mut meanwhile: impl FnMut(),
) -> Result<Made, SeiError> {
    for _ in 0..TRIES {
        let what = store.corpus(project).await?;
        let made = rows(store, format, &what, clean).await?;
        meanwhile();
        // Whatever was purged since may be in it.
        if store.purges().await? == what.purges {
            return Ok(made);
        }
    }
    Err(error(
        ErrorCode::Conflict,
        "history was purged each time while this was read, so nothing was written; try again",
    ))
}

#[derive(Default)]
struct Made {
    rows: Vec<Value>,
    left_out: BTreeMap<String, u64>,
    loss: LossManifest,
}

async fn rows(
    store: &StorePool,
    format: &str,
    what: &Corpus,
    clean: &Clean,
) -> Result<Made, SeiError> {
    let mut made = Made::default();
    if format != "dpo" {
        made.left_out.clone_from(&what.left_out);
        for session in &what.sessions {
            let said = said(store, *session, clean, &mut made.loss).await?;
            let row = said.and_then(|said| match format {
                "sft" => trained(said),
                _ => evaluated(said),
            });
            made.take(row);
        }
        return Ok(made);
    }
    for (chosen, rejected) in &what.pairs {
        let chosen = said(store, *chosen, clean, &mut made.loss).await?;
        let rejected = said(store, *rejected, clean, &mut made.loss).await?;
        let row = chosen.and_then(|chosen| preferred(chosen, rejected?));
        made.take(row);
    }
    Ok(made)
}

impl Made {
    fn take(&mut self, row: Result<Value, &'static str>) {
        match row {
            Ok(row) => self.rows.push(row),
            Err(why) => *self.left_out.entry(why.to_owned()).or_default() += 1,
        }
    }
}

struct Clean {
    secrets: Arc<Redactor>,
    home: Option<String>,
}

impl Clean {
    fn text(&self, text: &str, loss: &mut LossManifest) -> String {
        let cleaned = self.secrets.all(text);
        if cleaned.replaced > 0 || cleaned.omitted {
            *loss.transformed.entry("secret".into()).or_default() += 1;
        }
        match &self.home {
            Some(home) if home.len() > 1 => cleaned.text.replace(home, "~"),
            _ => cleaned.text,
        }
    }

    fn json(&self, value: &Value, loss: &mut LossManifest) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text, loss)),
            Value::Array(items) => items.iter().map(|item| self.json(item, loss)).collect(),
            Value::Object(fields) => (fields.iter())
                .map(|(key, value)| (self.text(key, loss), self.json(value, loss)))
                .collect(),
            other => other.clone(),
        }
    }
}

/// A Session as chat messages, with nothing in them but what every trainer knows.
async fn said(
    store: &StorePool,
    session: AgentId,
    clean: &Clean,
    loss: &mut LossManifest,
) -> Result<Result<Vec<Value>, &'static str>, SeiError> {
    let mut all = store.conversation(session).await?;
    if all.loss.dropped.contains_key("erased") {
        return Ok(Err("purged"));
    }
    let events = native::portable(all.events, native::Format::Claude, &mut all.loss);
    let messages = messages(events, clean, &mut all.loss);
    for (from, to) in [
        (all.loss.dropped, &mut loss.dropped),
        (all.loss.transformed, &mut loss.transformed),
    ] {
        for (what, n) in from {
            *to.entry(what).or_default() += n;
        }
    }
    Ok(Ok(messages))
}

/// A tool call without a result, or the other way round, would teach nothing true.
fn messages(events: Vec<Event>, clean: &Clean, loss: &mut LossManifest) -> Vec<Value> {
    let whole = |events: &[Event], loss: &mut LossManifest| {
        let mut calls = HashMap::<String, [u32; 2]>::new();
        for event in events {
            match &event.data {
                Content::ToolCall(c) => {
                    calls.entry(c.tool_call_id.as_str().into()).or_default()[0] += 1
                }
                Content::ToolResult(r) => {
                    calls.entry(r.tool_call_id.as_str().into()).or_default()[1] += 1
                }
                _ => {}
            }
        }
        calls.retain(|_, sides| sides[0] != sides[1]);
        if !calls.is_empty() {
            *loss.dropped.entry("tool_side_missing".into()).or_default() += calls.len() as u64;
        }
        calls
    };
    let halves = whole(&events, loss);
    let events = events.into_iter().filter(|event| match &event.data {
        Content::ToolCall(c) => !halves.contains_key(c.tool_call_id.as_str()),
        Content::ToolResult(r) => !halves.contains_key(r.tool_call_id.as_str()),
        _ => true,
    });
    let mut all: Vec<Value> = Vec::new();
    for event in native::pair(events.collect(), loss, "tool_side_missing") {
        match event.data {
            Content::Message(Dialogue::User(m)) => {
                all.push(json!({ "role": "user", "content": clean.text(&m.text, loss) }));
            }
            Content::Message(Dialogue::Assistant { message, .. }) => {
                all.push(
                    json!({ "role": "assistant", "content": clean.text(&message.text, loss) }),
                );
            }
            Content::ToolCall(call) => {
                let ToolArguments::Structured { input, .. } = call.arguments else {
                    continue;
                };
                let input = clean.json(&Value::Object(input), loss);
                let call = json!({ "id": call.tool_call_id, "type": "function",
                    "function": { "name": call.tool_name, "arguments": input.to_string() } });
                // What it said right before belongs to the same answer.
                match all.last_mut() {
                    Some(last) if last["role"] == "assistant" && last["tool_calls"].is_null() => {
                        last["tool_calls"] = json!([call]);
                    }
                    _ => all
                        .push(json!({ "role": "assistant", "content": "", "tool_calls": [call] })),
                }
            }
            Content::ToolResult(result) => {
                let text = result
                    .content_blocks
                    .iter()
                    .filter_map(|block| match block {
                        sei_types::transcript::ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    });
                let mut text = clean.text(&text.collect::<Vec<_>>().join("\n"), loss);
                if result.is_error {
                    text.insert_str(0, "[failed] ");
                }
                all.push(
                    json!({ "role": "tool", "tool_call_id": result.tool_call_id, "content": text }),
                );
            }
            // A summary by the harness is neither the user's nor the model's answer.
            _ => *loss.dropped.entry("summary".into()).or_default() += 1,
        }
    }
    all
}

fn plain(message: &Value) -> bool {
    message["tool_calls"].is_null() && message["role"] != "tool"
}

/// The last thing it said is what the work came to. Whatever was after that is left out.
fn answered(messages: &mut Vec<Value>) -> Result<(), &'static str> {
    if messages.first().is_none_or(|first| first["role"] != "user") {
        return Err("no_question");
    }
    let last = messages
        .iter()
        .rposition(|m| m["role"] == "assistant" && plain(m));
    messages.truncate(last.ok_or("no_answer")? + 1);
    Ok(())
}

fn trained(mut messages: Vec<Value>) -> Result<Value, &'static str> {
    answered(&mut messages)?;
    Ok(json!({ "messages": messages }))
}

/// Everything that was said before, and the answer that counted. How it got there is up to
/// whoever is evaluated.
fn evaluated(mut messages: Vec<Value>) -> Result<Value, &'static str> {
    answered(&mut messages)?;
    let ideal = messages.pop().ok_or("no_answer")?["content"].clone();
    let last = messages.iter().rposition(|m| m["role"] == "user");
    messages.truncate(last.ok_or("no_question")? + 1);
    messages.retain(plain);
    Ok(json!({ "input": messages, "ideal": ideal }))
}

/// Two answers to exactly the same question.
fn preferred(mut chosen: Vec<Value>, mut rejected: Vec<Value>) -> Result<Value, &'static str> {
    let more = |said: &[Value]| {
        let asked = said.iter().enumerate().filter(|(_, m)| m["role"] == "user");
        asked.map(|(at, _)| at).nth(1)
    };
    // The one that was not picked was told more after its first answer had failed.
    if let Some(at) = more(&rejected) {
        rejected.truncate(at);
    }
    answered(&mut chosen)?;
    answered(&mut rejected)?;
    if more(&chosen).is_some() {
        return Err("the_picked_one_was_told_more");
    }
    if chosen[0] != rejected[0] {
        return Err("not_the_same_question");
    }
    if chosen == rejected {
        return Err("the_same_answer");
    }
    let prompt = chosen.remove(0);
    rejected.remove(0);
    Ok(json!({ "prompt": [prompt], "chosen": chosen, "rejected": rejected }))
}

/// Both files or none, and never over one that is there.
fn write(out: &Path, format: &str, made: Made) -> Result<Value, SeiError> {
    let failed = |path: &Path, e: std::io::Error| {
        error(ErrorCode::Conflict, &format!("{}: {e}", path.display()))
    };
    fs::create_dir_all(out).map_err(|e| failed(out, e))?;
    let [rows, about] = ["jsonl", "meta.json"].map(|end| out.join(format!("{format}.{end}")));
    for path in [&rows, &about] {
        if path.symlink_metadata().is_ok() {
            let there = format!("{} is already there and was left alone", path.display());
            return Err(error(ErrorCode::Conflict, &there));
        }
    }
    let mut text = Vec::new();
    for row in &made.rows {
        text.extend(row.to_string().into_bytes());
        text.push(b'\n');
    }
    let meta = json!({
        "format": format, "rows": made.rows.len(), "left_out": made.left_out,
        "lost": { "dropped": made.loss.dropped, "changed": made.loss.transformed },
        "sha256": format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&text)),
        "made_at": jiff::Timestamp::now().to_string(), "sei_version": env!("CARGO_PKG_VERSION"),
        "note": "These are copies. What is purged from Sei later stays in them.",
    });
    let pretty = serde_json::to_vec_pretty(&meta).map_err(internal)?;
    for (path, bytes) in [(&rows, &text), (&about, &pretty)] {
        if let Err(e) = private(path, bytes) {
            // Unless somebody else just made the first one.
            if path == &about || e.kind() != std::io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&rows);
            }
            return Err(failed(path, e));
        }
    }
    Ok(json!({ "path": rows, "about": about, "meta": meta }))
}

fn private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: &str, text: &str) -> Value {
        let mut said =
            json!({ "kind": "message", "role": role, "text": text, "content_blocks": [] });
        if role == "assistant" {
            said["producer"] = json!({ "provider": "p", "api": "a", "model": "m" });
        }
        said
    }

    fn call(id: &str, command: &str) -> Value {
        json!({ "kind": "tool_call", "tool_call_id": id, "tool_name": "shell",
            "producer": { "provider": "p", "api": null, "model": null }, "namespace": "n",
            "input": { "command": command }, "input_is_raw_string": false })
    }

    fn result(id: &str, text: &str, is_error: bool) -> Value {
        json!({ "kind": "tool_result", "tool_call_id": id, "is_error": is_error, "exit_code": 1,
            "content_blocks": [{ "type": "text", "text": text }] })
    }

    fn told(all: Vec<Value>) -> (Vec<Value>, LossManifest) {
        let all = all.into_iter().map(|data| json!({ "data": data }));
        let all = all.map(|event| serde_json::from_value(event).unwrap());
        let mut loss = LossManifest::default();
        let all = native::portable(all.collect(), native::Format::Claude, &mut loss);
        let clean = Clean {
            secrets: Redactor::new(["synthetic-secret-1".to_owned()]),
            home: Some("/Users/you".into()),
        };
        (messages(all, &clean, &mut loss), loss)
    }

    #[test]
    fn examples_have_only_the_fields_that_trainers_know() {
        let (all, loss) = told(vec![
            message("system", "PRIVILEGED"),
            message("user", "Fix /Users/you/a, not synthetic-secret-1"),
            json!({ "kind": "thinking", "visibility": "readable", "text": "HIDDEN",
                "producer": { "provider": "p", "api": null, "model": null } }),
            message("assistant", "Looking"),
            call("vendor-1", "cat /Users/you/a"),
            call("vendor-2", "never answered"),
            result("vendor-1", "synthetic-secret-1", true),
            message("assistant", "Fixed"),
            message("user", "And b?"),
            message("assistant", "Both"),
            message("user", "And c?"),
            call("vendor-3", "late"),
            result("vendor-3", "after the answer", false),
        ]);
        let question = json!({ "role": "user", "content": "Fix ~/a, not [REDACTED]" });
        let end = json!({ "role": "assistant", "content": "Both" });
        let sft = trained(all.clone()).unwrap();
        assert_eq!(
            sft,
            json!({ "messages": [
                question,
                { "role": "assistant", "content": "Looking", "tool_calls": [{ "id": "call_1",
                    "type": "function",
                    "function": { "name": "shell", "arguments": "{\"command\":\"cat ~/a\"}" } }] },
                { "role": "tool", "tool_call_id": "call_1", "content": "[failed] [REDACTED]" },
                { "role": "assistant", "content": "Fixed" },
                { "role": "user", "content": "And b?" },
                end,
            ] })
        );
        assert_eq!(
            evaluated(all.clone()).unwrap(),
            json!({ "input": [question,
                { "role": "assistant", "content": "Fixed" }, { "role": "user", "content": "And b?" }],
                "ideal": "Both" })
        );
        for what in [
            "privileged",
            "thinking",
            "tool_side_missing",
            "tool_namespace",
        ] {
            assert!(loss.dropped.contains_key(what), "{what}: {loss:?}");
        }
        assert_eq!(loss.transformed.get("secret"), Some(&2), "{loss:?}");
        let first = told(vec![
            message("user", "Fix /Users/you/a, not synthetic-secret-1"),
            message("assistant", "good"),
        ])
        .0;
        assert_eq!(
            preferred(all.clone(), first.clone()),
            Err("the_picked_one_was_told_more")
        );
        // Of the other one, only what it did before that counts.
        let pair = preferred(first, all).unwrap();
        assert_eq!(
            pair["rejected"].as_array().unwrap().last().unwrap()["content"],
            "Fixed"
        );

        let one = |question: &str, answer: &str| {
            told(vec![
                message("user", question),
                message("assistant", answer),
            ])
            .0
        };
        assert_eq!(
            preferred(one("q", "good"), one("q", "bad")).unwrap(),
            json!({ "prompt": [{ "role": "user", "content": "q" }],
                "chosen": [{ "role": "assistant", "content": "good" }],
                "rejected": [{ "role": "assistant", "content": "bad" }] })
        );
        let not = |chosen, rejected| preferred(chosen, rejected).unwrap_err();
        assert_eq!(not(one("q", "a"), one("p", "b")), "not_the_same_question");
        assert_eq!(not(one("q", "a"), one("q", "a")), "the_same_answer");
        assert_eq!(
            trained(told(vec![message("user", "q")]).0),
            Err("no_answer")
        );
        assert_eq!(
            trained(told(vec![message("assistant", "a")]).0),
            Err("no_question")
        );
    }

    #[tokio::test]
    async fn a_purge_meanwhile_starts_it_again_and_at_last_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = StorePool::open(&dir.path().join("space")).unwrap();
        store.init_space().await.unwrap();
        let db = rusqlite::Connection::open(dir.path().join("space/sei.db")).unwrap();
        let clean = Clean {
            secrets: Redactor::new([]),
            home: None,
        };
        let mut n = 0;
        let purge = |n: u32, state: &str| {
            let sql = "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
                 VALUES('purge_outbox',?,?,'m','s',?)";
            db.execute(sql, (format!("purge/{n}"), n, state)).unwrap();
        };
        let once = gather(&store, "sft", None, &clean, || {
            n += 1;
            if n == 1 {
                purge(n, "completed");
            }
        });
        once.await.unwrap();
        assert_eq!(n, 2);
        let again = gather(&store, "sft", None, &clean, || {
            n += 1;
            purge(n, "completed");
        });
        let refused = again.await.map(drop).unwrap_err();
        assert_eq!((refused.code, n), (ErrorCode::Conflict, 2 + TRIES as u32));
        // While one is under way, nothing is read at all.
        purge(99, "pending");
        let refused = gather(&store, "sft", None, &clean, || panic!("nothing was read")).await;
        assert!(refused.is_err());
    }

    #[test]
    fn both_files_or_none_and_never_over_another() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("new");
        let made = || Made {
            rows: vec![json!({ "messages": [] })],
            ..Made::default()
        };
        write(&out, "sft", made()).unwrap();
        let rows = fs::read_to_string(out.join("sft.jsonl")).unwrap();
        assert_eq!(rows, "{\"messages\":[]}\n");
        fs::write(out.join("dpo.meta.json"), "mine").unwrap();
        for format in ["sft", "dpo"] {
            let refused = write(&out, format, made()).unwrap_err();
            assert!(
                refused.message.contains("left alone"),
                "{}",
                refused.message
            );
        }
        assert!(!out.join("dpo.jsonl").exists());
        assert_eq!(
            fs::read_to_string(out.join("dpo.meta.json")).unwrap(),
            "mine"
        );
        assert_eq!(fs::read_to_string(out.join("sft.jsonl")).unwrap(), rows);
    }
}
