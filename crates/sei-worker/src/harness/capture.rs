//! What a harness has said so far, turned into live text and facts. The same for every vendor:
//! a driver translates its protocol into these calls and never builds a fact itself.
use super::{Out, TurnLimits, TurnOutcome};
use crate::stream::{self, Block, Redactor};
use sei_types::store::{Cause, ToolProgress, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

/// Work that goes on although its turn ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub kind: PendingKind,
    /// The redacted command line or description.
    pub what: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingKind {
    BgShell,
    Subagent,
    /// The harness is answering something other than a prompt, such as its own finished command.
    Reply,
}

struct Background {
    pending: Pending,
    /// The history already says that it runs on.
    announced: bool,
}

struct Tool {
    name: String,
    /// Redacted.
    input: Value,
    since: jiff::Timestamp,
}

/// A tool's result as the vendor reported it.
pub struct Done<'a> {
    pub output: &'a str,
    pub failed: bool,
    pub exit_code: Option<i64>,
}

/// Results that arrive without a turn cannot be moved to a blob, so they keep this much.
const LATE_BYTES: usize = 16 * 1024;

pub struct Capture {
    /// Names the vendor in recorded reasons.
    vendor: &'static str,
    policy: sei_types::event::CapturePolicy,
    pub redactor: Arc<Redactor>,
    started: Instant,
    /// Which provider, API and model answered, as the vendor reported it. Never guessed: what
    /// it did not say stays null.
    pub producer: Value,
    /// The vendor's turn that answers the prompt; `None` while it does something else.
    pub turn_id: Option<String>,
    /// Messages that have started streaming and not yet completed.
    blocks: HashMap<String, Block>,
    /// Tool calls without a result yet.
    tools: HashMap<String, Tool>,
    /// The calls without a result are not the ones last reported.
    tools_changed: bool,
    background: HashMap<String, Background>,
    /// The turn called a tool, started work beside it or was given guidance, so doing it again
    /// would repeat or lose something.
    pub acted: bool,
    /// What the turn has used so far, as the vendor reported it.
    pub usage: Usage,
    /// What the vendor named as the reason a model request failed.
    pub cause: Option<Cause>,
    /// When a limit it is over ends, in seconds since 1970, if the vendor said so.
    pub retry_at: Option<i64>,
    /// How much of the account's allowance is used.
    pub windows: Vec<sei_types::limit::Window>,
    /// How long the turn ran with no tool running, and since when it does so now.
    model: (Duration, Option<Instant>),
    /// How often the model was asked in this turn, by what the vendor says. One answer can
    /// call several tools.
    pub rounds: u32,
    /// Reports in order, for the caller to send on.
    queue: Vec<Out>,
}

impl Capture {
    pub fn new(vendor: &'static str) -> Self {
        Self {
            vendor,
            policy: late_policy(),
            redactor: Redactor::new([]),
            started: Instant::now(),
            producer: json!({ "provider": null, "api": null, "model": null }),
            turn_id: None,
            blocks: HashMap::new(),
            tools: HashMap::new(),
            tools_changed: false,
            background: HashMap::new(),
            acted: false,
            usage: Usage::default(),
            cause: None,
            retry_at: None,
            windows: Vec::new(),
            model: (Duration::ZERO, None),
            rounds: 0,
            queue: Vec::new(),
        }
    }

    /// A new turn starts. What still runs from earlier ones is kept.
    pub fn begin(&mut self, policy: sei_types::event::CapturePolicy, redactor: Arc<Redactor>) {
        self.policy = policy;
        self.redactor = redactor;
        self.started = Instant::now();
        self.turn_id = None;
        self.acted = false;
        self.usage = Usage::default();
        self.cause = None;
        self.retry_at = None;
        self.windows.clear();
        self.model = (Duration::ZERO, None);
        self.rounds = 0;
    }

    /// The prompt is on its way: the model's time starts.
    pub fn sent(&mut self) {
        self.model.1 = Some(Instant::now());
    }

