//! Session files of the vendor CLIs: one read into portable events, or one written that its CLI
//! can resume. What they hold is a record of what happened. Nothing in them is ever run.
use crate::stream::{Redactor, preview};
use sei_types::{
    event::LossManifest,
    transcript::{
        Compaction, Content, ContentBlock, Dialogue, Event, Message, NonBlank, Producer,
        Provenance, ToolArguments, ToolCall, ToolResult,
    },
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

const MIB: usize = 1024 * 1024;
/// Longest record, longest file once unpacked, and most records read.
const MAX_LINE: usize = 16 * MIB;
const MAX_FILE: u64 = 512 * MIB as u64;
const MAX_RECORDS: u64 = 1_000_000;
/// Most text taken over from one file.
const MAX_TEXT: usize = 32 * MIB;
/// A longer piece of text is cut to its beginning and end.
const MAX_PIECE: usize = 256 * 1024;
const CUT_PIECE: usize = 16 * 1024;

const MISSING: &str = "[The history this came from does not hold this part of the tool call.]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Claude,
    Codex,
    Pi,
}

impl Format {
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "pi" => Self::Pi,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    /// The versions a written file was resumed with and its history seen to reach the model.
    /// These formats are private to their CLIs and change without notice.
    pub fn tested(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["2.1.355"],
            Self::Codex => &["0.179.0-alpha.5.1"],
            Self::Pi => &["1.5.0"],
        }
    }

    /// Where the CLI looks for its sessions.
    pub fn location(
        self,
        env: impl Fn(&str) -> Option<String>,
        cwd: &Path,
        id: &Uuid,
        now: jiff::Timestamp,
    ) -> Result<PathBuf, String> {
        let base = |name: &str, below: &str| match env(name).filter(|dir| !dir.is_empty()) {
            Some(dir) => Ok(PathBuf::from(dir)),
            None => (env("HOME").map(|home| Path::new(&home).join(below)))
                .ok_or("HOME is not set".to_owned()),
        };
        let at = now;
        let cwd = cwd.to_str().ok_or("the workspace path is not UTF-8")?;
        Ok(match self {
            Self::Claude => {
                let plain = |c: char| if c.is_ascii_alphanumeric() { c } else { '-' };
                let project: String = cwd.chars().map(plain).collect();
                if project.len() > 200 {
                    return Err("Claude Code shortens a path this long in its own way".into());
                }
                base("CLAUDE_CONFIG_DIR", ".claude")?
                    .join("projects")
                    .join(project)
                    .join(format!("{id}.jsonl"))
            }
            Self::Codex => base("CODEX_HOME", ".codex")?
                .join("sessions")
                .join(at.strftime("%Y/%m/%d").to_string())
                .join(format!(
                    "rollout-{}-{id}.jsonl",
                    at.strftime("%Y-%m-%dT%H-%M-%S")
                )),
            Self::Pi => {
                let project = cwd.trim_start_matches('/').replace(['/', '\\', ':'], "-");
                base("PI_CODING_AGENT_DIR", ".pi/agent")?
                    .join("sessions")
                    .join(format!("--{project}--"))
                    .join(format!(
                        "{}_{id}.jsonl",
                        at.strftime("%Y-%m-%dT%H-%M-%S-000Z")
                    ))
            }
        })
    }

    /// Everything the CLI has under that ID where it keeps its sessions. `env` says where that is.
    pub fn records(
        self,
        env: impl Fn(&str) -> Option<String>,
        id: &Uuid,
    ) -> std::io::Result<Vec<PathBuf>> {
        let (name, below, places) = match self {
            Self::Claude => ("CLAUDE_CONFIG_DIR", ".claude", &["projects"][..]),
            Self::Codex => (
                "CODEX_HOME",
                ".codex",
                &["sessions", "archived_sessions"][..],
            ),
            Self::Pi => ("PI_CODING_AGENT_DIR", ".pi/agent", &["sessions"][..]),
        };
        // A harness is told of another place only in projects that approved the variable.
        let homes = [
            env(name).filter(|dir| !dir.is_empty()).map(PathBuf::from),
            env("HOME").map(|home| Path::new(&home).join(below)),
        ];
        let id = id.to_string();
        let mut found = Vec::new();
        for home in homes.into_iter().flatten() {
            for place in places {
                find(&home.join(place), &id, 4, &mut found)?;
            }
        }
        found.sort();
        found.dedup();
        Ok(found)
    }

    pub fn resume(self, id: &Uuid) -> String {
        match self {
            Self::Claude => format!("claude --resume {id}"),
            Self::Codex => format!("codex resume {id}"),
            Self::Pi => format!("pi --session {id}"),
        }
    }
}

/// Files and folders named after `id`, without following links.
fn find(dir: &Path, id: &str, deeper: u8, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let named = ["", ".jsonl", ".jsonl.zst"]
            .iter()
            .filter_map(|end| name.strip_suffix(end)?.strip_suffix(id))
            .any(|before| before.is_empty() || before.ends_with(['-', '_']));
        if named {
            found.push(entry.path());
        } else if deeper > 0 && entry.file_type()?.is_dir() {
            find(&entry.path(), id, deeper - 1, found)?;
        }
    }
    Ok(())
}

/// A conversation as a file holds it.
#[derive(Debug, Default)]
pub struct Native {
    pub events: Vec<Event>,
    pub title: Option<String>,
    pub loss: LossManifest,
    /// The CLI's own ID of the session.
    pub session: Option<String>,
}

