//! Request mode (`sei -p`, `--bg`, `-c`, `-r`) and following a Session's output.
use clap::{Parser, ValueEnum};
use sei_link::{
    live::{Applied, LiveView, block_of},
    local::{Connection, LinkError},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    Text,
    Json,
    StreamJson,
}

/// `sei` with a prompt: delegate a turn, continue or resume a Session, or follow one.
#[derive(Parser)]
#[command(name = "sei", disable_version_flag = true)]
pub struct Request {
    #[arg(long, value_name = "PATH")]
    pub home: Option<PathBuf>,
    #[arg(long, value_name = "NAME")]
    pub host: Option<String>,
    /// Wait for the result, print it and exit.
    #[arg(short = 'p', long = "print", conflicts_with = "background")]
    pub print: bool,
    /// Return once the work is durably accepted; it goes on after this command exits.
    #[arg(long = "bg", visible_alias = "background")]
    pub background: bool,
    /// Continue the conversation last used from this directory.
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    pub continue_: bool,
    /// Resume a Session by its full ID or its exact name.
    #[arg(short = 'r', long = "resume", num_args = 0..=1, default_missing_value = "", value_name = "ID|NAME")]
    pub resume: Option<String>,
    /// With --resume: go on in a new native session, because the old one is gone. It starts
    /// from the end of the stored history.
    #[arg(long, requires = "resume")]
    pub rebuild: bool,
    /// With --continue or --resume: leave that Session as it is and go on in a new one that
    /// starts with its history.
    #[arg(long = "fork-session")]
    pub fork_session: bool,
    #[arg(long = "output-format", value_enum, conflicts_with = "background")]
    pub output_format: Option<Format>,
    /// With --bg: print the acceptance as one JSON object.
    #[arg(long, requires = "background")]
    pub json: bool,
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long)]
    pub workspace: Option<String>,
    /// What runs the prompt: codex (the default for a new Session), claude or pi. An existing
    /// Session goes on with it from now on.
    #[arg(long, value_name = "NAME")]
    pub harness: Option<String>,
    /// A model that harness knows. Without it, the harness chooses.
    #[arg(long)]
    pub model: Option<String>,
    /// How much the model is to think, in the harness's own words, such as `low` or `high`.
    #[arg(long)]
    pub effort: Option<String>,
    #[arg(long = "pass-env", value_name = "NAME")]
    pub pass_env: Vec<String>,
    #[command(flatten)]
    pub verify: crate::Verify,
    /// A text or an image that goes with it. `evt_…#1` is the second one of an earlier message.
    #[arg(long, value_name = "FILE")]
    pub attach: Vec<String>,
    pub prompt: Option<String>,
}

const REQUEST_FLAGS: [&str; 8] = [
    "-p",
    "--print",
    "--bg",
    "--background",
    "-c",
    "--continue",
    "-r",
    "--resume",
];

/// Whether `args` asks for request mode: a request flag before any subcommand word. Then
/// every later word is the prompt, even one that names a subcommand.
pub fn wanted(args: &[String]) -> bool {
    let mut words = args.iter().skip(1);
    while let Some(word) = words.next() {
        if word == "--" {
            return false;
        }
        if word == "--home" || word == "--host" {
            words.next();
            continue;
        }
        let flag = word.split('=').next().unwrap_or(word);
        if REQUEST_FLAGS.contains(&flag) {
            return true;
        }
        if !word.starts_with('-') {
            return false;
        }
    }
    false
}