    /// Which limit the turn is over, if any. A tool that runs is none of the model's time.
    pub fn over(&self, limits: &TurnLimits) -> Option<(Cause, String)> {
        let seconds = |since: Instant| since.elapsed().as_secs();
        let (answer, turn, rounds) = (limits.answer_seconds, limits.turn_seconds, limits.rounds);
        if self.model.1.map(seconds) >= Some(answer.get()) {
            let reason = format!("the model took more than {answer} seconds to answer");
            Some((Cause::TimedOut, reason))
        } else if seconds(self.started) >= turn.get() {
            let reason = format!("the turn took more than {turn} seconds");
            Some((Cause::TooLong, reason))
        } else if self.rounds > rounds.get() {
            let reason = format!("the turn asked the model more than {rounds} times");
            Some((Cause::TooLong, reason))
        } else {
            None
        }
    }

    fn model_stops(&mut self) {
        if let Some(since) = self.model.1.take() {
            self.model.0 += since.elapsed();
        }
    }

    /// What the turn used. Its model time ends here.
    pub fn used(&mut self) -> Usage {
        self.model_stops();
        self.usage.model_ms = u64::try_from(self.model.0.as_millis()).ok();
        self.usage.clone()
    }

    pub fn take(&mut self) -> Vec<Out> {
        if std::mem::take(&mut self.tools_changed) {
            let mut open: Vec<&Tool> = self.tools.values().collect();
            open.sort_by_key(|tool| tool.since);
            let open = open.into_iter().map(|tool| ToolProgress {
                what: ToolProgress::line(&tool.name, &tool.input),
                since: tool.since.to_string(),
            });
            self.queue.push(Out::Running(open.collect()));
        }
        std::mem::take(&mut self.queue)
    }

    pub fn pending(&self) -> Vec<Pending> {
        self.background
            .values()
            .map(|b| b.pending.clone())
            .collect()
    }

    fn fact(&mut self, raw_event_id: Option<String>, content: Value) {
        let fact = json!({
            "id": format!("evt_{}", ulid::Ulid::generate()),
            "turn_id": self.turn_id,
            "raw_event_id": raw_event_id,
            "occurred_at": jiff::Timestamp::now().to_string(),
            "content": content,
        });
        self.queue.push(Out::Facts(vec![fact]));
    }

    /// The vendor showed the guidance as part of the turn's own input.
    pub fn read_guidance(&mut self, item: String) {
        self.queue.push(Out::Steered {
            item,
            state: sei_types::store::SteerState::Read,
            reason: String::new(),
        });
    }

    fn observed(&mut self, payload: Value) {
        self.fact(
            None,
            json!({ "kind": "execution.observed", "payload_json": payload }),
        );
    }

    /// Queue the live text gathered since the last call.
    pub fn flush(&mut self) {
        let deltas = self.blocks.values_mut().filter_map(Block::flush);
        self.queue.extend(deltas.map(Out::Delta));
    }

    fn block(&mut self, id: &str) -> Block {
        self.blocks.remove(id).unwrap_or_else(|| {
            Block::new(
                id.to_owned(),
                self.redactor.clone(),
                self.started,
                &self.policy,
            )
        })
    }

    pub fn delta(&mut self, id: &str, text: &str) {
        let mut block = self.block(id);
        block.delta(text, Instant::now(), &self.policy);
        self.blocks.insert(id.to_owned(), block);
    }