fn count(counts: &mut std::collections::BTreeMap<String, u64>, what: &str) {
    *counts.entry(what.to_owned()).or_default() += 1;
}

/// What one record gives. Nearly all of them are events, so a box each would save nothing.
#[allow(clippy::large_enum_variant)]
enum Part {
    Event(Event),
    Dropped(&'static str),
    Changed(&'static str),
}

struct Reading<'a> {
    format: Format,
    /// `None` reads back what Sei wrote, word for word.
    redactor: Option<&'a Arc<Redactor>>,
    held: usize,
    record: u64,
    at: Option<String>,
    producer: Producer,
    session: Option<String>,
}

/// Read a session file. Whatever cannot be taken over is counted, and a damaged or oversized
/// file is refused as a whole. Only a last line that was never finished is left out.
pub fn read(format: Format, path: &Path, redactor: &Arc<Redactor>) -> Result<Native, String> {
    // Without this, opening a pipe would wait for its other end.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("not a regular file".into());
    }
    let mut input = BufReader::new(file);
    let packed =
        (input.fill_buf().map_err(|e| e.to_string())?).starts_with(&[0x28, 0xb5, 0x2f, 0xfd]);
    if packed {
        let mut unpacked =
            zstd::stream::read::Decoder::with_buffer(input).map_err(|e| e.to_string())?;
        // A frame may ask for a window of any size.
        unpacked.window_log_max(27).map_err(|e| e.to_string())?;
        parse(format, BufReader::new(unpacked), Some(redactor))
    } else {
        parse(format, input, Some(redactor))
    }
}

fn parse(
    format: Format,
    input: impl BufRead,
    redactor: Option<&Arc<Redactor>>,
) -> Result<Native, String> {
    let mut reading = Reading {
        format,
        redactor,
        held: 0,
        record: 0,
        at: None,
        producer: nobody(),
        session: None,
    };
    let (parts, title, unfinished) = match format {
        Format::Claude => reading.claude(input)?,
        Format::Codex => reading.codex(input)?,
        Format::Pi => reading.pi(input)?,
    };
    let mut native = Native {
        title: title.map(|t: String| redactor.map_or(t.clone(), |r| r.all(&t).text)),
        session: reading.session.take(),
        ..Native::default()
    };
    if unfinished {
        count(&mut native.loss.dropped, "unfinished_last_record");
    }
    for part in parts {
        match part {
            Part::Event(event) => native.events.push(event),
            Part::Dropped(what) => count(&mut native.loss.dropped, what),
            Part::Changed(what) => count(&mut native.loss.transformed, what),
        }
    }
    native.events = pair(native.events, &mut native.loss, "tool_side_missing");
    if native.events.is_empty() {
        return Err(format!("no {} conversation in it", format.name()));
    }
    Ok(native)
}

fn nobody() -> Producer {
    Producer {
        provider: None,
        api: None,
        model: None,
    }
}

/// Every call next to its one result, under fresh IDs. A side that is missing gets a placeholder,
/// so no CLI meets half a call.
pub fn pair(events: Vec<Event>, loss: &mut LossManifest, missing: &str) -> Vec<Event> {
    let mut results: HashMap<String, std::collections::VecDeque<usize>> = HashMap::new();
    for (i, event) in events.iter().enumerate() {
        if let Content::ToolResult(r) = &event.data {
            let id = r.tool_call_id.as_str().to_owned();
            results.entry(id).or_default().push_back(i);
        }
    }
    let mut taken = HashMap::new();
    for (i, event) in events.iter().enumerate() {
        if let Content::ToolCall(c) = &event.data
            && let Some(of) = results.get_mut(c.tool_call_id.as_str())
        {
            // An ID can come back later in a long history; a result never precedes its call.
            while of.front().is_some_and(|at| *at < i) {
                of.pop_front();
            }
            if let Some(at) = of.pop_front() {
                taken.insert(i, at);
            }
        }
    }
    let used: HashSet<usize> = taken.values().copied().collect();
    let mut slots: Vec<Option<Event>> = events.into_iter().map(Some).collect();
    let (mut paired, mut calls) = (Vec::with_capacity(slots.len()), 0);
    for i in 0..slots.len() {
        if used.contains(&i) {
            continue;
        }
        let Some(event) = slots[i].take() else {
            continue;
        };
        let (mut call, mut result) = match event.data {
            Content::ToolCall(_) => (Some(event), taken.get(&i).and_then(|at| slots[*at].take())),
            Content::ToolResult(_) => (None, Some(event)),
            _ => {
                paired.push(event);
                continue;
            }
        };
        calls += 1;
        let id = NonBlank::try_from(format!("call_{calls}")).unwrap_or_else(|_| unreachable!());
        let provenance = call
            .as_ref()
            .or(result.as_ref())
            .and_then(|e| e.provenance.clone());
        let lone = |data| Event {
            provenance: provenance.clone(),
            data,
        };
        if call.is_none() || result.is_none() {
            count(&mut loss.transformed, missing);
        }
        let call = call.get_or_insert_with(|| {
            lone(Content::ToolCall(ToolCall {
                tool_call_id: id.clone(),
                tool_name: "missing_tool_call".into(),
                producer: nobody(),
                namespace: None,
                arguments: structured(json!({ "note": MISSING })),
            }))
        });
        let result = result.get_or_insert_with(|| {
            lone(Content::ToolResult(ToolResult {
                tool_call_id: id.clone(),
                is_error: false,
                content_blocks: text(MISSING),
                blob_sha256: None,
                exit_code: None,
            }))
        });
        if let Content::ToolCall(c) = &mut call.data {
            c.tool_call_id = id.clone();
        }
        if let Content::ToolResult(r) = &mut result.data {
            r.tool_call_id = id;
        }
        paired.extend([call.clone(), result.clone()]);
    }
    paired
}