pub async fn run(home: &Path, request: Request) -> Result<(), (u8, String)> {
    let cwd = crate::here().map_err(|e| (1, e.to_string()))?;
    let format = request.output_format.unwrap_or(Format::Text);
    if request.verify.command.is_some() && (request.continue_ || request.resume.is_some()) {
        return Err((
            2,
            "--verify applies to a new request, not to --continue or --resume".into(),
        ));
    }
    if request.fork_session && !request.continue_ && request.resume.is_none() {
        return Err((2, "--fork-session needs --continue or --resume".into()));
    }
    let mut connection = connect(home).await?;
    let target = match (&request.resume, request.continue_) {
        (Some(target), _) if target.is_empty() => {
            return Err((
                2,
                "pass a Session ID or name to --resume; there is no picker here".into(),
            ));
        }
        (Some(target), _) => Some(target.clone()),
        (None, true) => {
            let recent = connection
                .call("session.recent", json!({ "cwd": cwd }))
                .await
                .map_err(crate::fail)?;
            let Some(id) = recent["session_id"].as_str() else {
                return Err((2, "nothing to continue from this directory".into()));
            };
            Some(id.to_owned())
        }
        (None, false) => None,
    };
    let Some(prompt) = request.prompt.filter(|p| !p.trim().is_empty()) else {
        // No input: only following an existing Session makes sense.
        let Some(target) = target else {
            return Err((2, "no prompt given".into()));
        };
        if request.print || request.background {
            return Err((2, "--print and --bg need a prompt".into()));
        }
        if request.fork_session {
            return Err((2, "--fork-session needs a prompt".into()));
        }
        return follow(&mut connection, &target, true, false, &cwd).await;
    };
    let target = match target.as_ref().filter(|_| request.fork_session) {
        None => target,
        Some(source) => {
            let look = json!({ "target": source, "preview": true });
            let end = (connection.call("agent.rewind", look).await).map_err(crate::fail)?;
            let params = json!({ "target": source, "at_seq": end["at_seq"] });
            let key = Some(crate::new_key());
            let forked = connection.call_keyed("agent.fork", params, key).await;
            let forked = forked.map_err(crate::fail)?;
            eprintln!(
                "forked into {}",
                forked["session_id"].as_str().unwrap_or_default()
            );
            forked["session_id"].as_str().map(str::to_owned)
        }
    };
    let (method, mut params) = match &target {
        Some(target) => (
            "session.resume",
            json!({ "target": target, "rebuild": request.rebuild }),
        ),
        None => {
            if request.project.is_none() == request.workspace.is_none() {
                return Err((2, "pass exactly one of --project or --workspace".into()));
            }
            (
                "session.exec",
                json!({ "project_id": request.project, "workspace_id": request.workspace }),
            )
        }
    };
    params["prompt"] = json!(prompt);
    params["attach"] = crate::attach::hand_over(home, &request.attach).await?;
    params["harness"] = json!(request.harness);
    params["model"] = json!(request.model);
    params["effort"] = json!(request.effort);
    params["pass_env"] = json!(request.pass_env);
    params["cwd"] = json!(cwd);
    params["background"] = json!(request.background);
    params["interactive"] = json!(crate::attended());
    params["verify"] = json!(request.verify.command);
    params["repair_attempts"] = json!(request.verify.repair_attempts);
    let key = crate::new_key();
    if request.background {
        let accepted = connection.call_keyed(method, params, Some(key)).await;
        let accepted = accepted.map_err(crate::fail)?;
        let session = accepted["session"]["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if request.json {
            println!("{accepted}");
        } else {
            println!("{session}");
            eprintln!(
                "accepted; follow with `sei attach {session}`, stop with `sei stop {session}`"
            );
        }
        return Ok(());
    }
    let call =
        async |connection: &mut Connection| turn(connection, method, params, key, format).await;
    crate::foreground(connection, call, |result| match format {
        Format::Text => println!(
            "{}",
            result["outcome"]["message"].as_str().unwrap_or_default()
        ),
        Format::Json | Format::StreamJson => println!("{result}"),
    })
    .await
}

pub async fn connect(home: &Path) -> Result<Connection, (u8, String)> {
    crate::open(home).await.map_err(crate::fail)
}

async fn turn(
    connection: &mut Connection,
    method: &str,
    params: Value,
    key: String,
    format: Format,
) -> Result<Value, LinkError> {
    let mut printer = Printer::default();
    connection
        .call_streaming(method, params, Some(key), |topic, data| match format {
            Format::StreamJson => println!("{}", json!({ "topic": topic, "data": data })),
            Format::Json => {}
            // Live text goes to stderr; stdout carries only the answer.
            Format::Text => printer.live(topic, data, &mut std::io::stderr()),
        })
        .await
}

