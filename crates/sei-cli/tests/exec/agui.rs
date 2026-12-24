//! `/ag-ui` as an independent client uses it: the client half of a standard library, over the
//! Space's own socket, which knows nothing of Sei.
use super::*;
use ag_ui::client::{
    RunEnd, Thread,
    transport::{Transport, TransportFuture, TransportStream, decode_raw_events},
};
use ag_ui::{Context, Event, Message, RunAgentInput};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
};

pub(super) struct Reply {
    pub status: u16,
    pub kind: String,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    /// Every event of a run.
    pub fn events(&self) -> Vec<Value> {
        assert_eq!(self.status, 200, "{}", text(&self.body));
        let body = String::from_utf8(self.body.clone()).unwrap();
        assert!(!body.contains('\r'), "lines end with LF alone");
        (body.split("\n\n"))
            .filter_map(|frame| frame.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    }
}

/// One request over the Space's socket. The connection closes after it.
pub(super) fn http(dir: &Path, method: &str, path: &str, headers: &str, body: &str) -> Reply {
    let mut stream = asking(dir, method, path, headers, body);
    let mut said = Vec::new();
    stream.read_to_end(&mut said).unwrap();
    let split = said.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8(said[..split].to_vec()).unwrap();
    let mut rest = &said[split + 4..];
    let mut body = Vec::new();
    match head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        false => body.extend(rest),
        true => loop {
            let line = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let size = usize::from_str_radix(std::str::from_utf8(&rest[..line]).unwrap(), 16);
            let size = size.unwrap();
            if size == 0 {
                break;
            }
            body.extend(&rest[line + 2..line + 2 + size]);
            rest = &rest[line + 4 + size..];
        },
    }
    let kind = head
        .lines()
        .find_map(|line| line.strip_prefix("content-type: "))
        .unwrap_or_default();
    Reply {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        kind: kind.to_owned(),
        body,
    }
}

fn asking(dir: &Path, method: &str, path: &str, headers: &str, body: &str) -> UnixStream {
    let mut stream = UnixStream::connect(dir.join("space/daemon.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(90)))
        .unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: sei\r\nConnection: close\r\n{headers}\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    // It may be refused before all of it was sent.
    let _ = stream.write_all(request.as_bytes());
    stream
}

const JSON: &str = "Content-Type: application/json\r\nAccept: text/event-stream\r\n";

pub(super) fn run(dir: &Path, input: &Value) -> Reply {
    http(dir, "POST", "/ag-ui", JSON, &input.to_string())
}

/// What a client that knows Sei asks of the Space itself.
pub(super) fn operate(dir: &Path, kind: &str, operation: &str, id: &str, with: Value) -> Reply {
    let mut sei =
        json!({ "version": "1.0", "kind": kind, "operation": operation, "arguments": with });
    if !id.is_empty() {
        sei["operationId"] = json!(id);
    }
    run(
        dir,
        &json!({ "threadId": "system:test", "runId": "r", "protocolVersion": "1.0", "messages": [],
            "forwardedProps": { "sei": sei } }),
    )
}

/// Something to see, as a client gets it that can draw this catalog.
pub(super) fn panel(dir: &Path, catalog: &str, with: Value) -> Value {
    let can = json!({ "1.0": { "supportedCatalogIds": [catalog] } });
    let sei = json!({ "version": "1.0", "kind": "query", "operation": "panel.open",
        "arguments": with, "a2ui": { "a2uiRendererCapabilities": can } });
    let input = json!({ "threadId": "system:test", "runId": "r", "messages": [],
        "forwardedProps": { "sei": sei } });
    let events = run(dir, &input).events();
    assert_eq!(events[1]["type"], "ACTIVITY_SNAPSHOT", "{events:?}");
    events[1].clone()
}

/// How a standard client reaches a Space. All that is special is the socket.
#[derive(Clone)]
struct Local(PathBuf, Arc<Mutex<Vec<RunAgentInput>>>);

impl Transport for Local {
    fn run(&self, input: RunAgentInput) -> TransportFuture {
        let own = self.clone();
        Box::pin(async move {
            let reply = run(&own.0, &json!(input));
            own.1.lock().unwrap().push(input);
            let said = String::from_utf8_lossy(&reply.body);
            assert_eq!(
                (reply.status, &*reply.kind),
                (200, "text/event-stream"),
                "{said}"
            );
            let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>(reply.body)]);
            Ok(TransportStream::json(decode_raw_events(chunks)))
        })
    }
}