fn text(text: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text { text: text.into() }]
}

/// No target takes anything but an object as a tool's input.
fn structured(input: Value) -> ToolArguments {
    let input = match input {
        Value::Object(fields) => fields,
        other => Map::from_iter([("input".to_owned(), other)]),
    };
    ToolArguments::Structured {
        input,
        input_is_raw_string: Default::default(),
    }
}

/// Feed every record to `each`. Returns whether the last one was never finished.
fn records(
    mut input: impl BufRead,
    mut each: impl FnMut(u64, Value) -> Result<(), String>,
) -> Result<bool, String> {
    let (mut line, mut number, mut total) = (Vec::new(), 0, 0);
    loop {
        line.clear();
        let got = (&mut input)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("damaged: {e}"))?;
        if got == 0 {
            return Ok(false);
        }
        number += 1;
        total += got as u64;
        if got > MAX_LINE {
            return Err(format!(
                "line {number} is longer than {} MiB",
                MAX_LINE / MIB
            ));
        }
        if total > MAX_FILE || number > MAX_RECORDS {
            return Err(format!(
                "larger than {} MiB or {MAX_RECORDS} records",
                MAX_FILE / MIB as u64
            ));
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice(&line) {
            Ok(value @ Value::Object(_)) => each(number, value)?,
            // A CLI that was killed leaves its last line like this.
            Err(_) if line.last() != Some(&b'\n') => return Ok(true),
            _ => return Err(format!("line {number} is damaged")),
        }
    }
}

type Read3 = (Vec<Part>, Option<String>, bool);

