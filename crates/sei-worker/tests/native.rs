//! Vendor session files in and out. The shapes are those of files the real CLIs wrote.
#![cfg(unix)]
use sei_types::{event::LossManifest, transcript::*};
use sei_worker::{
    native::{Format, Native, Target, install, pair, portable, read, write},
    stream::Redactor,
};
use serde_json::{Value, json};
use std::{fs, io::Write, os::unix::fs::PermissionsExt, path::Path};

const ALL: [Format; 3] = [Format::Claude, Format::Codex, Format::Pi];

fn open(format: Format, bytes: &[u8]) -> Result<Native, String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session");
    fs::write(&path, bytes).unwrap();
    read(format, &path, &Redactor::new(["hunter2-secret".to_owned()]))
}

fn lines(lines: &[Value]) -> Vec<u8> {
    let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
    lines.into_bytes()
}

/// `role: text`, `name(input)` for a call and `= text` for its result.
fn story(native: &Native) -> Vec<String> {
    let text = |blocks: &[ContentBlock]| match blocks {
        [ContentBlock::Text { text }] => text.clone(),
        other => panic!("{other:?}"),
    };
    let tell = |event: &Event| match &event.data {
        Content::Message(Dialogue::User(m)) => format!("user: {}", m.text),
        Content::Message(Dialogue::Assistant { message, .. }) => {
            format!("assistant: {}", message.text)
        }
        Content::Compaction(c) => format!("summary: {}", c.summary_text),
        Content::ToolCall(c) => match &c.arguments {
            ToolArguments::Structured { input, .. } => format!("{}({})", c.tool_name, json!(input)),
            other => panic!("{other:?}"),
        },
        Content::ToolResult(r) => format!("= {}", text(&r.content_blocks)),
        other => panic!("{other:?}"),
    };
    native.events.iter().map(tell).collect()
}

fn event(data: Value) -> Event {
    serde_json::from_value(json!({
        "provenance": { "record_index": 1, "timestamp": "2026-12-20T10:00:00.5Z" }, "data": data,
    }))
    .unwrap()
}

fn target(format: Format) -> Target<'static> {
    Target {
        format,
        version: format.tested()[0],
        id: uuid::Uuid::new_v4(),
        cwd: "/work/project.x",
        provider: "gateway",
        now: "2026-12-21T08:09:10Z".parse().unwrap(),
    }
}

fn history() -> Vec<Event> {
    let by = json!({ "provider": null, "api": null, "model": null });
    let text = |text: &str| json!([{ "type": "text", "text": text }]);
    let call = |id: &str, input: Value| {
        event(
            json!({ "kind": "tool_call", "tool_call_id": id, "tool_name": "shell",
            "producer": by, "input_is_raw_string": input.is_string(), "input": input }),
        )
    };
    let result = |id: &str, failed: bool, out: &str| {
        event(
            json!({ "kind": "tool_result", "tool_call_id": id, "is_error": failed,
            "content_blocks": text(out) }),
        )
    };
    let message = |role: &str, said: &str| {
        event(
            json!({ "kind": "message", "role": role, "text": said, "content_blocks": text(said),
            "producer": by }),
        )
    };
    vec![
        message("system", "PRIVILEGED"),
        message("user", "fix it\u{2028}\"now\""),
        event(
            json!({ "kind": "thinking", "visibility": "readable", "text": "PRIVATE", "producer": by,
            "replay_signature": { "provider": "p", "api": "a", "model": "m", "opaque": "SIGNED" } }),
        ),
        // One ID for two calls, as harnesses that count from one per turn do.
        call("c1", json!({ "command": "ls" })),
        result("c1", false, "a\nb"),
        call("c1", json!("raw patch")),
        result("c1", true, "no"),
        // Each side of a call whose other side the user erased.
        call("c2", json!({})),
        result("c3", false, "left"),
        message("assistant", "done"),
        event(
            json!({ "kind": "compaction", "summary_text": "", "boundary_stream_seq": 1,
            "source_subtype": "auto" }),
        ),
        event(
            json!({ "kind": "context", "source": "x", "privileged": true, "content_blocks": text("PRIVILEGED") }),
        ),
    ]
}

