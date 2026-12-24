//! `sei acp` as an editor uses it: JSON-RPC lines on stdin and stdout.
use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin},
    sync::mpsc,
};

struct Editor {
    gateway: Child,
    stdin: Option<ChildStdin>,
    frames: mpsc::Receiver<Value>,
    /// What the Bot said, and what the user is shown to have said.
    said: String,
    asked: String,
    next: u64,
}

impl Editor {
    fn open(dir: &Path) -> Self {
        let mut gateway = command(dir, "hang", &["acp", "--agent", "reader"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (tell, frames) = mpsc::channel();
        let stdout = BufReader::new(gateway.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                // Anything that is not a frame fails whoever waits for one.
                let frame: Value = serde_json::from_str(&line).expect("only frames");
                assert_eq!(frame["jsonrpc"], "2.0", "{line}");
                let _ = tell.send(frame);
            }
        });
        let mut editor = Self {
            stdin: gateway.stdin.take(),
            gateway,
            frames,
            said: String::new(),
            asked: String::new(),
            next: 0,
        };
        let hello = json!({ "protocolVersion": 1, "clientCapabilities": {} });
        let about = editor.ask("initialize", hello);
        assert_eq!(about["result"]["agentCapabilities"]["loadSession"], true);
        editor
    }

    fn write(&mut self, frame: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{frame}").unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn answer(&mut self, id: u64) -> Value {
        loop {
            let frame = self.frames.recv_timeout(Duration::from_secs(90)).unwrap();
            if frame["id"] == id {
                return frame;
            }
            let update = &frame["params"]["update"];
            let text = update["content"]["text"].as_str().unwrap_or_default();
            match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => self.said.push_str(text),
                Some("user_message_chunk") => self.asked.push_str(text),
                _ => panic!("{frame}"),
            }
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.answer(id)
    }

    fn prompt(&mut self, session: &str, text: &str) -> u64 {
        let prompt = json!([{ "type": "text", "text": text }]);
        self.send(
            "session/prompt",
            json!({ "sessionId": session, "prompt": prompt }),
        )
    }
}

pub(super) fn has(dir: &Path, what: &str) -> bool {
    fs::read_dir(dir).unwrap().flatten().any(|entry| {
        let path = entry.path();
        match entry.file_type().unwrap() {
            kind if kind.is_dir() => has(&path, what),
            kind if kind.is_file() => fs::read(&path).is_ok_and(|bytes| {
                bytes
                    .windows(what.len())
                    .any(|part| part == what.as_bytes())
            }),
            _ => false,
        }
    })
}

#[test]
fn acp_gateway_keeps_stdout_pure_and_eof_detaches_without_killing_session() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let new = [
        "bot",
        "create",
        "reader",
        "--specialty",
        "Explains.",
        "--harness",
        "codex",
    ];
    let made = sei(
        home,
        "hang",
        &[&new[..], &["--projects", &project]].concat(),
    );
    assert!(made.status.success(), "{}", text(&made.stderr));
    let fixture = fake_codex().with_file_name("fake-mcp.py");
    let pids = home.join("mcp.pids");
    let key = "key-0123456789abcdef";
    let lends = json!([{ "name": "my notes", "command": fixture, "args": [],
        "env": [{ "name": "FAKE_MCP", "value": pids }, { "name": "FAKE_KEY", "value": key }] }]);
    let servers = || -> Vec<i64> {
        let said = fs::read_to_string(&pids).unwrap_or_default();
        said.split(' ').filter_map(|pid| pid.parse().ok()).collect()
    };

    let mut editor = Editor::open(home);
    let remote =
        json!([{ "type": "http", "name": "far", "url": "http://10.0.0.1/", "headers": [] }]);
    let refused = editor.ask("session/new", json!({ "cwd": home, "mcpServers": remote }));
    assert!(
        refused["error"]
            .to_string()
            .contains("leave out those with a URL"),
        "{refused}"
    );
    let opened = editor.ask("session/new", json!({ "cwd": home, "mcpServers": lends }));
    let session = opened["result"]["sessionId"].as_str().unwrap().to_owned();
    let place = home.join("space/bots").join(&session);

    // It uses what the editor lends, for this message. The key stays where it belongs.
    let uses = json!([{}, { "tool": "my_notes/echo", "arguments": { "text": "hi" } }]);
    let first = editor.prompt(
        &session,
        &format!("Look it up. fake:diary sei_editor_tool {uses}"),
    );
    let done = editor.answer(first);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert_eq!(editor.said, "Noted.\n");
    let told = fs::read_to_string(place.join("turns.log.diary")).unwrap();
    assert!(told.contains("hi ") && !told.contains(key), "{told}");
    let gone = |pids: &[i64]| pids.len() == 2 && !pids.iter().any(|pid| alive(*pid));
    assert!(gone(&servers()), "they end with the turn");
    assert!(!has(&home.join("space"), key) && !has(&home.join("space"), "fake-mcp.py"));

    // Work that it suggests waits, also when the message names the project.
    editor.said.clear();
    let task = json!({ "project": "demo", "title": "Add a page", "objective": "Say why." });
    let second = editor.prompt(
        &session,
        &format!("In demo. fake:diary sei_propose_task {task}"),
    );
    assert_eq!(editor.answer(second)["result"]["stopReason"], "end_turn");
    assert!(
        editor.said.contains("sei bot proposals approve reader"),
        "{}",
        editor.said
    );

    let third = editor.prompt(&session, "fake:hang");
    let at_work = || {
        let inputs = waiting(home, &session);
        inputs.iter().any(|(_, status)| status == "dispatched")
    };
    wait_for("the turn", at_work);
    editor.write(json!({ "jsonrpc": "2.0", "method": "session/cancel",
        "params": { "sessionId": session } }));
    assert_eq!(editor.answer(third)["result"]["stopReason"], "cancelled");

    // An editor that dies says nothing any more. What it lent ends for that, and the turn goes on.
    let slow = json!([{ "tool": "my_notes/slow" }]);
    fs::remove_file(&pids).unwrap();
    editor.prompt(&session, &format!("fake:diary sei_editor_tool {slow}"));
    wait_for("the tool server", || servers().len() == 2);
    let up = servers();
    editor.gateway.kill().unwrap();
    editor.gateway.wait().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    assert!(up.iter().all(|pid| alive(*pid)) && at_work());
    wait_for("the loan to end", || gone(&up));
    wait_for("the turn to end", || !at_work());
    let told = fs::read_to_string(place.join("turns.log.diary")).unwrap();
    assert!(told.contains("taken its tools back"), "{told}");

    // One that closes the pipe only stops watching.
    let mut editor = Editor::open(home);
    editor.ask("session/new", json!({ "cwd": home, "mcpServers": [] }));
    editor.prompt(&session, "Wait for it. fake:hold");
    wait_for("the turn", at_work);
    drop(editor.stdin.take());
    assert!(editor.gateway.wait().unwrap().success());
    assert!(at_work());
    fs::write(place.join("turns.log.go"), "").unwrap();
    wait_for("the turn to end", || !at_work());

    let mut editor = Editor::open(home);
    let open = json!({ "sessionId": session, "cwd": home, "mcpServers": [] });
    let loaded = editor.ask("session/load", open);
    assert!(loaded["error"].is_null(), "{loaded}");
    assert!(editor.asked.contains("Wait for it.") && editor.said.contains("Noted."));
    drop(editor.stdin.take());
    assert!(editor.gateway.wait().unwrap().success());
}