impl Reading<'_> {
    fn start(&mut self, number: u64, at: &Value) -> Result<(), String> {
        if self.held > MAX_TEXT {
            return Err(format!("it holds more than {} MiB of text", MAX_TEXT / MIB));
        }
        self.record = number;
        self.at = (at
            .as_str()
            .filter(|at| at.parse::<jiff::Timestamp>().is_ok()))
        .map(Into::into);
        Ok(())
    }

    fn event(&self, data: Content) -> Part {
        Part::Event(Event {
            provenance: Some(Provenance {
                record_index: self.record,
                block_index: None,
                source_id: None,
                record_type: None,
                harness: Some(self.format.name().into()),
                source_session: self.session.clone(),
                message_group: None,
                protocol: None,
                timestamp: self.at.clone(),
            }),
            data,
        })
    }

    fn clean(&mut self, raw: &str, out: &mut Vec<Part>) -> String {
        let Some(redactor) = self.redactor else {
            return raw.to_owned();
        };
        let clean = redactor.all(raw);
        if !clean.losses("text").is_empty() {
            out.push(Part::Changed("redacted"));
        }
        let mut text = clean.text;
        if text.len() > MAX_PIECE {
            text = preview(&text, CUT_PIECE);
            out.push(Part::Changed("shortened"));
        }
        self.held += text.len();
        text
    }

    fn message(&mut self, user: bool, raw: &str, out: &mut Vec<Part>) {
        if raw.trim().is_empty() {
            return;
        }
        let said = self.clean(raw, out);
        let message = Message {
            content_blocks: text(&said),
            text: said,
        };
        let producer = self.producer.clone();
        out.push(self.event(Content::Message(match user {
            true => Dialogue::User(message),
            false => Dialogue::Assistant { message, producer },
        })));
    }

    fn call(&mut self, id: &Value, name: &Value, input: Value, out: &mut Vec<Part>) {
        let id = NonBlank::try_from(id.as_str().unwrap_or_default().to_owned());
        let (Ok(id), Some(name)) = (id, name.as_str().filter(|n| !n.is_empty())) else {
            return out.push(Part::Dropped("unknown_block"));
        };
        let mut clean = self
            .redactor
            .map_or_else(|| input.clone(), |r| r.json(&input));
        if clean != input {
            out.push(Part::Changed("tool_input"));
        }
        let size = clean.to_string().len();
        if size > MAX_PIECE && self.redactor.is_some() {
            clean = json!({ "note": format!("[left out: an input of {size} bytes]") });
            out.push(Part::Changed("shortened"));
        }
        self.held += size.min(MAX_PIECE);
        if !clean.is_object() {
            out.push(Part::Changed("tool_input"));
        }
        let name = self.redactor.map_or(name.to_owned(), |r| r.all(name).text);
        let producer = self.producer.clone();
        out.push(self.event(Content::ToolCall(ToolCall {
            tool_call_id: id,
            tool_name: name.chars().take(128).collect(),
            producer,
            namespace: None,
            arguments: structured(clean),
        })));
    }

    fn result(&mut self, id: &Value, content: &Value, failed: bool, out: &mut Vec<Part>) {
        let Ok(id) = NonBlank::try_from(id.as_str().unwrap_or_default().to_owned()) else {
            return out.push(Part::Dropped("unknown_block"));
        };
        let raw = flat(content, out);
        let output = self.clean(&raw, out);
        out.push(self.event(Content::ToolResult(ToolResult {
            tool_call_id: id,
            is_error: failed,
            content_blocks: text(&output),
            blob_sha256: None,
            exit_code: None,
        })));
    }

    fn summary(&mut self, raw: &str, out: &mut Vec<Part>) {
        if raw.trim().is_empty() {
            return out.push(Part::Dropped("compaction_without_summary"));
        }
        let summary_text = self.clean(raw, out);
        // The host fills in the position.
        out.push(self.event(Content::Compaction(Compaction {
            summary_text,
            boundary_stream_seq: 0,
            source_subtype: "imported".into(),
        })));
    }

    /// The content of one Claude or Pi message.
    fn content(&mut self, user: bool, content: &Value, out: &mut Vec<Part>) {
        if let Some(text) = content.as_str() {
            return self.message(user, text, out);
        }
        for block in content.as_array().into_iter().flatten() {
            match block["type"].as_str().unwrap_or_default() {
                "text" => self.message(user, block["text"].as_str().unwrap_or_default(), out),
                "tool_use" if !user => {
                    self.call(&block["id"], &block["name"], block["input"].clone(), out);
                }
                "toolCall" if !user => {
                    self.call(
                        &block["id"],
                        &block["name"],
                        block["arguments"].clone(),
                        out,
                    );
                }
                "tool_result" if user => {
                    let failed = block["is_error"] == true;
                    self.result(&block["tool_use_id"], &block["content"], failed, out);
                }
                "thinking" | "redacted_thinking" => {
                    out.push(Part::Dropped("thinking"));
                    let signed = |key: &str| block[key].as_str().is_some_and(|s| !s.is_empty());
                    if ["signature", "data", "thinkingSignature"]
                        .iter()
                        .any(|key| signed(key))
                    {
                        out.push(Part::Dropped("signature"));
                    }
                }
                other => out.push(Part::Dropped(attachment(other))),
            }
        }
    }

    /// Claude Code: a tree of records, of which the conversation is one path.
    fn claude(&mut self, input: impl BufRead) -> Result<Read3, String> {
        #[derive(Default)]
        struct Node {
            parent: Option<String>,
            parts: Vec<Part>,
        }
        let owned = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let mut nodes: HashMap<String, Node> = HashMap::new();
        // Where each tool's result lies: parallel calls leave some beside the path.
        let mut answers: HashMap<String, String> = HashMap::new();
        let (mut leaf, mut title, mut given, mut aside) = (None, None, None, 0);
        let unfinished = records(input, |number, v| {
            self.start(number, &v["timestamp"])?;
            let kind = v["type"].as_str().unwrap_or_default();
            match kind {
                "custom-title" => given = owned(&v["customTitle"]).or(given.take()),
                "ai-title" => title = owned(&v["aiTitle"]).or(title.take()),
                "last-prompt" => leaf = owned(&v["leafUuid"]).or(leaf.take()),
                _ => {}
            }
            if v["isSidechain"] == true {
                aside += 1;
                return Ok(());
            }
            let Some(uuid) = owned(&v["uuid"]) else {
                return Ok(());
            };
            let session = owned(&v["sessionId"]);
            if self.session.is_none() {
                self.session = session;
            }
            let message = &v["message"];
            let mut node = Node {
                parent: owned(&v["parentUuid"]).or_else(|| owned(&v["logicalParentUuid"])),
                parts: Vec::new(),
            };
            let out = &mut node.parts;
            match kind {
                "user" | "assistant" if v["isMeta"] == true => {
                    out.push(Part::Dropped("vendor_context"));
                }
                "user" if v["isCompactSummary"] == true => {
                    let text = flat(&message["content"], out);
                    self.summary(&text, out);
                }
                // Written by the CLI itself, such as a note about a failed request.
                "assistant" if message["model"] == "<synthetic>" => {
                    out.push(Part::Dropped("vendor_context"));
                }
                "user" | "assistant" => {
                    self.producer.model = owned(&message["model"]);
                    self.content(kind == "user", &message["content"], out);
                    leaf = Some(uuid.clone());
                }
                _ => {}
            }
            for block in message["content"].as_array().into_iter().flatten() {
                if let Some(id) = owned(&block["tool_use_id"]) {
                    answers.insert(id, uuid.clone());
                }
            }
            match nodes.insert(uuid, node) {
                None => Ok(()),
                Some(_) => Err(format!("line {number} repeats an earlier record's ID")),
            }
        })?;
        let (mut path, mut next) = (Vec::new(), leaf);
        while let Some(uuid) = next {
            // A compaction points back into what it kept, which the path already holds.
            let Some(node) = nodes.remove(&uuid) else {
                if path.is_empty() || !path.iter().any(|(id, _)| *id == uuid) {
                    return Err("a record it builds on is missing".into());
                }
                break;
            };
            next = node.parent;
            path.push((uuid, node.parts));
        }
        path.reverse();
        let mut parts = Vec::new();
        parts.extend((0..aside).map(|_| Part::Dropped("subagent_record")));
        let mut held: HashSet<String> = HashSet::new();
        for (uuid, _) in &path {
            held.insert(uuid.clone());
        }
        for (_, of) in path {
            for part in of {
                let beside = match &part {
                    Part::Event(Event {
                        data: Content::ToolCall(c),
                        ..
                    }) => answers
                        .get(c.tool_call_id.as_str())
                        .filter(|at| !held.contains(*at)),
                    _ => None,
                }
                .cloned();
                parts.push(part);
                if let Some(node) = beside.and_then(|at| nodes.get_mut(&at)) {
                    let results = std::mem::take(&mut node.parts).into_iter();
                    parts.extend(results.filter(|part| match part {
                        Part::Event(event) => matches!(event.data, Content::ToolResult(_)),
                        _ => true,
                    }));
                }
            }
        }
        Ok((parts, given.or(title), unfinished))
    }

    /// Codex: one line of history. What the user typed is in the client's events; the user
    /// messages sent to the model also hold context the CLI added.
    fn codex(&mut self, input: impl BufRead) -> Result<Read3, String> {
        enum Step {
            Parts(Vec<Part>),
            Typed(Vec<Part>),
            Sent(Vec<Part>),
            Rollback(u64),
        }
        let mut steps = Vec::new();
        let mut title = None;
        let unfinished = records(input, |number, v| {
            self.start(number, &v["timestamp"])?;
            let p = &v["payload"];
            let kind = p["type"].as_str().unwrap_or_default();
            let mut out = Vec::new();
            match v["type"].as_str().unwrap_or_default() {
                "session_meta" => {
                    if !p["history_base"].is_null() {
                        return Err("part of its history is in another file".into());
                    }
                    if self.session.is_none() {
                        self.session = p["id"].as_str().map(Into::into);
                    }
                }
                "turn_context" => self.producer.model = p["model"].as_str().map(Into::into),
                "compacted" => {
                    self.summary(p["message"].as_str().unwrap_or_default(), &mut out);
                }
                "event_msg" => match kind {
                    "user_message" => {
                        self.message(true, p["message"].as_str().unwrap_or_default(), &mut out);
                        let images = p["images"].as_array().into_iter().flatten();
                        let local = p["local_images"].as_array().into_iter().flatten();
                        out.extend(images.chain(local).map(|_| Part::Dropped("image")));
                        steps.push(Step::Typed(std::mem::take(&mut out)));
                    }
                    "item_completed" if p["item"]["type"] == "UserMessage" => {
                        let text = flat(&p["item"]["content"], &mut out);
                        self.message(true, &text, &mut out);
                        steps.push(Step::Typed(std::mem::take(&mut out)));
                    }
                    "thread_name_updated" => {
                        title = p["thread_name"].as_str().map(Into::into).or(title.take());
                    }
                    "thread_rolled_back" => {
                        steps.push(Step::Rollback(p["num_turns"].as_u64().unwrap_or(0)));
                    }
                    // The rest shows on a screen what the records below hold.
                    _ => {}
                },
                "response_item" => match (kind, p["role"].as_str().unwrap_or_default()) {
                    ("message", "assistant") => {
                        let text = flat(&p["content"], &mut out);
                        self.message(false, &text, &mut out);
                    }
                    ("message", "user") => {
                        let text = flat(&p["content"], &mut out);
                        self.message(true, &text, &mut out);
                        steps.push(Step::Sent(std::mem::take(&mut out)));
                    }
                    ("message", _) => out.push(Part::Dropped("privileged")),
                    ("reasoning", _) => {
                        out.push(Part::Dropped("thinking"));
                        if p["encrypted_content"].is_string() {
                            out.push(Part::Dropped("signature"));
                        }
                    }
                    ("function_call", _) => {
                        let raw = p["arguments"].as_str().unwrap_or_default();
                        let input = serde_json::from_str(raw).unwrap_or_else(|_| json!(raw));
                        self.call(&p["call_id"], &p["name"], input, &mut out);
                    }
                    ("custom_tool_call", _) => {
                        self.call(&p["call_id"], &p["name"], p["input"].clone(), &mut out);
                    }
                    ("local_shell_call", _) => {
                        self.call(
                            &p["call_id"],
                            &json!("shell"),
                            p["action"].clone(),
                            &mut out,
                        );
                    }
                    ("function_call_output" | "custom_tool_call_output", _) => {
                        self.result(&p["call_id"], &p["output"], false, &mut out);
                    }
                    _ => out.push(Part::Dropped("unknown_block")),
                },
                "world_state" | "security_risk_score" => {}
                _ => out.push(Part::Dropped("unknown_record")),
            }
            if !out.is_empty() {
                steps.push(Step::Parts(out));
            }
            Ok(())
        })?;
        let typed = steps.iter().any(|step| matches!(step, Step::Typed(_)));
        let (mut parts, mut turns) = (Vec::new(), Vec::new());
        for step in steps {
            match step {
                Step::Parts(more) => parts.extend(more),
                Step::Typed(more) => {
                    turns.push(parts.len());
                    parts.extend(more);
                }
                // The same words stand in the event beside it, or it is context.
                Step::Sent(_) if typed => {}
                Step::Sent(more) => {
                    turns.push(parts.len());
                    parts.extend(more);
                }
                Step::Rollback(gone) => {
                    let kept = turns.len().saturating_sub(gone as usize);
                    if let Some(at) = turns.get(kept) {
                        parts.truncate(*at);
                        parts.push(Part::Dropped("rolled_back_turns"));
                    }
                    turns.truncate(kept);
                }
            }
        }
        Ok((parts, title, unfinished))
    }

    /// Pi: a tree of entries whose last one is where the conversation stands.
    fn pi(&mut self, input: impl BufRead) -> Result<Read3, String> {
        let mut entries: HashMap<String, (Option<String>, Vec<Part>)> = HashMap::new();
        let (mut last, mut title, mut headed) = (None, None, false);
        let unfinished = records(input, |number, v| {
            self.start(number, &v["timestamp"])?;
            let kind = v["type"].as_str().unwrap_or_default();
            if !headed {
                if kind != "session" || v["version"] != 3 {
                    return Err("not a version 3 Pi session".into());
                }
                headed = true;
                self.session = v["id"].as_str().map(Into::into);
                return Ok(());
            }
            let id = v["id"]
                .as_str()
                .ok_or_else(|| format!("line {number} has no ID"))?;
            let parent = v["parentId"].as_str().map(str::to_owned);
            if parent.as_ref().is_some_and(|p| !entries.contains_key(p)) {
                return Err("a record it builds on is missing".into());
            }
            let (m, mut out) = (&v["message"], Vec::new());
            match (kind, m["role"].as_str().unwrap_or_default()) {
                ("message", "user") => self.content(true, &m["content"], &mut out),
                ("message", "assistant") => {
                    let owned = |key: &str| m[key].as_str().map(str::to_owned);
                    self.producer = Producer {
                        provider: owned("provider"),
                        api: owned("api"),
                        model: owned("model"),
                    };
                    self.content(false, &m["content"], &mut out);
                }
                ("message", "toolResult") => {
                    let failed = m["isError"] == true;
                    self.result(&m["toolCallId"], &m["content"], failed, &mut out);
                }
                ("message", _) => out.push(Part::Dropped("unknown_block")),
                ("compaction", _) => {
                    self.summary(v["summary"].as_str().unwrap_or_default(), &mut out);
                }
                ("session_info", _) => title = v["name"].as_str().map(Into::into),
                ("model_change" | "thinking_level_change" | "label", _) => {}
                ("branch_summary" | "custom_message", _) => {
                    out.push(Part::Dropped("vendor_context"));
                }
                _ => out.push(Part::Dropped("unknown_record")),
            }
            last = Some(id.to_owned());
            match entries.insert(id.to_owned(), (parent, out)) {
                None => Ok(()),
                Some(_) => Err(format!("line {number} repeats an earlier record's ID")),
            }
        })?;
        let (mut path, mut next) = (Vec::new(), last);
        while let Some(id) = next {
            let (parent, parts) = entries.remove(&id).ok_or("its records form a circle")?;
            path.push(parts);
            next = parent;
        }
        Ok((
            path.into_iter().rev().flatten().collect(),
            title,
            unfinished,
        ))
    }
}