#[test]
fn a_written_session_keeps_the_conversation_and_never_what_is_private() {
    for format in ALL {
        // What was not made fit is refused, not written with something missing.
        assert!(write(&target(format), &history(), "t").is_err());
        assert!(write(&target(format), &history()[..2], "t").is_err());
        let mut loss = LossManifest::default();
        let events = portable(history(), format, &mut loss);
        let events = pair(events, &mut loss, "erased_placeholder");
        let bytes = write(&target(format), &events, "the title").unwrap();
        let native = open(format, &bytes).unwrap();
        let hole = "[The history this came from does not hold this part of the tool call.]";
        let failed = match format {
            Format::Codex => "= no\n[The tool call failed.]",
            _ => "= no",
        };
        assert_eq!(
            story(&native),
            [
                "user: fix it\u{2028}\"now\"".to_owned(),
                r#"shell({"command":"ls"})"#.into(),
                "= a\nb".into(),
                r#"shell({"input":"raw patch"})"#.into(),
                failed.into(),
                "shell({})".into(),
                format!("= {hole}"),
                format!(r#"missing_tool_call({{"note":"{hole}"}})"#),
                "= left".into(),
                "assistant: done".into(),
            ]
        );
        let raw = String::from_utf8(bytes).unwrap();
        for hidden in ["PRIVILEGED", "PRIVATE", "SIGNED"] {
            assert!(!raw.contains(hidden), "{format:?} leaks {hidden}");
        }
        assert_eq!(
            json!(loss.dropped),
            json!({ "compaction_without_summary": 1, "privileged": 2, "signature": 1, "thinking": 1 })
        );
        assert_eq!(loss.transformed["erased_placeholder"], 2);
        assert_eq!(loss.transformed["tool_input"], 1);
        let shown = json!(loss).to_string();
        assert!(!shown.contains("fix it") && !shown.contains("raw patch"));
        if format != Format::Codex {
            assert_eq!(native.title.as_deref(), Some("the title"));
        }
    }
}

#[test]
fn a_summary_and_a_very_long_message_read_back_as_written() {
    let long = "x".repeat(600 * 1024);
    let by = json!({ "provider": null, "api": null, "model": null });
    let events = vec![
        event(json!({ "kind": "message", "role": "user", "text": long,
            "content_blocks": [{ "type": "text", "text": long }] })),
        event(
            json!({ "kind": "compaction", "summary_text": "so far", "boundary_stream_seq": 1,
            "source_subtype": "manual" }),
        ),
        event(
            json!({ "kind": "message", "role": "assistant", "text": "then", "producer": by,
            "content_blocks": [{ "type": "text", "text": "then" }] }),
        ),
    ];
    for format in ALL {
        let bytes = write(&target(format), &events, "t").unwrap();
        let native = open(format, &bytes).unwrap();
        assert_eq!(story(&native)[1..], ["summary: so far", "assistant: then"]);
        // Taken in from outside, it is held to the limit for one piece.
        assert!(story(&native)[0].len() < 20 * 1024);
        assert_eq!(native.loss.transformed["shortened"], 1);
    }
}

fn claude(uuid: &str, parent: Option<&str>, more: Value) -> Value {
    let mut record = json!({ "uuid": uuid, "parentUuid": parent, "sessionId": "s", "isSidechain": false,
        "timestamp": "2026-12-20T10:00:00.000Z" });
    let fields = record.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    record
}

fn says(role: &str, content: Value) -> Value {
    json!({ "type": role, "message": { "role": role, "model": "claude-x", "content": content } })
}

#[test]
fn claude_follows_the_conversation_and_not_the_file() {
    let tool =
        |id: &str| json!([{ "type": "tool_use", "id": id, "name": "Bash", "input": { "n": id } }]);
    let answer = |id: &str| {
        says(
            "user",
            json!([{ "type": "tool_result", "tool_use_id": id, "content": format!("out {id}") }]),
        )
    };
    let mut meta = says("user", json!("INJECTED"));
    meta["isMeta"] = json!(true);
    let mut side = says("user", json!("SUBAGENT"));
    side["isSidechain"] = json!(true);
    let native = open(
        Format::Claude,
        &lines(&[
            claude("a", None, says("user", json!("start hunter2-secret"))),
            // Taken back by the user: another message took its place.
            claude("b", Some("a"), says("user", json!("ABANDONED"))),
            claude("m", Some("a"), meta),
            claude("s", Some("a"), side),
            claude("c", Some("m"), says("assistant", tool("t1"))),
            claude("d", Some("c"), says("assistant", tool("t2"))),
            // Two calls at once: the first one's result is not on the path.
            claude("e", Some("c"), answer("t1")),
            claude("f", Some("d"), answer("t2")),
            claude(
                "g",
                Some("f"),
                says(
                    "assistant",
                    json!([
                { "type": "thinking", "thinking": "PRIVATE", "signature": "SIG" },
                { "type": "image", "source": {} }, { "type": "novel" },
                { "type": "text", "text": "end" }]),
                ),
            ),
            json!({ "type": "ai-title", "aiTitle": "guess" }),
            json!({ "type": "custom-title", "customTitle": "chosen" }),
        ]),
    )
    .unwrap();
    assert_eq!(
        story(&native),
        [
            "user: start [REDACTED]",
            r#"Bash({"n":"t1"})"#,
            "= out t1",
            r#"Bash({"n":"t2"})"#,
            "= out t2",
            "assistant: end"
        ]
    );
    assert_eq!(native.title.as_deref(), Some("chosen"));
    assert_eq!(
        json!(native.loss.dropped),
        json!({ "image": 1, "signature": 1, "subagent_record": 1, "thinking": 1, "unknown_block": 1,
            "vendor_context": 1 })
    );
    assert_eq!(json!(native.loss.transformed), json!({ "redacted": 1 }));
}

#[test]
fn codex_takes_what_was_typed_and_respects_a_rollback() {
    let at = "2026-12-20T10:00:00.000Z";
    let sent = |role: &str, text: &str| {
        json!({ "timestamp": at, "type": "response_item", "payload": { "type": "message", "role": role,
            "content": [{ "type": "text", "text": text }] } })
    };
    let typed = |text: &str| {
        json!({ "timestamp": at, "type": "event_msg",
            "payload": { "type": "user_message", "message": text, "images": [], "local_images": ["x.png"] } })
    };
    let item =
        |payload: Value| json!({ "timestamp": at, "type": "response_item", "payload": payload });
    let native = open(
        Format::Codex,
        &lines(&[
            json!({ "timestamp": at, "type": "session_meta", "payload": { "id": "s" } }),
            sent("developer", "RULES"),
            sent("user", "<environment_context>INJECTED"),
            typed("one"),
            sent("user", "one"),
            item(json!({ "type": "reasoning", "summary": [], "encrypted_content": "SIG" })),
            item(json!({ "type": "custom_tool_call", "call_id": "p", "name": "apply_patch", "input": "*** Begin" })),
            item(json!({ "type": "custom_tool_call_output", "call_id": "p", "output": "ok" })),
            // Codex was stopped here: the call never ended.
            item(json!({ "type": "function_call", "call_id": "q", "name": "shell", "arguments": "{\"c\":1}" })),
            sent("assistant", "first"),
            typed("two"),
            sent("user", "two"),
            sent("assistant", "UNDONE"),
            json!({ "timestamp": at, "type": "event_msg", "payload": { "type": "thread_rolled_back", "num_turns": 1 } }),
            typed("three"),
            sent("user", "three"),
        ]),
    )
    .unwrap();
    let hole = "= [The history this came from does not hold this part of the tool call.]";
    assert_eq!(
        story(&native),
        [
            "user: one",
            r#"apply_patch({"input":"*** Begin"})"#,
            "= ok",
            r#"shell({"c":1})"#,
            hole,
            "assistant: first",
            "user: three"
        ]
    );
    assert_eq!(
        json!(native.loss.dropped),
        json!({ "image": 2, "privileged": 1, "rolled_back_turns": 1, "signature": 1, "thinking": 1 })
    );
    assert_eq!(
        json!(native.loss.transformed),
        json!({ "tool_input": 1, "tool_side_missing": 1 })
    );
}

#[test]
fn pi_follows_the_last_branch() {
    let entry = |id: &str, parent: Option<&str>, role: &str, text: &str| {
        json!({ "type": "message", "id": id, "parentId": parent, "timestamp": "2026-12-20T10:00:00Z",
            "message": { "role": role, "content": text } })
    };
    let head = json!({ "type": "session", "version": 3, "id": "s", "cwd": "/w" });
    let native = open(
        Format::Pi,
        &lines(&[
            head.clone(),
            entry("1", None, "user", "one"),
            entry("2", Some("1"), "assistant", "ABANDONED"),
            entry("3", Some("1"), "assistant", "two"),
        ]),
    )
    .unwrap();
    assert_eq!(story(&native), ["user: one", "assistant: two"]);
    for broken in [
        vec![json!({ "type": "session", "version": 4, "id": "s" })],
        vec![head.clone(), entry("1", Some("gone"), "user", "x")],
        vec![
            head.clone(),
            entry("1", None, "user", "x"),
            entry("1", None, "user", "y"),
        ],
        vec![head],
    ] {
        assert!(open(Format::Pi, &lines(&broken)).is_err());
    }
}

#[test]
fn damaged_oversized_and_special_files_are_refused_within_bounds() {
    let good = lines(&[claude("a", None, says("user", json!("hi")))]);
    let mut cut = good.clone();
    cut.extend_from_slice(b"{\"type\":\"assis");
    let native = open(Format::Claude, &cut).unwrap();
    assert_eq!(
        json!(native.loss.dropped),
        json!({ "unfinished_last_record": 1 })
    );

    let refused = |bytes: &[u8]| open(Format::Claude, bytes).unwrap_err();
    cut.push(b'\n');
    assert!(refused(&[&cut[..], &good[..]].concat()).contains("line 2 is damaged"));
    assert!(refused(&[&good[..], &good[..]].concat()).contains("repeats"));
    let orphan = lines(&[claude("a", Some("gone"), says("user", json!("hi")))]);
    assert!(refused(&orphan).contains("missing"));
    // Two records that each build on the other must not spin.
    let circle = lines(&[
        claude("a", Some("b"), says("user", json!("x"))),
        claude("b", Some("a"), says("user", json!("y"))),
    ]);
    assert_eq!(open(Format::Claude, &circle).unwrap().events.len(), 2);
    let mut long = b"{\"x\":\"".to_vec();
    long.resize(17 * 1024 * 1024, b'x');
    assert!(refused(&long).contains("longer than 16 MiB"));

    let packed = zstd::encode_all(&good[..], 3).unwrap();
    assert_eq!(story(&open(Format::Claude, &packed).unwrap()), ["user: hi"]);
    assert!(open(Format::Claude, &packed[..packed.len() - 4]).is_err());
    // A few kilobytes that unpack to one endless line.
    let mut bomb = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    for _ in 0..64 {
        bomb.write_all(&vec![b'x'; 1024 * 1024]).unwrap();
    }
    assert!(refused(&bomb.finish().unwrap()).contains("longer than 16 MiB"));

    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("pipe");
    nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let none = Redactor::new([]);
    assert!(
        read(Format::Claude, &pipe, &none)
            .unwrap_err()
            .contains("regular")
    );
    assert!(read(Format::Claude, dir.path(), &none).is_err());
}

#[test]
fn installing_never_replaces_a_file_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new/dir/session.jsonl");
    install(&path, b"mine").unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let taken = install(&path, b"other").unwrap_err();
    assert_eq!(taken.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap(), b"mine");
    std::os::unix::fs::symlink("/nowhere", dir.path().join("link")).unwrap();
    assert!(install(&dir.path().join("link"), b"x").is_err());
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn sessions_go_where_each_cli_looks() {
    let now = "2026-12-21T08:09:10Z".parse().unwrap();
    let id = uuid::Uuid::nil();
    let at = |format: Format, var: &str| {
        let env = |name: &str| match name {
            "HOME" => Some("/h".to_owned()),
            name if name == var => Some("/set".into()),
            _ => None,
        };
        let path = format.location(env, Path::new("/work/my.app"), &id, now);
        path.unwrap().to_str().unwrap().to_owned()
    };
    assert_eq!(
        at(Format::Claude, ""),
        format!("/h/.claude/projects/-work-my-app/{id}.jsonl")
    );
    assert_eq!(
        at(Format::Codex, "CODEX_HOME"),
        format!("/set/sessions/2026/12/21/rollout-2026-12-21T08-09-10-{id}.jsonl")
    );
    assert_eq!(
        at(Format::Pi, ""),
        format!("/h/.pi/agent/sessions/--work-my.app--/2026-12-21T08-09-10-000Z_{id}.jsonl")
    );
}

#[test]
fn a_search_finds_only_what_is_named_after_that_session() {
    let home = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::nil();
    let dir = home.path().join(".codex/sessions/2026/12/22");
    std::fs::create_dir_all(&dir).unwrap();
    let theirs = dir.join(format!("rollout-2026-12-22T08-09-10-{id}.jsonl"));
    // Another ID that only ends like it, and a mention.
    for name in [format!("0{id}.jsonl"), format!("{id}.jsonl.txt")] {
        std::fs::write(dir.join(name), "").unwrap();
    }
    std::fs::write(&theirs, "").unwrap();
    let env = |name: &str| (name == "HOME").then(|| home.path().to_str().unwrap().to_owned());
    assert_eq!(Format::Codex.records(env, &id).unwrap(), [theirs]);
    assert!(Format::Claude.records(env, &id).unwrap().is_empty());
}