fn block_on<T>(what: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread();
    { runtime }.enable_all().build().unwrap().block_on(what)
}

pub(super) fn bot(home: &Path, name: &str, project: &str) -> PathBuf {
    let new = [
        "bot",
        "create",
        name,
        "--specialty",
        "Explains.",
        "--harness",
        "codex",
    ];
    let made = sei(home, "hang", &[&new[..], &["--projects", project]].concat());
    assert!(made.status.success(), "{}", text(&made.stderr));
    let shown = sei(home, "hang", &["bot", "status", name, "--json"]);
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    home.join("space/bots").join(shown["id"].as_str().unwrap())
}

#[test]
fn a_standard_client_talks_with_a_bot_and_nothing_is_sent_twice() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let _up = resident(home, &home.join("turns.log"));
    let place = bot(home, "reader", &project);
    // What the harness was sent, a message with several lines included.
    let turns = || -> Vec<String> {
        let sent = fs::read_to_string(place.join("turns.log.sent")).unwrap_or_default();
        sent.split("prompt:").skip(1).map(str::to_owned).collect()
    };

    let runs = Arc::default();
    let mut thread = Thread::new(Local(home.to_owned(), Arc::clone(&runs)), "@reader");
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    thread.on_event(move |event| seen.lock().unwrap().push(event.clone()));
    thread.set_context([Context::new("page", "Settings")]);
    for n in 1..=2 {
        let report = block_on(
            thread
                .send(format!("question {n}"))
                .unwrap()
                .collect_report(),
        );
        assert!(
            matches!(report.end, RunEnd::Success { .. }),
            "{:?}",
            report.end
        );
    }
    // The library checked the order of all events. This is what it made of them.
    let said: Vec<&str> = (thread.messages().iter())
        .filter_map(|message| match message {
            Message::Assistant(said) => said.content.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(said.len(), 2, "{:?}", thread.messages());
    assert!(said.iter().all(|said| *said == "done"), "{said:?}");
    let started = |event: &Event| match event {
        Event::RunStarted(started) => started.protocol_version.clone(),
        _ => None,
    };
    let versions: Vec<_> = events.lock().unwrap().iter().filter_map(started).collect();
    assert_eq!(versions, ["1.0", "1.0"]);
    let asked = turns();
    assert_eq!(asked.len(), 2);
    assert!(asked[0].contains("question 1") && asked[0].contains("page: Settings"));
    assert!(
        !asked[1].contains("question 1"),
        "it knows that already: {}",
        asked[1]
    );

    // The client lost the answer, and sends the same history as a new run: the same answer, and
    // nothing runs again. With other words the message is another one.
    let mut again = json!(runs.lock().unwrap()[1]);
    again["runId"] = json!("run-again");
    let events = run(home, &again).events();
    let deltas = events.iter().filter_map(|e| e["delta"].as_str());
    assert!(deltas.collect::<String>().contains("done"), "{events:?}");
    assert_eq!(events.last().unwrap()["type"], "RUN_FINISHED");
    let last = again["messages"].as_array().unwrap().len() - 1;
    again["messages"][last]["content"] = json!("something else");
    let refused = run(home, &again);
    assert_eq!(refused.status, 409, "{}", text(&refused.body));
    assert_eq!(turns().len(), 2);

    // A turn that fails after the start says so in the stream, and is not told as done.
    let message = json!([{ "id": "m8", "role": "user", "content": r#"fake:error {"message":"out of room"}"# }]);
    let failing = json!({ "threadId": "@reader", "runId": "r8", "messages": message });
    let events = run(home, &failing).events();
    assert_eq!(events.last().unwrap()["type"], "RUN_ERROR", "{events:?}");
    assert!(events.iter().all(|event| event["type"] != "RUN_FINISHED"));

    // A client that goes in the middle ends nothing.
    let message = json!([{ "id": "m9", "role": "user", "content": "fake:hang please" }]);
    let input = json!({ "threadId": "@reader", "runId": "r9", "messages": message });
    let mut gone = asking(home, "POST", "/ag-ui", JSON, &input.to_string());
    let mut start = [0; 512];
    let read = gone.read(&mut start).unwrap();
    assert!(text(&start[..read]).contains("200 OK"));
    drop(gone);
    wait_for("the turn to go on", || turns().len() == 4);
    let shown = operate(
        home,
        "query",
        "agent.queue_list",
        "",
        json!({ "target": "@reader" }),
    );
    let shown = shown.events();
    let items = shown.last().unwrap()["result"]["items"].clone();
    assert_eq!(items[0]["status"], "dispatched", "{items}");
    let target = items[0]["session_id"].clone();
    let watching = {
        let (home, input) = (home.to_owned(), input.clone());
        std::thread::spawn(move || run(&home, &input).events())
    };
    let stopped = operate(
        home,
        "command",
        "session.stop",
        "op-1",
        json!({ "session_id": target }),
    );
    assert_eq!(stopped.events().last().unwrap()["type"], "RUN_FINISHED");
    let end = watching.join().unwrap().pop().unwrap();
    assert_eq!(end["outcome"]["type"], "cancelled", "{end}");
}

#[test]
fn what_is_not_a_run_is_refused_before_one_starts() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let _up = resident(home, &home.join("turns.log"));
    let refused = |reply: Reply, status: u16| {
        assert_eq!(reply.status, status, "{}", text(&reply.body));
        assert_eq!(reply.kind, "application/json");
        let why = reply.json()["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!why.is_empty());
        why
    };
    let about = http(home, "GET", "/ag-ui/capabilities", "", "").json();
    let sei = &about["custom"]["sei"];
    assert_eq!(sei["versions"], json!(["1.0"]));
    // What it says it can do is there, for all of it.
    for operation in sei["query"].as_array().unwrap() {
        let reply = operate(home, "query", operation.as_str().unwrap(), "", json!({}));
        let said = text(&reply.body);
        assert!(!said.contains("unknown method"), "{operation}: {said}");
    }
    refused(http(home, "GET", "/ag-ui", "", ""), 405);
    refused(http(home, "GET", "/", "", ""), 404);
    let good = json!({ "threadId": "@sei", "runId": "r1", "messages": [] });
    refused(http(home, "POST", "/ag-ui", "", &good.to_string()), 415);
    let other = "Content-Type: application/json\r\nAccept: application/x-protobuf\r\n";
    refused(http(home, "POST", "/ag-ui", other, &good.to_string()), 406);
    refused(http(home, "POST", "/ag-ui", JSON, "{"), 400);
    refused(
        http(home, "POST", "/ag-ui", JSON, &"[".repeat(5 << 20)),
        413,
    );
    let with = |name: &str, value: Value| {
        let mut input = good.clone();
        input[name] = value;
        run(home, &input)
    };
    let why = refused(with("runId", json!(7)), 400);
    assert!(why.contains("/runId"), "{why}");
    refused(with("protocolVersion", json!("2.0")), 400);
    assert!(refused(with("messages", json!([])), 400).contains("last message"));
    // A thread of the system never ends up in a conversation, nor does an operation.
    let said = json!([{ "id": "m", "role": "user", "content": "hello" }]);
    let mut input = good.clone();
    input["threadId"] = json!("system:projects");
    input["messages"] = said.clone();
    refused(run(home, &input), 400);
    let mut asked = json!({ "version": "1.0", "kind": "query", "operation": "project.list" });
    let mut input = good.clone();
    input["messages"] = said.clone();
    input["forwardedProps"] = json!({ "sei": asked });
    refused(run(home, &input), 400);
    refused(operate(home, "query", "project.invent", "", json!({})), 400);
    // A command is one, with an ID of its own, or it is not done.
    let away = json!({ "mode": "afk" });
    for kind in ["query", "observe", "command"] {
        let reply = operate(home, kind, "attention.set_mode", "", away.clone());
        refused(reply, 400);
    }
    asked["version"] = json!("2.0");
    input["messages"] = json!([]);
    input["threadId"] = json!("system:projects");
    input["forwardedProps"] = json!({ "sei": asked });
    assert!(refused(run(home, &input), 400).contains("1.0"));
    // Its own refusals have a status too, as long as nothing has started.
    let unknown = json!({ "session_id": "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV" });
    let why = operate(home, "command", "session.stop", "op-0", unknown);
    assert!((400..500).contains(&why.status), "{}", why.status);

    // What is new to this version is left out, and that is said.
    let mut input = json!({ "threadId": "system:projects", "runId": "r2", "messages": [],
        "protocolVersion": "1.9", "novel": 1 });
    input["forwardedProps"] =
        json!({ "sei": { "version": "1.0", "kind": "query", "operation": "project.list" } });
    let events = run(home, &input).events();
    let kinds: Vec<&Value> = events.iter().map(|event| &event["type"]).collect();
    assert_eq!(kinds, ["RUN_STARTED", "CUSTOM", "RUN_FINISHED"]);
    assert_eq!(events[0]["protocolVersion"], "1.0");
    let warned = events[1]["value"].to_string();
    assert!(
        warned.contains("/novel") && warned.contains("AG-UI 1.0"),
        "{warned}"
    );
    assert!(events[2]["result"].to_string().contains(&project));
    // No model had a part in any of it.
    assert!(sent(&home.join("turns.log")).is_empty());

    // A message that cannot be sent yet fails after the start, and stays in the queue.
    let mut input = good.clone();
    input["threadId"] = json!("7f0d6b0e-1b7e-4b1f-9f43-0a8a5f8e2a11");
    input["messages"] = said;
    let reply = run(home, &input);
    let told = text(&reply.body);
    assert!(reply.status == 409 || told.contains("RUN_ERROR"), "{told}");
}

/// What is told on a connection that stays open. Dropped, the client is gone.
pub(super) struct Watching(UnixStream, Arc<Mutex<Vec<Value>>>);

impl Watching {
    pub(super) fn new(home: &Path, operation: &str, with: Value) -> Self {
        Self::drawing(home, operation, with, Value::Null)
    }

    /// The same for a client that can draw something.
    pub(super) fn drawing(home: &Path, operation: &str, with: Value, can: Value) -> Self {
        let mut sei = json!({ "version": "1.0", "kind": "observe", "operation": operation, "arguments": with });
        if !can.is_null() {
            sei["a2ui"] = json!({ "a2uiRendererCapabilities": can });
        }
        let input = json!({ "threadId": "system:watch", "runId": "w", "messages": [],
            "forwardedProps": { "sei": sei } });
        let stream = asking(home, "POST", "/ag-ui", JSON, &input.to_string());
        let told = Arc::<Mutex<Vec<Value>>>::default();
        let (from, to) = (stream.try_clone().unwrap(), Arc::clone(&told));
        std::thread::spawn(move || {
            for line in std::io::BufRead::lines(std::io::BufReader::new(from)).map_while(Result::ok)
            {
                assert!(!line.contains("\"error\":{"), "{line}");
                if let Some(event) = line.strip_prefix("data: ") {
                    to.lock()
                        .unwrap()
                        .push(serde_json::from_str(event).unwrap());
                }
            }
        });
        Self(stream, told)
    }

    fn told(&self) -> Vec<Value> {
        self.1.lock().unwrap().clone()
    }

    pub(super) fn of(&self, kind: &str) -> Vec<Value> {
        let of = |event: &Value| event["type"] == kind || event["name"] == kind;
        self.told().into_iter().filter(of).collect()
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

#[test]
fn whoever_looks_sees_every_message_once_and_goes_on_where_it_was() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let _up = resident(home, &home.join("turns.log"));
    let place = bot(home, "reader", &project);
    let turns = || {
        let sent = fs::read_to_string(place.join("turns.log.sent")).unwrap_or_default();
        sent.matches("prompt:").count()
    };
    // The IDs of what a turn said, as the client that asked was told them.
    let ask = |n: usize| -> Vec<Value> {
        let message =
            json!([{ "id": format!("m{n}"), "role": "user", "content": format!("question {n}") }]);
        let input = json!({ "threadId": "@reader", "runId": format!("r{n}"), "messages": message });
        let events = run(home, &input).events();
        assert_eq!(events.last().unwrap()["type"], "RUN_FINISHED", "{events:?}");
        let start = |e: &&Value| e["type"] == "TEXT_MESSAGE_START";
        events
            .iter()
            .filter(start)
            .map(|e| e["messageId"].clone())
            .collect()
    };
    let mut answers = ask(1);
    answers.extend(ask(2));

    // The past comes at once, with the same names as it had then.
    let first = Watching::new(home, "session.follow", json!({ "target": "@reader" }));
    wait_for("the past", || !first.of("dev.sei.reached").is_empty());
    let past = first.of("MESSAGES_SNAPSHOT").remove(0)["messages"].clone();
    let past = past.as_array().unwrap();
    let of = |role: &str| -> Vec<Value> {
        let of = past.iter().filter(|m| m["role"] == role);
        of.map(|m| m["id"].clone()).collect()
    };
    assert_eq!(of("assistant"), answers, "{past:?}");
    assert_eq!(of("user").len(), 2);
    assert!(
        past.to_vec()
            .iter()
            .any(|m| m["content"].as_str().unwrap().contains("question 1"))
    );

    // Then what happens, turn after turn, also what another client asks for.
    for n in 3..=4 {
        answers = ask(n);
        wait_for("what it said", || {
            let ends = first.of("TEXT_MESSAGE_END");
            answers
                .iter()
                .all(|id| ends.iter().any(|end| end["messageId"] == *id))
        });
    }
    let said = |watching: &Watching, id: &Value| -> String {
        let parts = watching.of("TEXT_MESSAGE_CONTENT");
        let parts = parts.iter().filter(|part| part["messageId"] == *id);
        parts.map(|part| part["delta"].as_str().unwrap()).collect()
    };
    assert_eq!(said(&first, &answers[0]), "done");
    let starts = first.of("TEXT_MESSAGE_START");
    let asked: Vec<_> = starts.iter().filter(|e| e["role"] == "user").collect();
    assert_eq!(asked.len(), 2, "{starts:?}");
    assert!(said(&first, &asked[0]["messageId"]).contains("question 3"));
    assert_eq!(first.of("MESSAGES_SNAPSHOT").len(), 1);

    // It loses the connection. From where it was there is only what it does not know yet.
    let reached = first.of("dev.sei.reached").pop().unwrap()["value"].clone();
    drop(first);
    answers = ask(5);
    let again =
        json!({ "target": "@reader", "cursor": reached["cursor"], "input": reached["input"] });
    let second = Watching::new(home, "session.follow", again.clone());
    wait_for("what was missed", || said(&second, &answers[0]) == "done");
    let told = json!(second.told()).to_string();
    assert!(
        second.of("MESSAGES_SNAPSHOT").is_empty() && !told.contains("question 4"),
        "{told}"
    );
    let observe = |with: Value| operate(home, "observe", "session.follow", "", with).status;
    assert_eq!(
        observe(json!({ "target": "@reader", "cursor": reached["cursor"] })),
        400
    );
    // A place in one conversation is none in another.
    bot(home, "other", &project);
    let message = json!([{ "id": "m1", "role": "user", "content": "hello" }]);
    run(
        home,
        &json!({ "threadId": "@other", "runId": "r", "messages": message }),
    );
    let mut elsewhere = again;
    elsewhere["target"] = json!("@other");
    assert_eq!(observe(elsewhere), 409);
    assert_eq!(turns(), 5, "to look is not to ask");
}

#[test]
fn one_run_watches_many_things_and_the_end_of_one_is_not_the_end_of_all() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let _up = resident(home, &home.join("turns.log"));
    for name in ["left", "right"] {
        bot(home, name, &project);
    }
    let session =
        |name: &str| json!({ "operation": "session.attach", "arguments": { "target": name } });
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let feed = json!({ "operation": "feed.watch", "arguments": { "cards": true } });
    // The last one did not ask for the cards, and does not get them.
    let plain = json!({ "operation": "feed.watch" });
    let all = json!({ "resources": [feed, session("@left"), session("@right"), plain] });
    let watching = Watching::new(home, "watch", all);
    let heard = |n: usize, text: &str| {
        let events = watching.of("dev.sei.agent.event");
        let of = events.iter().filter(|e| e["value"]["resource"] == n);
        of.filter(|e| e.to_string().contains(text)).count()
    };
    for n in 1..=2 {
        for name in ["left", "right"] {
            let message = json!([{ "id": format!("m{n}"), "role": "user", "content": format!("{name} asks {n}") }]);
            run(
                home,
                &json!({ "threadId": format!("@{name}"), "runId": "r", "messages": message }),
            );
        }
        wait_for("both to be told", || {
            heard(1, &format!("left asks {n}")) == 1 && heard(2, &format!("right asks {n}")) == 1
        });
    }
    assert_eq!((heard(1, "right asks"), heard(2, "left asks")), (0, 0));
    // The feed as it is now, and again each time that it changed.
    let needs = || {
        let lists = watching.of("dev.sei.feed.cards");
        let last = &lists.last()?["value"];
        assert_eq!(last["resource"], 0);
        last["data"]["needs_you"].as_u64()
    };
    wait_for("the empty feed", || needs() == Some(0));
    let task = tasks::create(home, &project, &["Release fake:ask"]);
    assert_eq!(tasks::run(home, &task, &[]).0, 3);
    wait_for("the question", || needs() == Some(1));
    let gate = sei(home, "hang", &["gate", "list", "--json"]);
    let gate: Value = serde_json::from_slice(&gate.stdout).unwrap();
    let id = gate[0]["gate_id"].as_str().unwrap();
    let odd = json!({ "gate_id": id, "answer": "maybe" });
    assert_eq!(
        operate(home, "command", "gate.resolve", "g", odd).status,
        400
    );
    let deny = sei(home, "hang", &["gate", "deny", id]);
    assert!(deny.status.success(), "{}", text(&deny.stderr));
    let denied = || {
        let lists = watching.of("dev.sei.feed.cards");
        !lists.last().unwrap().to_string().contains(id)
    };
    wait_for("the answer", denied);
    let lists = watching.of("dev.sei.feed.cards").len();
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        watching.of("dev.sei.feed.cards").len(),
        lists,
        "nothing new"
    );
    let refused = |with: Value| operate(home, "observe", "watch", "", with).status;
    assert_eq!(refused(json!({ "resources": [] })), 400);
    assert_eq!(
        refused(json!({ "resources": [{ "operation": "session.stop" }] })),
        400
    );
    let many: Vec<Value> = (0..300).map(|_| session("@left")).collect();
    assert_eq!(refused(json!({ "resources": many })), 400);
    let none = json!({ "resources": [session("@nobody")] });
    assert!((400..500).contains(&refused(none)));
}

#[test]
fn a_command_sent_again_is_done_once_also_when_the_daemon_was_killed_in_between() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let mut up = Some(resident(home, &home.join("turns.log")));
    // One that keeps no receipt by itself.
    let results = |id: &str, share: Value| {
        let with = json!({ "project_id": project, "share": share });
        operate(home, "command", "project.results", id, with)
    };
    let shares = |reply: &Reply| reply.events().last().unwrap()["result"]["share"].clone();
    assert_eq!(shares(&results("op-1", json!(true))), true);
    assert_eq!(shares(&results("op-2", json!(false))), false);
    // The answer is that of then, and nothing is set back.
    assert_eq!(shares(&results("op-1", json!(true))), true);
    assert_eq!(shares(&results("op-3", Value::Null)), false);
    assert_eq!(results("op-1", json!(false)).status, 409);
    let other = json!({ "project_id": project });
    assert_eq!(
        operate(home, "command", "project.remove", "op-1", other).status,
        409
    );
    assert_eq!(
        shares(&results("op-4", Value::Null)),
        false,
        "it is still there"
    );
    // What was refused was not done, so its ID is not used up.
    let nobody = json!({ "project_id": "prj_nobody" });
    let odd = || operate(home, "command", "project.results", "op-5", nobody.clone());
    assert_eq!((odd().status, odd().status), (400, 400));
    let result = "nothing that is there";
    let gone = json!({ "result": result, "holds": true });
    let judge = || operate(home, "command", "result.judge", "op-6", gone.clone());
    let (first, second) = (judge(), judge());
    assert!(first.status >= 400, "{}", text(&first.body));
    assert_eq!(text(&first.body), text(&second.body));

    // Killed at different moments, there is one Task for each ID, or none and then it is made.
    for n in 0..6u64 {
        let with = json!({ "project_id": project, "kind": "task", "title": format!("task {n}"),
            "objective": "it is done" });
        let sei = json!({ "version": "1.0", "kind": "command", "operation": "work_item.create",
            "operationId": format!("make-{n}"), "arguments": with });
        let input = json!({ "threadId": "system:tasks", "runId": "r", "messages": [],
            "forwardedProps": { "sei": sei } });
        let cut = asking(home, "POST", "/ag-ui", JSON, &input.to_string());
        std::thread::sleep(Duration::from_millis(n * 3));
        signal(daemon_pid(home), nix::sys::signal::Signal::SIGKILL);
        drop(cut);
        std::mem::forget(up.take());
        up = Some(resident(home, &home.join("turns.log")));
        let again = operate(
            home,
            "command",
            "work_item.create",
            &format!("make-{n}"),
            with,
        );
        assert_eq!(again.events().last().unwrap()["type"], "RUN_FINISHED");
        let board = super::sei(home, "hang", &["tasks", "board", "--json"]);
        assert_eq!(
            text(&board.stdout)
                .matches(&format!("\"task {n}\""))
                .count(),
            1
        );
    }

    // What is taken back is given back once, and is kept nowhere after that.
    bot(home, "reader", &project);
    let say = |id: &str, what: &str| {
        let with = json!({ "target": "@reader", "content": what, "background": true });
        let sent = operate(home, "command", "agent.send", id, with);
        sent.events().pop().unwrap()["result"]["queue_item_id"].clone()
    };
    say("busy", "fake:hang");
    let item = json!({ "queue_item_id": say("waits", "never mind") });
    let recall = || operate(home, "command", "agent.queue_recall", "back", item.clone());
    assert!(text(&recall().body).contains("never mind"));
    assert_eq!(recall().status, 409);
    drop(up);
}

/// A daemon that also has the protocols which are only there for tests.
pub(super) fn tested(home: &Path) -> Resident {
    let out = command(home, "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", home.join("turns.log"))
        .env("SEI_TEST_PROTOCOLS", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    Resident(home.to_owned())
}

fn protocols(home: &Path, args: &[&str]) -> (Value, String) {
    let out = sei(
        home,
        "hang",
        &[&["daemon", "protocols", "--json"], args].concat(),
    );
    let now = serde_json::from_slice(&out.stdout).unwrap_or_default();
    (now, text(&out.stderr))
}

fn state(home: &Path, version: &str) -> String {
    let (now, said) = protocols(home, &[]);
    let all = now["protocols"]
        .as_array()
        .unwrap_or_else(|| panic!("{said}"));
    let one = all.iter().find(|one| {
        format!(
            "{}@{}",
            one["protocol"].as_str().unwrap(),
            one["version"].as_str().unwrap()
        ) == version
    });
    let one = one.unwrap();
    format!("{} {}", one["state"].as_str().unwrap(), one["default"])
}

/// What the client gets until the connection ends, and whether that was a proper end.
fn rest(mut stream: UnixStream) -> (String, bool) {
    let mut said = Vec::new();
    let _ = stream.read_to_end(&mut said);
    let said = text(&said);
    let whole = said.ends_with("0\r\n\r\n");
    (said, whole)
}

#[test]
fn a_version_of_the_protocol_takes_over_and_is_taken_out_while_all_work_goes_on() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let up = tested(home);
    let place = bot(home, "reader", &project);
    let versions = |version: Option<&str>| {
        let mut input = json!({ "threadId": "system:x", "runId": "r", "messages": [],
            "forwardedProps": { "sei": { "version": "1.0", "kind": "query", "operation": "bot.list" } } });
        if let Some(version) = version {
            input["protocolVersion"] = json!(version);
        }
        let reply = run(home, &input);
        match reply.status {
            200 => reply.events()[0]["protocolVersion"]
                .as_str()
                .unwrap()
                .to_owned(),
            status => status.to_string(),
        }
    };
    assert_eq!(state(home, "ag-ui@1.0"), "available true");
    assert_eq!(state(home, "ag-ui@1.2"), "failed false");
    assert_eq!(state(home, "ag-ui@1.3"), "failed false");
    assert_eq!(
        [
            versions(None),
            versions(Some("1.1")),
            versions(Some("1.0")),
            versions(Some("2.0")),
            versions(Some("3.0"))
        ],
        ["1.0", "1.1", "1.0", "2.0", "400"]
    );
    // One that does not get ready changes nothing.
    let (_, said) = protocols(home, &["use", "ag-ui@1.2"]);
    assert!(said.contains("made to fail"), "{said}");
    assert_eq!(versions(None), "1.0");

    // What is being told stays as it is while another one takes over.
    let watch = json!({ "threadId": "system:x", "runId": "r", "messages": [], "protocolVersion": "1.0",
        "forwardedProps": { "sei": { "version": "1.0", "kind": "observe", "operation": "feed.watch" } } });
    let turn = json!({ "threadId": "@reader", "runId": "r", "protocolVersion": "1.0",
        "messages": [{ "id": "m1", "role": "user", "content": "fake:hang please" }] });
    let running = asking(home, "POST", "/ag-ui", JSON, &turn.to_string());
    wait_for("the turn to run", || place.join("turns.log.sent").exists());
    protocols(home, &["use", "ag-ui@1.1"]);
    assert_eq!(
        (versions(None), state(home, "ag-ui@1.1")),
        ("1.1".into(), "available true".into())
    );
    let watching = asking(home, "POST", "/ag-ui", JSON, &watch.to_string());
    std::thread::sleep(Duration::from_secs(2));

    // To stop the old one ends what is only watched, and waits for the turn.
    let (now, said) = protocols(home, &["stop", "ag-ui@1.0"]);
    assert_eq!(now["in_use"], 1, "{said}");
    let (said, whole) = rest(watching);
    assert!(said.contains("RUN_STARTED") && !whole, "{said}");
    assert_eq!(
        versions(Some("1.0")),
        "1.1",
        "nothing new goes to the old one"
    );
    // Taken out for good, the turn is not told any further. It goes on all the same.
    protocols(home, &["withdraw", "ag-ui@1.0"]);
    let (said, whole) = rest(running);
    assert!(
        said.contains("RUN_STARTED") && !said.contains("RUN_FINISHED") && !whole,
        "{said}"
    );
    let queue = || {
        let list = operate(
            home,
            "query",
            "agent.queue_list",
            "",
            json!({ "target": "@reader" }),
        );
        list.events().pop().unwrap()["result"].to_string()
    };
    assert!(queue().contains("dispatched"), "{}", queue());

    // Another protocol altogether does the same work, with nothing of it known elsewhere.
    let plain = |body: Value| http(home, "POST", "/plain", JSON, &body.to_string());
    let done = |id: &str| {
        json!({ "to": "system", "do": { "version": "1.0", "kind": "command",
        "operation": "bot.create", "operationId": id, "arguments": { "slug": "second",
        "specialty": "Helps.", "harness": "codex" } } })
    };
    let made = plain(done("op-1")).events().pop().unwrap()["done"].clone();
    assert!(made.is_object(), "{made}");
    // The same command is the same one in any protocol, and another one under its name is refused.
    let with = json!({ "slug": "second", "specialty": "Helps.", "harness": "codex" });
    let again = operate(home, "command", "bot.create", "op-1", with);
    assert_eq!(again.events().pop().unwrap()["result"], made);
    let other = json!({ "slug": "third", "specialty": "Helps.", "harness": "codex" });
    let other = operate(home, "command", "bot.create", "op-1", other);
    assert_eq!(
        (other.status, &other.json()["error"]["code"]),
        (409, &json!("CONFLICT_IDEMPOTENCY"))
    );
    // What breaks in reading holds up nobody, and does nothing.
    let broken = plain(json!({ "to": "@second", "id": "panics", "say": "x" }));
    assert_eq!(broken.status, 500);
    let slow = plain(json!({ "to": "@second", "id": "hangs", "say": "x" }));
    assert_eq!(slow.status, 400);
    assert_eq!(versions(None), "1.1");
    // One that says more than a client could take ends there, and the turn stays as it was.
    let huge = plain(json!({ "to": "@second", "id": "huge", "say": "hello" }));
    assert!(huge.body.len() < 1 << 20);
    let end = huge.events().pop().unwrap();
    assert!(
        end["failed"].as_str().unwrap().contains("too large"),
        "{end}"
    );
    let sent = operate(
        home,
        "query",
        "agent.queue_list",
        "",
        json!({ "target": "@second" }),
    );
    let sent = sent.events().pop().unwrap()["result"].to_string();
    assert!(!sent.contains("que_"), "{sent}");

    // With the last one gone there is nothing to ask, but one can still see that.
    protocols(home, &["withdraw", "plain@1.0"]);
    protocols(home, &["withdraw", "ag-ui@2.0"]);
    protocols(home, &["withdraw", "ag-ui@1.1"]);
    let sees = || http(home, "GET", "/ag-ui/capabilities", "", "").json()["custom"]["sei"].clone();
    assert_eq!(
        (&sees()["interactions"], &sees()["query"]),
        (&json!([]), &json!([]))
    );
    assert_eq!(versions(None), "503");
    assert_eq!(
        http(home, "POST", "/ag-ui/capabilities", JSON, "{}").status,
        405
    );
    // This machine still manages, stops and recovers everything, also after a restart.
    assert!(sei(home, "hang", &["estop"]).status.success());
    drop(up);
    let up = tested(home);
    assert_eq!(versions(None), "503");
    assert_eq!(state(home, "ag-ui@1.1"), "withdrawn false");
    protocols(home, &["restore", "ag-ui@1.1"]);
    assert_eq!(versions(None), "1.1");
    drop(up);
    let _up = tested(home);
    assert_eq!(versions(None), "1.1", "it is back for good");
}