fn attachment(kind: &str) -> &'static str {
    match kind {
        "image" | "input_image" => "image",
        "document" | "input_file" => "document",
        "audio" | "input_audio" => "audio",
        _ => "unknown_block",
    }
}

/// The text of a message or tool result, in whichever of the usual forms it comes.
fn flat(content: &Value, out: &mut Vec<Part>) -> String {
    let mut texts = Vec::new();
    match content {
        Value::String(text) => return text.clone(),
        Value::Array(blocks) => {
            for block in blocks {
                match block["text"].as_str() {
                    Some(text) => texts.push(text),
                    None => out.push(Part::Dropped(attachment(
                        block["type"].as_str().unwrap_or_default(),
                    ))),
                }
            }
        }
        Value::Null => {}
        _ => out.push(Part::Dropped("unknown_block")),
    }
    texts.join("\n")
}

/// Where a written session belongs.
pub struct Target<'a> {
    pub format: Format,
    pub version: &'a str,
    pub id: Uuid,
    pub cwd: &'a str,
    /// Codex's name for the model endpoint. Once it has indexed a session without one, it
    /// refuses to resume it.
    pub provider: &'a str,
    pub now: jiff::Timestamp,
}

/// Fit `events` to what every target can hold: messages, summaries and closed tool calls.
/// Privileged text and reasoning are left out, never turned into something the user said.
pub fn portable(events: Vec<Event>, format: Format, loss: &mut LossManifest) -> Vec<Event> {
    let mut kept = Vec::new();
    for mut event in events {
        let attached = |blocks: &[ContentBlock], loss: &mut LossManifest| {
            for block in blocks {
                let what = match block {
                    ContentBlock::Text { .. } => continue,
                    ContentBlock::Image { .. } => "image",
                    ContentBlock::Document { .. } => "document",
                    ContentBlock::Audio { .. } => "audio",
                    ContentBlock::ToolReference { .. } => "tool_reference",
                };
                count(&mut loss.dropped, what);
            }
        };
        let what = match &mut event.data {
            Content::Message(Dialogue::User(m) | Dialogue::Assistant { message: m, .. }) => {
                attached(&m.content_blocks, loss);
                m.content_blocks = text(&m.text);
                m.text.trim().is_empty().then_some("empty_message")
            }
            Content::Message(Dialogue::System(_)) => Some("privileged"),
            Content::Message(Dialogue::Tool(_)) => Some("unpaired_tool_message"),
            Content::Context(c) if c.privileged => Some("privileged"),
            Content::Context(_) => Some("context"),
            Content::Thinking(t) => {
                if t.fields().replay_signature.is_some() {
                    count(&mut loss.dropped, "signature");
                }
                Some("thinking")
            }
            Content::Compaction(c) => {
                (c.summary_text.trim().is_empty()).then_some("compaction_without_summary")
            }
            Content::Opaque(_) => Some("unknown_block"),
            Content::ToolCall(c) => {
                if let ToolArguments::Raw { input, .. } = &c.arguments {
                    c.arguments = structured(json!(input));
                    count(&mut loss.transformed, "tool_input");
                }
                if c.namespace.take().is_some() {
                    count(&mut loss.dropped, "tool_namespace");
                }
                None
            }
            Content::ToolResult(r) => {
                attached(&r.content_blocks, loss);
                let mut output: Vec<&str> = Vec::new();
                for block in &r.content_blocks {
                    if let ContentBlock::Text { text } = block {
                        output.push(text);
                    }
                }
                let mut output = output.join("\n");
                if r.blob_sha256.take().is_some() {
                    count(&mut loss.transformed, "shortened");
                }
                // Codex has no place for it, and a failure must not read as a success.
                if format == Format::Codex && r.is_error {
                    r.is_error = false;
                    output.push_str("\n[The tool call failed.]");
                    count(&mut loss.transformed, "tool_failure_as_text");
                }
                r.exit_code = None;
                r.content_blocks = text(&output);
                None
            }
        };
        match what {
            Some(what) => count(&mut loss.dropped, what),
            None => kept.push(event),
        }
    }
    kept
}