/// Follow a Session: its history, then its live turn until it settles. Leaving never stops
/// the turn. A client that falls behind or loses text starts over from its last cursor.
pub async fn follow(
    connection: &mut Connection,
    target: &str,
    live: bool,
    positions: bool,
    cwd: &str,
) -> Result<(), (u8, String)> {
    let mut printer = Printer {
        positions,
        ..Printer::default()
    };
    let mut led_to = Vec::new();
    if !positions {
        // Shown where it was asked for. Whoever may not see all work, or asks an older Sei, reads the
        // rest without it.
        let of = connection.call("session.outcomes", json!({ "target": target }));
        match of.await {
            Ok(all) => {
                let list = |name: &str| all[name].as_array().cloned().unwrap_or_default();
                (printer.outcomes, led_to) = (list("outcomes"), list("led_to"));
            }
            Err(LinkError::Refused(_)) => {}
            Err(e) => return Err(crate::fail(e)),
        }
    }
    let mut cursor: Option<String> = None;
    for _ in 0..8 {
        printer.gap = false;
        let mut caught_up = None;
        let params = json!({ "target": target, "follow": live, "cursor": cursor, "cwd": cwd });
        let result = connection
            .call_streaming("session.attach", params, None, |topic, data| {
                if topic == "stream.caught_up" {
                    caught_up = data["cursor"].as_str().map(str::to_owned);
                }
                printer.show(topic, data, &mut std::io::stdout());
            })
            .await;
        if caught_up.is_some() {
            cursor = caught_up;
        }
        match result {
            Ok(result) => {
                if printer.gap && result["status"] == "running" {
                    continue;
                }
                for next in &led_to {
                    let text = |name: &str| crate::line(next[name].as_str().unwrap_or_default());
                    let into = match next["session_id"].as_str() {
                        Some(session) if result["session_id"] == session => String::new(),
                        Some(session) => format!(" in {}", crate::line(session)),
                        None => ", not begun yet".to_owned(),
                    };
                    eprintln!(
                        "[goes on with {}  {}{into}]",
                        text("work_item_id"),
                        text("title")
                    );
                }
                eprintln!(
                    "[{}: {}]",
                    result["session_id"].as_str().unwrap_or_default(),
                    result["status"].as_str().unwrap_or_default()
                );
                return Ok(());
            }
            Err(LinkError::Refused(e)) if e.code == sei_types::error::ErrorCode::ResyncRequired => {
                cursor = None;
                printer.restart();
            }
            Err(e) => return Err(crate::fail(e)),
        }
    }
    Err((1, "the Session's view kept changing; try again".into()))
}

/// Renders events once each and joins live text by offset, so a replayed or resumed view
/// never prints anything twice.
#[derive(Default)]
pub struct Printer {
    view: LiveView,
    shown: HashMap<String, String>,
    printed: HashSet<String>,
    /// Live text is missing.
    pub gap: bool,
    positions: bool,
    /// Work that goes back to the messages.
    outcomes: Vec<Value>,
}

impl Printer {
    fn live(&mut self, topic: &str, data: &Value, out: &mut impl Write) {
        if topic == "agent.delta" {
            self.delta(data, out);
        }
    }

    /// The history comes anew: what was shown of it is skipped, and open blocks start clean.
    pub fn restart(&mut self) {
        self.view.reset();
        self.shown.clear();
    }

    pub fn show(&mut self, topic: &str, data: &Value, out: &mut impl Write) {
        match topic {
            "agent.delta" => self.delta(data, out),
            "agent.event" => self.event(&data["event"], out),
            "stream.purged" => {
                let _ = writeln!(out, "[part of the history was purged here]");
            }
            _ => {}
        }
    }

