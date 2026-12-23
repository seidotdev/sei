//! `sei mcp serve` as another program uses it: JSON-RPC lines on stdin and stdout.
use super::tasks::{ready, run};
use super::*;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout},
};

struct Program {
    server: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Program {
    fn open(dir: &Path, name: &str) -> Self {
        let mut server = command(dir, "hang", &["mcp", "serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut program = Self {
            stdin: server.stdin.take().unwrap(),
            stdout: BufReader::new(server.stdout.take().unwrap()),
            server,
            next: 0,
        };
        let hello = json!({ "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": name, "version": "1" } });
        assert_eq!(
            program.ask("initialize", hello)["result"]["serverInfo"]["name"],
            "sei"
        );
        let ready = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        writeln!(program.stdin, "{ready}").unwrap();
        program
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let asked =
            json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params });
        writeln!(self.stdin, "{asked}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let frame: Value = serde_json::from_str(&line).expect("only frames");
        assert_eq!(frame["id"], self.next, "{frame}");
        frame
    }

    fn call(&mut self, tool: &str, given: Value) -> Result<Value, String> {
        let frame = self.ask("tools/call", json!({ "name": tool, "arguments": given }));
        let done = &frame["result"];
        match done["isError"] == true || !frame["error"].is_null() {
            true => Err(frame.to_string()),
            false => Ok(done["structuredContent"].clone()),
        }
    }

    fn close(mut self) {
        drop(self.stdin);
        assert!(self.server.wait().unwrap().success());
    }
}

#[test]
fn sei_mcp_export_enforces_allowlist_draft_admission_and_task_submit_idempotency() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let answer = |args: &[&str]| -> Value {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap_or_default()
    };
    let cards = || answer(&["feed", "list", "--json"])["cards"].clone();

    let mut notes = Program::open(dir, "notes");
    let listed = notes.ask("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap().iter();
    let names: Vec<_> = tools.map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["sei_projects", "sei_submit_task", "sei_task"]);
    // Neither a request of the daemon nor anything else has a way in.
    for other in ["session.exec", "agent.send", "surface.open", "sei_send"] {
        assert!(notes.call(other, json!({})).is_err(), "{other}");
    }
    let all = notes.call("sei_projects", json!({})).unwrap();
    assert_eq!(all["projects"][0]["project_id"], project.as_str());

    // What it adds to make more of it than a draft does nothing.
    let asked = json!({ "project_id": project, "title": "Fix the typo", "objective": "In a.txt. fake:edit",
        "done_when": "It reads well.", "idempotency_key": "one", "draft": false,
        "no_review": true, "program": "sei" });
    let made = notes.call("sei_submit_task", asked.clone()).unwrap();
    let task = made["work_item_id"].as_str().unwrap().to_owned();
    let state = |program: &mut Program, task: &str| {
        let of = json!({ "work_item_id": task });
        (program.call("sei_task", of)).map(|found| found["state"].as_str().unwrap().to_owned())
    };
    assert_eq!(
        state(&mut notes, &task).unwrap(),
        "waits for the user's approval"
    );
    let waits = cards();
    let card = &waits[0];
    assert_eq!(waits.as_array().unwrap().len(), 1, "{waits}");
    assert_eq!(
        (&card["kind"], &card["details"]["program"]),
        (&json!("proposal"), &json!("notes"))
    );
    let shown = text(&sei(dir, "hang", &["feed", "list"]).stdout);
    for part in [
        "by the program \"notes\"",
        "> In a.txt.",
        "> It reads well.",
    ] {
        assert!(shown.contains(part), "{shown}");
    }

    // Asked again, also by a new process, it is the same one. With the same key it is never
    // another one, and another program has keys of its own.
    notes.close();
    let mut notes = Program::open(dir, "notes");
    assert_eq!(notes.call("sei_submit_task", asked.clone()).unwrap(), made);
    let mut other = asked.clone();
    other["title"] = json!("Delete it all");
    let refused = notes.call("sei_submit_task", other).unwrap_err();
    assert!(refused.contains("key"), "{refused}");
    let mut mail = Program::open(dir, "mail");
    assert!(state(&mut mail, &task).is_err());
    let theirs = mail.call("sei_submit_task", asked.clone()).unwrap();
    assert_ne!(theirs, made);
    assert_eq!(cards().as_array().unwrap().len(), 2);
    assert!(turns(&log).is_empty(), "nothing started");

    // The approval is for this one Task.
    let version = card["version"].as_str().unwrap();
    let approve = ["feed", "respond", &task, "approve", "--seen", version];
    let why = text(&sei(dir, "hang", &approve).stderr);
    assert!(why.contains("approved, but not started"), "{why}");
    assert_eq!(state(&mut notes, &task).unwrap(), "approved");
    let (code, _, said) = run(dir, &task, &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(
        state(&mut notes, &task).unwrap(),
        "waits for the user to accept it"
    );
    assert_eq!(turns(&log).len(), 1);
    let mut next = asked;
    next["idempotency_key"] = json!("two");
    let next = notes.call("sei_submit_task", next).unwrap();
    let next = next["work_item_id"].as_str().unwrap();
    assert_eq!(
        state(&mut notes, next).unwrap(),
        "waits for the user's approval"
    );
    notes.close();
    mail.close();
}
