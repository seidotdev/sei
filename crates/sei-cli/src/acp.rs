//! `sei acp`: an editor talks to a Bot over the Agent Client Protocol on stdin and stdout.
//!
//! Only frames of the protocol may go to stdout. The daemon has the conversation and the turn, so
//! an editor that leaves only stops watching.
use crate::{bot, call, fail, line, new_key, open, queue_line, request::Printer};
use agent_client_protocol::{
    Agent, Client, Stdio,
    schema::ProtocolVersion,
    v1::{self, Responder, schema as acp},
};
use sei_link::local::LinkError;
use sei_types::error::ErrorCode;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

/// Well before what an editor lends is taken back for want of a word from here.
const RENEW: Duration = Duration::from_secs(10);
/// How often to look whether an input's turn has started.
const LOOK: Duration = Duration::from_millis(100);

type Editor = v1::ConnectionTo<Client>;
type Said<T> = Result<T, String>;

/// A Bot as this editor has it open.
#[derive(Default)]
struct Session {
    /// The tool servers it lends, ready for the daemon.
    servers: Vec<Value>,
    /// How far its history was read here.
    cursor: Option<String>,
    /// Set while a prompt is answered.
    cancel: Option<watch::Sender<bool>>,
}

struct Gateway {
    home: PathBuf,
    /// The Bot that a new conversation is with.
    bot: String,
    sessions: Mutex<HashMap<String, Session>>,
    /// What is lent right now.
    leases: Mutex<Vec<String>>,
}