    /// A finished message. Its full text replaces what was streamed.
    pub fn message(&mut self, id: &str, text: &str, outcome: Option<&mut TurnOutcome>) {
        let mut fact = self
            .block(id)
            .complete(text, &self.redactor, Instant::now());
        fact["payload_json"]["producer"] = self.producer.clone();
        if let Some(outcome) = outcome {
            outcome.message = fact["payload_json"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
        }
        self.fact(Some(format!("{id}#message")), fact);
    }

    /// A call was made. Nothing is recorded before its result: an unfinished call must not
    /// read as one that was carried out.
    pub fn tool(&mut self, id: &str, name: &str, input: &Value) {
        let input = self.redactor.json(input);
        let name = name.to_owned();
        let since = jiff::Timestamp::now();
        self.tools
            .insert(id.to_owned(), Tool { name, input, since });
        self.tools_changed = true;
        self.acted = true;
        self.model_stops();
    }

    /// Record a call with its result. Returns the call's redacted input.
    pub fn tool_done(&mut self, id: &str, done: &Done<'_>) -> Option<(String, Value)> {
        let Tool { name, input, .. } = self.tools.remove(id)?;
        self.tools_changed = true;
        if self.tools.is_empty() {
            self.sent();
        }
        // A copy would outlive the entry it was made of when that is erased.
        let output = super::diary::instead_of_copy(&name).unwrap_or(done.output);
        let (result, blob) = stream::tool_output(output, &self.redactor, &self.policy);
        let mut payload = json!({
            "tool_call_id": id,
            "is_error": done.failed,
            "content_blocks": [{ "type": "text", "text": result["text"] }],
        });
        if let Some(code) = done.exit_code {
            payload["exit_code"] = json!(code);
        }
        if let Some(blob) = blob {
            let sha256 = format!("{:x}", sha2::Sha256::digest(blob.as_bytes()));
            payload["blob_sha256"] = json!(sha256);
            self.queue.push(Out::Blob { sha256, text: blob });
        }
        for key in ["byte_length", "capture"] {
            if !result[key].is_null() {
                payload[key] = result[key].clone();
            }
        }
        let call = json!({ "kind": "tool.call", "payload_json": {
            "tool_call_id": id, "tool_name": name,
            "producer": self.producer,
            "input": input, "input_is_raw_string": false,
        } });
        // One batch, so the history never holds one without the other.
        self.fact(Some(format!("{id}#call")), call);
        let Some(Out::Facts(mut pair)) = self.queue.pop() else {
            unreachable!("just queued")
        };
        self.fact(
            Some(format!("{id}#result")),
            json!({ "kind": "tool.result", "payload_json": payload }),
        );
        if let Some(Out::Facts(result)) = self.queue.last_mut() {
            pair.append(result);
            *result = pair;
        }
        Some((name, input))
    }

    pub fn knows(&self, id: &str) -> bool {
        self.tools.contains_key(id)
    }

    /// A call was made and has no result.
    pub fn unfinished(&self) -> bool {
        !self.tools.is_empty()
    }

    /// This turn started work that is still going on.
    pub fn left_background(&self) -> bool {
        self.background.values().any(|b| !b.announced)
    }

    /// Work that ended inside the turn it belongs to, which the history shows already.
    pub fn forget(&mut self, id: &str) {
        self.background.remove(id);
    }

    /// The history says that this goes on beside its turn.
    pub fn announced(&self, id: &str) -> bool {
        self.background.get(id).is_some_and(|b| b.announced)
    }

    pub fn runs_on(&self, id: &str) -> bool {
        self.background.contains_key(id)
    }

    /// Something works beside the turn, and may outlive it.
    pub fn background(&mut self, id: &str, kind: PendingKind, what: &str) {
        self.acted = true;
        let what = self.redactor.all(what).text;
        self.background.entry(id.to_owned()).or_insert(Background {
            pending: Pending { kind, what },
            announced: false,
        });
    }

    /// Every call without a result goes on beside the turn.
    pub fn leave_running(&mut self) {
        for (id, tool) in std::mem::take(&mut self.tools) {
            let what = tool.input["command"].as_str().unwrap_or(&tool.name);
            self.background(&id, PendingKind::BgShell, what);
        }
    }

    /// Background work ended. Recorded as `outcome`, with the basis for it and any output.
    pub fn background_done(&mut self, id: &str, outcome: &str, reason: &str, output: &str) {
        if self.background.remove(id).is_none() {
            return;
        }
        let reason = self.redactor.all(reason).text;
        let mut payload = json!({ "scope": "tool", "tool_call_id": id, "phase": "settled",
            "outcome": outcome, "reason": reason,
            "capture": { "source": "harness", "completeness": "complete" } });
        if !output.is_empty() {
            let (result, _) = stream::tool_output(output, &self.redactor, &late_policy());
            payload["content_blocks"] = json!([{ "type": "text", "text": result["text"] }]);
            if !result["capture"].is_null() {
                payload["capture"] = result["capture"].clone();
            }
        }
        self.observed(payload);
    }

    /// Background work is gone and nobody said how it ended.
    pub fn background_lost(&mut self, id: &str) {
        if self.background.remove(id).is_some() {
            let reason = format!("{} stopped listing it without a result", self.vendor);
            self.observed(unknown(id, &reason));
        }
    }

    pub fn background_ids(&self) -> Vec<String> {
        self.background.keys().cloned().collect()
    }

    /// Something visible about the turn itself that does not end it, such as the vendor's own
    /// retry. Sei adds no retry to it.
    pub fn progress(&mut self, what: &str) {
        let reason = self.redactor.all(what).text;
        self.observed(
            json!({ "scope": "turn", "phase": "progress", "reason": reason,
            "capture": { "source": "harness", "completeness": "metadata_only" } }),
        );
    }

    /// The vendor replaced earlier context by a summary: what was sent before is no longer in
    /// front of the model word for word. The host fills in the position.
    pub fn compacted(&mut self, how: &str) {
        self.fact(
            None,
            json!({ "kind": "compaction", "payload_json": { "summary_text": "",
                "boundary_stream_seq": 0, "source_subtype": how } }),
        );
    }

    /// The turn is over. Whatever was still open is frozen in one batch, so the end is atomic
    /// in the history. Background work is recorded as running on when the vendor process
    /// `stays`; otherwise it is lost, like every call without a result.
    pub fn close(&mut self, stays: bool) {
        let now = Instant::now();
        let earlier = self.queue.len();
        for (id, block) in std::mem::take(&mut self.blocks) {
            let mut frozen = block.interrupt(&self.redactor, now);
            frozen["payload_json"]["producer"] = self.producer.clone();
            self.fact(Some(format!("{id}#partial")), frozen);
        }
        let stopped = format!("{} was stopped before it reported a result", self.vendor);
        for (id, tool) in std::mem::take(&mut self.tools) {
            // One of Sei's own may have done its work, and nothing else says what it was about.
            let what = match super::diary::ours(&tool.name) {
                true => format!("{stopped}: {} {}", tool.name, tool.input),
                false => stopped.clone(),
            };
            self.observed(unknown(&id, &what.chars().take(500).collect::<String>()));
        }
        if stays {
            let new: Vec<String> = self
                .background
                .iter_mut()
                .filter_map(|(id, b)| {
                    (!std::mem::replace(&mut b.announced, true)).then(|| id.clone())
                })
                .collect();
            for id in new {
                self.observed(
                    json!({ "scope": "tool", "tool_call_id": id, "phase": "progress",
                    "reason": "still running when the turn ended",
                    "capture": { "source": "harness", "completeness": "complete" } }),
                );
            }
        } else {
            for (id, _) in std::mem::take(&mut self.background) {
                self.observed(unknown(&id, &stopped));
            }
        }
        let last = self.queue.split_off(earlier);
        let batch: Vec<Value> = last
            .into_iter()
            .filter_map(|out| match out {
                Out::Facts(facts) => Some(facts),
                _ => None,
            })
            .flatten()
            .collect();
        if !batch.is_empty() {
            self.queue.push(Out::Facts(batch));
        }
        self.turn_id = None;
        self.policy = late_policy();
    }

    /// The facts gathered without a turn. There is nobody to show live text to.
    pub fn late(&mut self) -> Vec<Value> {
        self.take()
            .into_iter()
            .filter_map(|out| match out {
                Out::Facts(facts) => Some(facts),
                _ => None,
            })
            .flatten()
            .collect()
    }
}

fn late_policy() -> sei_types::event::CapturePolicy {
    sei_types::event::CapturePolicy {
        inline_bytes: LATE_BYTES,
        max_object_bytes: LATE_BYTES,
        ..Default::default()
    }
}

fn unknown(id: &str, reason: &str) -> Value {
    json!({ "scope": "tool", "tool_call_id": id, "phase": "observation_lost",
        "outcome": "unknown", "reason": reason,
        "capture": { "source": "harness", "completeness": "unknown" } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_call_of_seis_own_says_what_it_was_about() {
        let mut capture = Capture::new("Codex");
        let asked = json!({ "flow": "flw_1" });
        capture.tool("own", "mcp__sei__sei_retry_workflow", &asked);
        capture.tool("other", "shell", &json!({ "command": "make" }));
        capture.close(false);
        let mut said = HashMap::new();
        for out in capture.take() {
            let Out::Facts(facts) = out else { continue };
            for fact in facts {
                let lost = &fact["content"]["payload_json"];
                assert_eq!(lost["phase"], "observation_lost");
                let why = lost["reason"].as_str().unwrap().to_owned();
                said.insert(lost["tool_call_id"].as_str().unwrap().to_owned(), why);
            }
        }
        assert!(said["own"].contains("sei_retry_workflow") && said["own"].contains("flw_1"));
        assert!(!said["other"].contains("make"));
    }
}