/// What a reader must find again, and nothing that a format may change.
fn gist(events: &[Event]) -> Vec<Value> {
    let flat = |blocks: &[ContentBlock]| match blocks {
        [ContentBlock::Text { text }] => json!(text),
        _ => Value::Null,
    };
    let gist = |event: &Event| match &event.data {
        Content::Message(Dialogue::User(m)) => json!(["user", m.text]),
        Content::Message(Dialogue::Assistant { message, .. }) => json!(["assistant", message.text]),
        Content::Compaction(c) => json!(["summary", c.summary_text]),
        Content::ToolCall(c) => {
            json!([
                "call",
                c.tool_call_id,
                c.tool_name,
                serde_json::to_value(&c.arguments).ok()
            ])
        }
        Content::ToolResult(r) => {
            json!([
                "result",
                r.tool_call_id,
                r.is_error,
                flat(&r.content_blocks)
            ])
        }
        _ => Value::Null,
    };
    events.iter().map(gist).collect()
}

/// The session file for `events`, which [`portable`] and [`pair`] made fit. Read back before it
/// is returned, so a file its own reader does not take is never installed.
pub fn write(target: &Target<'_>, events: &[Event], title: &str) -> Result<Vec<u8>, String> {
    let lines = match target.format {
        Format::Claude => claude_lines(target, events, title),
        Format::Codex => codex_lines(target, events),
        Format::Pi => pi_lines(target, events, title),
    };
    let mut bytes = Vec::new();
    for line in &lines {
        serde_json::to_writer(&mut bytes, line).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
    }
    let again = parse(target.format, &bytes[..], None)?;
    let clean = again.loss.dropped.is_empty() && again.loss.transformed.is_empty();
    if !clean || gist(&again.events) != gist(events) {
        return Err("the written session does not read back as it was".into());
    }
    Ok(bytes)
}