pub async fn serve(home: &Path, agent: &str) -> Result<(), (u8, String)> {
    let gateway = Arc::new(Gateway {
        home: home.to_owned(),
        bot: id(&bot::find(home, agent).await?),
        sessions: Mutex::default(),
        leases: Mutex::default(),
    });
    let [new, load, prompt, cancel] = std::array::from_fn(|_| gateway.clone());
    let served = Agent
        .v1()
        .name("sei")
        .on_receive_request(
            async move |_: acp::InitializeRequest,
                        to: Responder<acp::InitializeResponse>,
                        _: Editor| {
                let prompts = acp::PromptCapabilities::new().embedded_context(true);
                let can = acp::AgentCapabilities::new()
                    .load_session(true)
                    .prompt_capabilities(prompts);
                to.respond(
                    acp::InitializeResponse::new(ProtocolVersion::V1)
                        .agent_info(acp::Implementation::new("sei", env!("CARGO_PKG_VERSION")))
                        .agent_capabilities(can),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |asked: acp::NewSessionRequest,
                        to: Responder<acp::NewSessionResponse>,
                        _: Editor| {
                let id = new.bot.clone();
                let opened = new.open(&id, json!(asked.mcp_servers), &asked.cwd);
                to.respond_with_result(match opened {
                    Ok(()) => Ok(acp::NewSessionResponse::new(id)),
                    Err(why) => Err(wrong(why)),
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |asked: acp::LoadSessionRequest,
                        to: Responder<acp::LoadSessionResponse>,
                        editor: Editor| {
                let gateway = load.clone();
                editor.clone().spawn(async move {
                    let id = asked.session_id.to_string();
                    let opened = gateway.open(&id, json!(asked.mcp_servers), &asked.cwd);
                    let loaded = match opened {
                        Ok(()) => gateway.replay(&id, &editor).await,
                        Err(why) => Err(why),
                    };
                    let loaded = loaded.map(|()| acp::LoadSessionResponse::new());
                    to.respond_with_result(loaded.map_err(wrong))
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |asked: acp::PromptRequest,
                        to: Responder<acp::PromptResponse>,
                        editor: Editor| {
                let id = asked.session_id.to_string();
                // Here and not in the task, so that a cancel right behind it finds it.
                let begun = words(&json!(asked.prompt)).and_then(|text| {
                    let mut sessions = prompt.sessions.lock().unwrap();
                    let session = sessions
                        .get_mut(&id)
                        .ok_or("open this conversation first")?;
                    if session.cancel.is_some() {
                        return Err("the last message is still being answered".into());
                    }
                    let (cancel, cancelled) = watch::channel(false);
                    session.cancel = Some(cancel);
                    Ok((text, cancelled))
                });
                let (text, cancelled) = match begun {
                    Ok(begun) => begun,
                    Err(why) => return to.respond_with_error(wrong(why)),
                };
                let gateway = prompt.clone();
                editor.clone().spawn(async move {
                    let done = gateway.lend_and_send(&id, text, cancelled, &editor).await;
                    if let Some(session) = gateway.sessions.lock().unwrap().get_mut(&id) {
                        session.cancel = None;
                    }
                    let internal =
                        |why: String| agent_client_protocol::Error::internal_error().data(why);
                    to.respond_with_result(done.map(acp::PromptResponse::new).map_err(internal))
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |asked: acp::CancelNotification, _: Editor| {
                let sessions = cancel.sessions.lock().unwrap();
                let session = sessions.get(&asked.session_id.to_string());
                if let Some(running) = session.and_then(|session| session.cancel.as_ref()) {
                    running.send_replace(true);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await;
    // The editor is gone, and its tools with it. The turn goes on.
    let leases = std::mem::take(&mut *gateway.leases.lock().unwrap());
    for lease in leases {
        let _ = call(
            home,
            "mcp_temporary.detach",
            json!({ "lease": lease }),
            None,
        )
        .await;
    }
    served.map_err(|e| (1, e.to_string()))
}

fn id(bot: &Value) -> String {
    bot["id"].as_str().unwrap_or_default().to_owned()
}

fn wrong(why: String) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params().data(why)
}

fn told(e: LinkError) -> String {
    fail(e).1
}

/// A prompt as the text that a Bot takes.
fn words(blocks: &Value) -> Said<String> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut words = Vec::new();
    for block in blocks.as_array().into_iter().flatten() {
        words.push(match block["type"].as_str() {
            Some("text") => text(&block["text"]),
            Some("resource_link") => text(&block["uri"]),
            Some("resource") if block["resource"]["text"].is_string() => format!(
                "From {}:\n{}",
                text(&block["resource"]["uri"]),
                text(&block["resource"]["text"])
            ),
            _ => return Err("a Bot takes only text".into()),
        });
    }
    Ok(words.join("\n\n"))
}

/// What the daemon needs to start the tool servers that an editor names.
fn servers(given: &Value, cwd: &Path) -> Said<Vec<Value>> {
    let given = given.as_array().into_iter().flatten();
    given
        .map(|server| {
            let command = server["command"].as_str().ok_or_else(|| {
                "Sei takes only tool servers that run as a program on this machine; leave out \
                 those with a URL"
                    .to_owned()
            })?;
            let name = server["name"].as_str().unwrap_or_default();
            let fits = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
            let name: String = name
                .chars()
                .take(64)
                .map(|c| if fits(c) { c } else { '_' })
                .collect();
            let env = server["env"].as_array().into_iter().flatten();
            let env: serde_json::Map<String, Value> = env
                .filter_map(|one| Some((one["name"].as_str()?.to_owned(), one["value"].clone())))
                .collect();
            Ok(
                json!({ "name": name, "command": command, "args": server["args"], "env": env,
                "cwd": cwd }),
            )
        })
        .collect()
}

fn say(editor: &Editor, id: &str, text: String, user: bool) {
    if text.is_empty() {
        return;
    }
    let chunk = acp::ContentChunk::new(text.into());
    let update = match user {
        true => acp::SessionUpdate::UserMessageChunk(chunk),
        false => acp::SessionUpdate::AgentMessageChunk(chunk),
    };
    // An editor that left does not hear it.
    let _ = editor.send_notification(acp::SessionNotification::new(id.to_owned(), update));
}

impl Gateway {
    fn open(&self, id: &str, given: Value, cwd: &Path) -> Said<()> {
        let servers = servers(&given, cwd)?;
        let mut sessions = self.sessions.lock().unwrap();
        sessions.entry(id.to_owned()).or_default().servers = servers;
        Ok(())
    }

    /// Give the editor the whole conversation.
    async fn replay(&self, id: &str, editor: &Editor) -> Said<()> {
        // Only a Bot: a Session of a Task is somebody else's work.
        bot::find(&self.home, id).await.map_err(|(_, why)| why)?;
        let show = |event: &Value| {
            let text = event["payload_json"]["text"].as_str().unwrap_or_default();
            match event["kind"].as_str() {
                Some("message.user") => say(editor, id, format!("{text}\n\n"), true),
                Some("message.assistant") => say(editor, id, format!("{text}\n\n"), false),
                _ => {}
            }
        };
        let params = json!({ "target": id, "follow": false });
        let mut connection = open(&self.home).await.map_err(told)?;
        let shown = connection
            .call_streaming("session.attach", params, None, |topic, data| {
                if topic == "agent.event" {
                    show(&data["event"]);
                }
            })
            .await
            .map_err(told)?;
        self.reached(id, &shown);
        Ok(())
    }

    fn reached(&self, id: &str, shown: &Value) {
        if let Some(cursor) = shown["cursor"].as_str()
            && let Some(session) = self.sessions.lock().unwrap().get_mut(id)
        {
            session.cursor = Some(cursor.to_owned());
        }
    }

    /// Send one message, with what the editor lends for as long as it is answered.
    async fn lend_and_send(
        &self,
        id: &str,
        text: String,
        cancelled: watch::Receiver<bool>,
        editor: &Editor,
    ) -> Said<acp::StopReason> {
        let servers = self.sessions.lock().unwrap()[id].servers.clone();
        if servers.is_empty() {
            return self.send(id, text, None, cancelled, editor).await;
        }
        let params = json!({ "servers": servers });
        let lent = call(&self.home, "mcp_temporary.attach", params, None).await;
        let lease = lent.map_err(told)?["lease"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        self.leases.lock().unwrap().push(lease.clone());
        let renewing = async {
            loop {
                tokio::time::sleep(RENEW).await;
                // If that fails they are taken back, and the Bot is told so.
                let params = json!({ "lease": lease });
                let _ = call(&self.home, "mcp_temporary.renew", params, None).await;
            }
        };
        let done = tokio::select! {
            done = self.send(id, text, Some(&lease), cancelled, editor) => done,
            never = renewing => never,
        };
        self.leases.lock().unwrap().retain(|of| *of != lease);
        let _ = call(
            &self.home,
            "mcp_temporary.detach",
            json!({ "lease": lease }),
            None,
        )
        .await;
        done
    }

    async fn send(
        &self,
        id: &str,
        text: String,
        lease: Option<&str>,
        mut cancelled: watch::Receiver<bool>,
        editor: &Editor,
    ) -> Said<acp::StopReason> {
        let home = &self.home;
        let bot = bot::find(home, id).await.map_err(|(_, why)| why)?;
        let before = bot::open_tasks(home, &bot).await.map_err(|(_, why)| why)?;
        // Not as somebody at a terminal: what is suggested waits for an answer in Sei.
        let params = json!({ "target": id, "content": text, "tools": lease });
        let sent = call(home, "agent.send", params, Some(new_key()))
            .await
            .map_err(told)?;
        let item = json!({ "target": id, "queue_item_id": sent["queue_item_id"] });
        let look = async || {
            call(home, "agent.queue_list", item.clone(), None)
                .await
                .map_err(told)
        };
        let mut told_to_stop = false;
        let mut shown = Shown::default();
        let end = loop {
            // Seen before its history is read, so that nothing is missing from that.
            let entry = look().await?;
            let over = !entry["outcome"].is_null();
            match entry["status"].as_str() {
                Some("pending") => {
                    tokio::select! {
                        () = tokio::time::sleep(LOOK) => {}
                        () = async { drop(cancelled.wait_for(|c| *c).await) } => {
                            let params = json!({ "queue_item_id": item["queue_item_id"] });
                            // It may have started just now, and is stopped then.
                            call(home, "agent.queue_recall", params, None).await.map_err(told)?;
                        }
                    }
                    continue;
                }
                Some("dispatched") => {}
                _ if *cancelled.borrow() => break entry,
                _ => return Err(line(&queue_line(&entry))),
            }
            shown.from = entry["input_event_id"].as_str().map(str::to_owned);
            let watching = self.watch(id, &mut shown, editor);
            tokio::pin!(watching);
            loop {
                tokio::select! {
                    done = &mut watching => break done?,
                    () = async { drop(cancelled.wait_for(|c| *c).await) }, if !told_to_stop => {
                        told_to_stop = true;
                        let params = json!({ "session_id": crate::session_of(id) });
                        // Its end is seen all the same.
                        let _ = call(home, "session.stop", params, None).await;
                    }
                }
            }
            if over {
                break entry;
            }
        };
        if *cancelled.borrow() {
            return Ok(acp::StopReason::Cancelled);
        }
        if end["outcome"] != "succeeded" {
            return Err(line(&queue_line(&end)));
        }
        let after = bot::open_tasks(home, &bot).await.map_err(|(_, why)| why)?;
        for task in after
            .iter()
            .filter(|task| !before.iter().any(|b| b["id"] == task["id"]))
        {
            say(
                editor,
                id,
                format!("```\n{}\n```\n", bot::suggestion(&bot, task)),
                false,
            );
        }
        Ok(acp::StopReason::EndTurn)
    }

    /// Pass on what the turn says until it ends, or until something is missing.
    async fn watch(&self, id: &str, shown: &mut Shown, editor: &Editor) -> Said<()> {
        let cursor = self.sessions.lock().unwrap()[id].cursor.clone();
        let params = json!({ "target": id, "follow": true, "cursor": cursor });
        let mut connection = open(&self.home).await.map_err(told)?;
        let mut reached = Value::Null;
        let seen = connection
            .call_streaming("session.attach", params, None, |topic, data| {
                if topic == "stream.caught_up" {
                    reached = data.clone();
                }
                say(editor, id, shown.take(topic, data), false);
            })
            .await;
        self.reached(id, &reached);
        match seen {
            Ok(seen) => self.reached(id, &seen),
            Err(LinkError::Refused(e)) if e.code == ErrorCode::ResyncRequired => {
                self.sessions
                    .lock()
                    .unwrap()
                    .get_mut(id)
                    .expect("open")
                    .cursor = None;
                shown.printer.restart();
            }
            Err(e) => return Err(told(e)),
        }
        // Text may have been missed. Its committed whole comes with the next look.
        shown.printer.gap = false;
        Ok(())
    }
}

/// What of one turn the editor has.
#[derive(Default)]
struct Shown {
    printer: Printer,
    /// The message that the turn answers. What came before it, or comes of another one, is not
    /// part of the answer.
    from: Option<String>,
    mine: bool,
}

impl Shown {
    fn take(&mut self, topic: &str, data: &Value) -> String {
        let event = &data["event"];
        if topic == "agent.event" && event["kind"] == "message.user" {
            self.mine = event["id"].as_str() == self.from.as_deref();
        }
        let answers = topic == "agent.delta" || event["kind"] == "message.assistant";
        let mut out = Vec::new();
        if self.mine && answers {
            self.printer.show(topic, data, &mut out);
        }
        String::from_utf8(out).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_holds_no_other_turn_and_nothing_twice() {
        let mut shown = Shown {
            from: Some("evt_2".into()),
            ..Shown::default()
        };
        let event = |id: &str, kind: &str, text: &str| {
            json!({ "event": { "id": id, "kind": kind, "raw_event_id": format!("{id}#message"),
                "payload_json": { "text": text } } })
        };
        let delta = |block: &str, offset: usize, text: &str| json!({ "block": block, "revision": 0, "offset": offset, "text": text });
        let mut said = String::new();
        for (topic, data) in [
            ("agent.event", event("evt_1", "message.user", "earlier")),
            ("agent.event", event("a", "message.assistant", "old")),
            ("agent.event", event("evt_2", "message.user", "now")),
            ("agent.delta", delta("b", 0, "Hel")),
            ("agent.delta", delta("b", 3, "lo")),
            ("agent.event", event("b", "message.assistant", "Hello.")),
            ("agent.event", event("b", "message.assistant", "Hello.")),
            (
                "agent.event",
                event("evt_3", "message.user", "somebody else"),
            ),
            ("agent.delta", delta("c", 0, "not yours")),
        ] {
            said.push_str(&shown.take(topic, &data));
        }
        assert_eq!(said, "Hello.\n");
    }

    #[test]
    fn a_server_with_a_url_is_refused_and_a_name_is_made_to_fit() {
        let cwd = Path::new("/work");
        let given = json!([{ "name": "my files", "command": "/bin/x", "args": ["-a"],
            "env": [{ "name": "KEY", "value": "v" }] }]);
        let ready = servers(&given, cwd).unwrap();
        assert_eq!(
            ready,
            [
                json!({ "name": "my_files", "command": "/bin/x", "args": ["-a"],
                "env": { "KEY": "v" }, "cwd": "/work" })
            ]
        );
        let remote = json!([{ "type": "http", "name": "x", "url": "http://10.0.0.1/mcp" }]);
        assert!(servers(&remote, cwd).is_err());
        assert!(words(&json!([{ "type": "image", "data": "", "mimeType": "image/png" }])).is_err());
    }
}