    fn delta(&mut self, data: &Value, out: &mut impl Write) {
        let (Some(block), Some(revision), Some(text)) = (
            data["block"].as_str(),
            data["revision"].as_u64(),
            data["text"].as_str(),
        ) else {
            return;
        };
        let applied = if data["snapshot"] == true {
            self.view.snapshot(block, revision, text)
        } else {
            let offset = data["offset"].as_u64().unwrap_or_default() as usize;
            self.view.delta(block, revision, offset, text)
        };
        match applied {
            Applied::Append(more) => {
                self.shown
                    .entry(block.to_owned())
                    .or_default()
                    .push_str(&more);
                let _ = write!(out, "{more}");
            }
            Applied::Replace(all) => {
                let shown = self.shown.entry(block.to_owned()).or_default();
                // Print only what the reader has not seen yet, else the whole new text.
                match all.strip_prefix(shown.as_str()) {
                    Some(rest) => {
                        let _ = write!(out, "{rest}");
                    }
                    None => {
                        let _ = write!(out, "\n{all}");
                    }
                }
                *shown = all;
            }
            Applied::Ignored => {}
            Applied::Gap => self.gap = true,
        }
        let _ = out.flush();
    }

    fn event(&mut self, event: &Value, out: &mut impl Write) {
        let Some(id) = event["id"].as_str() else {
            return;
        };
        if !self.printed.insert(id.to_owned()) {
            return;
        }
        let text = event["payload_json"]["text"].as_str().unwrap_or_default();
        if self.positions {
            let whole = event["stream_seq"] == event["batch_end_stream_seq"];
            let start: String = text.chars().take(60).collect();
            let _ = writeln!(
                out,
                "{}{}  {}  {}  {}",
                event["seq"],
                if whole { "*" } else { "" },
                event["kind"].as_str().unwrap_or_default(),
                event["id"].as_str().unwrap_or_default(),
                crate::line(&start)
            );
            return;
        }
        match event["kind"].as_str() {
            Some("message.user") => {
                let _ = writeln!(out, "> {text}");
                let files = &event["payload_json"]["content_blocks"];
                if let Some(files) = crate::attach::names(files) {
                    let _ = writeln!(out, "> with {files}");
                }
                for one in self.outcomes.iter().filter(|one| one["event_id"] == id) {
                    let text = |name: &str| crate::line(one[name].as_str().unwrap_or_default());
                    let result = &one["result"];
                    let result = match result["result"].as_str() {
                        Some(name) => {
                            let state = result["state"].as_str().unwrap_or_default();
                            format!("  {} {}", crate::line(name), crate::line(state))
                        }
                        None => String::new(),
                    };
                    let (state, work, title) = (text("state"), text("work_item_id"), text("title"));
                    let _ = writeln!(out, "  [{state}: {work}  {title}{result}]");
                }
            }
            // The host's own word, which no model said.
            Some("message.system") => {
                let _ = writeln!(out, "[sei: {text}]");
            }
            Some("message.assistant") => {
                let block = event["raw_event_id"].as_str().and_then(block_of);
                let shown = block
                    .inspect(|b| {
                        self.view.finish(b);
                    })
                    .and_then(|b| self.shown.remove(b))
                    .unwrap_or_default();
                // The committed text replaces the live draft; print what the draft lacked.
                match text.strip_prefix(shown.as_str()) {
                    Some(rest) => {
                        let _ = writeln!(out, "{rest}");
                    }
                    None => {
                        let _ = writeln!(out, "\n{text}");
                    }
                }
            }
            Some("execution.observed") => {
                let p = &event["payload_json"];
                if p["scope"] == "verification" {
                    let _ = writeln!(
                        out,
                        "[check {}: {}]",
                        p["outcome"].as_str().unwrap_or("?"),
                        p["reason"].as_str().unwrap_or_default()
                    );
                }
                if p["scope"] == "turn" && p["phase"] == "progress" {
                    let _ = writeln!(out, "[{}]", p["reason"].as_str().unwrap_or_default());
                } else if p["scope"] == "turn" {
                    let _ = writeln!(
                        out,
                        "[turn {}: {}]",
                        p["outcome"].as_str().unwrap_or("?"),
                        p["reason"].as_str().unwrap_or_default()
                    );
                }
            }
            _ => {}
        }
        let _ = out.flush();
    }
}