fn when(target: &Target<'_>, event: &Event) -> String {
    let at = event
        .provenance
        .as_ref()
        .and_then(|p| p.timestamp.as_deref());
    let at = at.and_then(|at| at.parse().ok()).unwrap_or(target.now);
    format!("{at:.3}")
}

fn said(blocks: &[ContentBlock]) -> &str {
    match blocks {
        [ContentBlock::Text { text }] => text,
        _ => "",
    }
}

fn input(call: &ToolCall) -> Value {
    match &call.arguments {
        ToolArguments::Structured { input, .. } => json!(input),
        ToolArguments::Raw { input, .. } => json!({ "input": input }),
    }
}

fn claude_lines(target: &Target<'_>, events: &[Event], title: &str) -> Vec<Value> {
    let mut lines = Vec::new();
    let mut parent: Option<Uuid> = None;
    let mut line = |at: &str, parent: &mut Option<Uuid>, more: Value| {
        let uuid = Uuid::new_v4();
        let mut record = json!({
            "parentUuid": parent, "isSidechain": false, "userType": "external", "cwd": target.cwd,
            "sessionId": target.id, "version": target.version, "gitBranch": "", "uuid": uuid,
            "timestamp": at,
        });
        if let (Value::Object(record), Value::Object(more)) = (&mut record, more) {
            record.extend(more);
        }
        lines.push(record);
        *parent = Some(uuid);
    };
    let assistant = |block: Value| {
        json!({ "type": "assistant", "message": {
            "id": format!("msg_{}", Uuid::new_v4().simple()), "type": "message", "role": "assistant",
            "model": "unknown", "content": [block], "stop_reason": "end_turn", "stop_sequence": null,
            "usage": { "input_tokens": 0, "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0, "output_tokens": 0 },
        } })
    };
    let user = |content: Value| json!({ "type": "user", "message": { "role": "user", "content": content } });
    for event in events {
        let at = when(target, event);
        let more = match &event.data {
            Content::Message(Dialogue::User(m)) => user(json!(m.text)),
            Content::Message(Dialogue::Assistant { message, .. }) => {
                assistant(json!({ "type": "text", "text": message.text }))
            }
            Content::ToolCall(c) => assistant(json!({ "type": "tool_use", "id": c.tool_call_id,
                "name": c.tool_name, "input": input(c) })),
            Content::ToolResult(r) => user(
                json!([{ "type": "tool_result", "tool_use_id": r.tool_call_id,
                "content": [{ "type": "text", "text": said(&r.content_blocks) }], "is_error": r.is_error }]),
            ),
            Content::Compaction(c) => {
                let before = parent.take();
                line(
                    &at,
                    &mut parent,
                    json!({ "type": "system", "subtype": "compact_boundary",
                    "content": "Conversation compacted", "level": "info", "isMeta": false,
                    "logicalParentUuid": before,
                    "compactMetadata": { "trigger": "manual", "preTokens": 0 } }),
                );
                let mut summary = user(json!(c.summary_text));
                summary["isCompactSummary"] = json!(true);
                summary["isVisibleInTranscriptOnly"] = json!(true);
                summary
            }
            _ => continue,
        };
        line(&at, &mut parent, more);
    }
    lines.push(json!({ "type": "custom-title", "customTitle": title, "sessionId": target.id }));
    lines
}

fn codex_lines(target: &Target<'_>, events: &[Event]) -> Vec<Value> {
    let start = format!("{:.3}", target.now);
    let mut lines = vec![
        json!({ "timestamp": start, "type": "session_meta", "payload": {
        "session_id": target.id, "id": target.id, "timestamp": start, "cwd": target.cwd,
        "originator": "sei", "cli_version": target.version, "source": "cli",
        "model_provider": target.provider, "history_mode": "legacy" } }),
    ];
    for event in events {
        let at = when(target, event);
        let mut line = |kind: &str, payload: Value| {
            lines.push(json!({ "timestamp": at, "type": kind, "payload": payload }));
        };
        let message = |role: &str, kind: &str, text: &str| json!({ "type": "message", "role": role, "content": [{ "type": kind, "text": text }] });
        match &event.data {
            Content::Message(Dialogue::User(m)) => {
                line(
                    "event_msg",
                    json!({ "type": "user_message", "message": m.text }),
                );
                line("response_item", message("user", "input_text", &m.text));
            }
            Content::Message(Dialogue::Assistant { message: m, .. }) => {
                line(
                    "event_msg",
                    json!({ "type": "agent_message", "message": m.text }),
                );
                line(
                    "response_item",
                    message("assistant", "output_text", &m.text),
                );
            }
            Content::ToolCall(c) => line(
                "response_item",
                json!({ "type": "function_call",
                "name": c.tool_name, "arguments": input(c).to_string(), "call_id": c.tool_call_id }),
            ),
            Content::ToolResult(r) => line(
                "response_item",
                json!({ "type": "function_call_output",
                "call_id": r.tool_call_id, "output": said(&r.content_blocks) }),
            ),
            Content::Compaction(c) => line("compacted", json!({ "message": c.summary_text })),
            _ => {}
        }
    }
    lines
}

fn pi_lines(target: &Target<'_>, events: &[Event], title: &str) -> Vec<Value> {
    let start = format!("{:.3}", target.now);
    let mut lines = vec![json!({ "type": "session", "version": 3, "id": target.id,
        "timestamp": start, "cwd": target.cwd })];
    let mut line = |at: &str, more: Value| {
        // Pi's own IDs are eight digits; a count cannot collide.
        let (id, parent) = (lines.len(), lines.len() - 1);
        let parent = (parent > 0).then(|| format!("{parent:08x}"));
        let mut record = json!({ "id": format!("{id:08x}"), "parentId": parent, "timestamp": at });
        if let (Value::Object(record), Value::Object(more)) = (&mut record, more) {
            record.extend(more);
        }
        lines.push(record);
    };
    let mut tool = "";
    for (i, event) in events.iter().enumerate() {
        let at = when(target, event);
        let ms = at
            .parse::<jiff::Timestamp>()
            .unwrap_or(target.now)
            .as_millisecond();
        let assistant = |by: &Producer, block: Value, stop: &str| {
            json!({ "role": "assistant", "content": [block],
                "api": by.api.as_deref().unwrap_or("unknown"),
                "provider": by.provider.as_deref().unwrap_or("unknown"),
                "model": by.model.as_deref().unwrap_or("unknown"),
                "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } },
                "stopReason": stop, "timestamp": ms })
        };
        let message = match &event.data {
            Content::Message(Dialogue::User(m)) => {
                json!({ "role": "user", "content": m.text, "timestamp": ms })
            }
            Content::Message(Dialogue::Assistant { message, producer }) => assistant(
                producer,
                json!({ "type": "text", "text": message.text }),
                "stop",
            ),
            Content::ToolCall(c) => {
                tool = &c.tool_name;
                assistant(
                    &c.producer,
                    json!({ "type": "toolCall", "id": c.tool_call_id,
                    "name": c.tool_name, "arguments": input(c) }),
                    "toolUse",
                )
            }
            Content::ToolResult(r) => json!({ "role": "toolResult", "toolCallId": r.tool_call_id,
                "toolName": tool, "content": [{ "type": "text", "text": said(&r.content_blocks) }],
                "isError": r.is_error, "timestamp": ms }),
            Content::Compaction(c) => {
                // Kept from itself on: the summary stands for everything before it.
                line(
                    &at,
                    json!({ "type": "compaction", "summary": c.summary_text,
                    "firstKeptEntryId": format!("{:08x}", i + 1), "tokensBefore": 0 }),
                );
                continue;
            }
            _ => continue,
        };
        line(&at, json!({ "type": "message", "message": message }));
    }
    line(&start, json!({ "type": "session_info", "name": title }));
    lines
}

/// Put a complete file at `path`, readable by its owner only. Never replaces anything, and a
/// crash leaves either the whole file or none.
pub fn install(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let staged = dir.join(format!(".sei-{}", ulid::Ulid::generate()));
    let written = (|| {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::hard_link(&staged, path)
    })();
    let _ = fs::remove_file(&staged);
    written?;
    File::open(dir)?.sync_all()
}
