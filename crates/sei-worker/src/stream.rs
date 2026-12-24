//! Turn vendor deltas into safe live text and finalized facts. Live text, frozen partials, final
//! messages and tool output all leave through the same redaction: the secret values this turn
//! was given and high-confidence key shapes, matched across frame boundaries.
use sei_types::event::{CapturePolicy, CompactStreamTrace, StreamStats};
use serde_json::{Value, json};
use std::{sync::Arc, time::Instant};

const MARK: &str = "[REDACTED]";
/// Key shapes that never occur in ordinary text, each followed by at least `KEY_BODY` key characters.
const KEY_PREFIXES: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "AIza",
];
const KEY_BODY: usize = 16;
/// A key-shaped token longer than this is redacted without waiting for its end.
const MAX_HELD_TOKEN: usize = 4096;
/// A known secret's unfinished prefix this long at the end of a stream is dropped, not shown.
const MIN_UNSAFE_PREFIX: usize = 4;
/// Known secret values shorter than this would mask ordinary text and are not matched.
const MIN_SECRET: usize = 6;

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

enum Shape {
    Key,
    Maybe,
    No,
}

fn shape(token: &str) -> Shape {
    for prefix in KEY_PREFIXES {
        if let Some(body) = token.strip_prefix(prefix) {
            return if body.len() >= KEY_BODY {
                Shape::Key
            } else {
                Shape::Maybe
            };
        }
        if prefix.starts_with(token) {
            return Shape::Maybe;
        }
    }
    Shape::No
}

#[derive(Debug, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

/// Redacted text and what redaction did to it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Clean {
    pub text: String,
    pub replaced: u32,
    /// An unfinished secret prefix at the end could not be judged and was left out.
    pub omitted: bool,
}

impl Clean {
    /// Loss entries for `field`, empty when redaction changed nothing.
    pub fn losses(&self, field: &str) -> Vec<Value> {
        let mut losses = Vec::new();
        if self.replaced > 0 {
            losses.push(json!({ "field": field, "reason": "redacted" }));
        }
        if self.omitted {
            losses.push(json!({ "field": field, "reason": "redacted_unverified_tail" }));
        }
        losses
    }
}

impl Redactor {
    pub fn new(values: impl IntoIterator<Item = String>) -> Arc<Self> {
        let mut secrets: Vec<String> = values
            .into_iter()
            .filter(|v| v.len() >= MIN_SECRET)
            .collect();
        // The longest match wins where one secret is a prefix of another.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        Arc::new(Self { secrets })
    }

    pub fn all(self: &Arc<Self>, text: &str) -> Clean {
        let mut stream = Stream::new(self.clone());
        let mut clean = stream.push(text);
        let tail = stream.finish();
        clean.push_str(&tail.text);
        Clean {
            text: clean,
            replaced: tail.replaced,
            omitted: tail.omitted,
        }
    }
}

impl Redactor {
    /// A file as it may be shown. Without text there is nowhere to cut a secret out, so a file
    /// like that with one in it is not shown.
    pub fn file(self: &Arc<Self>, bytes: Vec<u8>) -> Option<Vec<u8>> {
        match String::from_utf8(bytes) {
            Ok(text) => Some(self.all(&text).text.into_bytes()),
            Err(e) => {
                let bytes = e.into_bytes();
                let holds = |secret: &String| {
                    (bytes.windows(secret.len())).any(|part| part == secret.as_bytes())
                };
                (!self.secrets.iter().any(holds)).then_some(bytes)
            }
        }
    }
}

/// Longest text kept of one field of a tool's input.
const MAX_FIELD: usize = 16 * 1024;

impl Redactor {
    /// `value` with every text in it redacted and cut to a bounded length.
    pub fn json(self: &Arc<Self>, value: &Value) -> Value {
        self.each(value, MAX_FIELD)
    }

    /// The same, for what is of no use in parts. Whoever asks bounds it.
    pub fn whole(self: &Arc<Self>, value: &Value) -> Value {
        self.each(value, usize::MAX)
    }

    fn each(self: &Arc<Self>, value: &Value, most: usize) -> Value {
        match value {
            Value::String(text) => {
                let mut text = self.all(text).text;
                if text.len() > most {
                    let whole = text.len();
                    text.truncate(text.floor_char_boundary(most));
                    text.push_str(&format!("... [cut: {whole} bytes in all]"));
                }
                Value::String(text)
            }
            Value::Array(items) => items.iter().map(|v| self.each(v, most)).collect(),
            Value::Object(fields) => fields
                .iter()
                .map(|(k, v)| (self.all(k).text, self.each(v, most)))
                .collect(),
            other => other.clone(),
        }
    }
}

/// Redaction over a stream of chunks. Whatever could still turn out to be a secret is held
/// back until the next chunk settles it.
pub struct Stream {
    redactor: Arc<Redactor>,
    pending: String,
    after_key_char: bool,
    swallowing: bool,
    replaced: u32,
}

impl Stream {
    pub fn new(redactor: Arc<Redactor>) -> Self {
        Self {
            redactor,
            pending: String::new(),
            after_key_char: false,
            swallowing: false,
            replaced: 0,
        }
    }

    /// The text that is safe to show now.
    pub fn push(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        self.scan(false).0
    }

    /// The rest, at the end of the stream.
    pub fn finish(mut self) -> Clean {
        let (text, omitted) = self.scan(true);
        Clean {
            text,
            replaced: self.replaced,
            omitted,
        }
    }

    fn scan(&mut self, last: bool) -> (String, bool) {
        let text = std::mem::take(&mut self.pending);
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < text.len() {
            let rest = &text[i..];
            let c = rest.chars().next().unwrap_or_default();
            if self.swallowing {
                if is_key_char(c) {
                    i += c.len_utf8();
                    continue;
                }
                self.swallowing = false;
            }
            if let Some(secret) = self
                .redactor
                .secrets
                .iter()
                .find(|s| rest.starts_with(s.as_str()))
            {
                out.push_str(MARK);
                self.replaced += 1;
                self.after_key_char = false;
                i += secret.len();
                continue;
            }
            if self.redactor.secrets.iter().any(|s| s.starts_with(rest)) {
                if !last {
                    self.pending = rest.to_owned();
                    return (out, false);
                }
                if rest.len() >= MIN_UNSAFE_PREFIX {
                    return (out, true);
                }
            }
            if !self.after_key_char && is_key_char(c) {
                let len = rest.find(|c| !is_key_char(c)).unwrap_or(rest.len());
                let token = &rest[..len];
                let ended = len < rest.len() || last;
                match shape(token) {
                    Shape::Key if ended => {
                        out.push_str(MARK);
                        self.replaced += 1;
                        i += len;
                        continue;
                    }
                    Shape::Key if len > MAX_HELD_TOKEN => {
                        out.push_str(MARK);
                        self.replaced += 1;
                        self.swallowing = true;
                        i += len;
                        continue;
                    }
                    Shape::Key | Shape::Maybe if !ended => {
                        self.pending = rest.to_owned();
                        return (out, false);
                    }
                    _ => {}
                }
            }
            out.push(c);
            self.after_key_char = is_key_char(c);
            i += c.len_utf8();
        }
        (out, false)
    }
}

/// One streamed text block, such as an agent message, from its first delta to its end.
pub struct Block {
    pub id: String,
    raw: String,
    truncated: bool,
    live: Stream,
    unsent: String,
    sent: usize,
    started: Instant,
    first: Option<Instant>,
    last: Option<Instant>,
    deltas: u64,
    max_gap: u64,
    trace: Option<CompactStreamTrace>,
}

/// Safe live text for one block, by UTF-8 byte offset in the redacted text. Never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub block: String,
    pub revision: u32,
    pub offset: usize,
    pub text: String,
}

fn ms(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl Block {
    pub fn new(
        id: String,
        redactor: Arc<Redactor>,
        started: Instant,
        policy: &CapturePolicy,
    ) -> Self {
        Self {
            id,
            raw: String::new(),
            truncated: false,
            live: Stream::new(redactor),
            unsent: String::new(),
            sent: 0,
            started,
            first: None,
            last: None,
            deltas: 0,
            max_gap: 0,
            trace: policy.trace.then(CompactStreamTrace::default),
        }
    }

    /// Count one vendor delta, before any merging, and buffer its safe part.
    pub fn delta(&mut self, text: &str, now: Instant, policy: &CapturePolicy) {
        let gap = self.last.map_or(0, |last| ms(now - last));
        self.max_gap = self.max_gap.max(gap);
        self.first.get_or_insert(now);
        self.last = Some(now);
        self.deltas += 1;
        if let Some(trace) = &mut self.trace {
            if trace.points.len() < policy.trace_points {
                trace.points.push([gap, text.len() as u64]);
            } else {
                trace.truncated = true;
            }
        }
        if self.raw.len() + text.len() <= policy.max_object_bytes {
            self.raw.push_str(text);
        } else {
            self.truncated = true;
        }
        let safe = self.live.push(text);
        self.unsent.push_str(&safe);
    }

    /// Live text gathered since the last flush.
    pub fn flush(&mut self) -> Option<Delta> {
        if self.unsent.is_empty() {
            return None;
        }
        let text = std::mem::take(&mut self.unsent);
        let delta = Delta {
            block: self.id.clone(),
            revision: 0,
            offset: self.sent,
            text,
        };
        self.sent += delta.text.len();
        Some(delta)
    }

    fn stats(&self, end: Instant) -> StreamStats {
        StreamStats {
            ttft_ms: self.first.map(|f| ms(f - self.started)),
            decode_ms: self.first.map(|f| ms(end - f)),
            delta_count: (self.deltas > 0).then_some(self.deltas),
            max_gap_ms: (self.deltas > 1).then_some(self.max_gap),
        }
    }

    /// The finalized message. The vendor's full final text is redacted on its own and replaces
    /// whatever was streamed, even when it is shorter.
    pub fn complete(self, final_text: &str, redactor: &Arc<Redactor>, now: Instant) -> Value {
        let clean = redactor.all(final_text);
        let losses = clean.losses("text");
        let capture = (!losses.is_empty())
            .then(|| json!({ "source": "harness", "completeness": "complete", "losses": losses }));
        self.message(clean.text, capture, now)
    }

    /// Freeze what streamed before the turn stopped, marked partial.
    pub fn interrupt(self, redactor: &Arc<Redactor>, now: Instant) -> Value {
        let clean = redactor.all(&self.raw);
        let mut losses = vec![json!({ "field": "text", "reason": "stream_interrupted" })];
        if self.truncated {
            losses.push(json!({ "field": "text", "reason": "truncated" }));
        }
        losses.extend(clean.losses("text"));
        let capture = json!({ "source": "harness", "completeness": "partial", "losses": losses });
        self.message(clean.text, Some(capture), now)
    }

    fn message(&self, text: String, capture: Option<Value>, now: Instant) -> Value {
        let mut payload = json!({
            "text": text,
            "content_blocks": [{ "type": "text", "text": text }],
            "producer": { "provider": null, "api": null, "model": null },
            "stats": self.stats(now),
        });
        if let Some(capture) = capture {
            payload["capture"] = capture;
        }
        if let Some(trace) = &self.trace {
            payload["trace"] = json!(trace);
        }
        json!({ "kind": "message.assistant", "payload_json": payload })
    }
}

/// A tool's output, redacted first. Within the inline budget it stays in the event; up to the
/// object limit it moves to a blob and the event keeps a preview; beyond, only the preview stays
/// and the event records the loss. Returns the result content and the blob text, if any.
pub fn tool_output(
    output: &str,
    redactor: &Arc<Redactor>,
    policy: &CapturePolicy,
) -> (Value, Option<String>) {
    let clean = redactor.all(output);
    let len = clean.text.len();
    let mut losses = clean.losses("content_blocks");
    if len <= policy.inline_bytes {
        let capture = (!losses.is_empty())
            .then(|| json!({ "source": "harness", "completeness": "complete", "losses": losses }));
        return (json!({ "text": clean.text, "capture": capture }), None);
    }
    let preview = preview(&clean.text, PREVIEW_BYTES);
    if len <= policy.max_object_bytes {
        let capture = (!losses.is_empty())
            .then(|| json!({ "source": "harness", "completeness": "complete", "losses": losses }));
        return (
            json!({ "text": preview, "byte_length": len, "capture": capture }),
            Some(clean.text),
        );
    }
    losses.push(json!({
        "field": "content_blocks",
        "reason": format!("spill_capped: limit_bytes={}, observed_bytes={len}", policy.max_object_bytes),
    }));
    (
        json!({ "text": preview, "byte_length": len,
                "capture": { "source": "harness", "completeness": "partial", "losses": losses } }),
        None,
    )
}

/// Head and tail of an externalized output.
const PREVIEW_BYTES: usize = 16 * 1024;

pub(crate) fn preview(text: &str, budget: usize) -> String {
    let half = budget / 2;
    let mut head = half.min(text.len());
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len().saturating_sub(half).max(head);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}\n…\n{}", &text[..head], &text[tail..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(r: &Arc<Redactor>, chunks: &[&str]) -> Clean {
        let mut s = Stream::new(r.clone());
        let mut text: String = chunks.iter().map(|c| s.push(c)).collect();
        let tail = s.finish();
        text.push_str(&tail.text);
        Clean { text, ..tail }
    }

    #[test]
    fn a_secret_split_across_every_frame_boundary_never_leaks() {
        let secret = "SYNTH-MARKER-7f3a9c";
        let r = Redactor::new([secret.to_owned()]);
        let text = format!("before {secret} after sk-{} end", "A".repeat(24));
        for cut in 0..=text.len() {
            if !text.is_char_boundary(cut) {
                continue;
            }
            for cut2 in cut..=text.len() {
                if !text.is_char_boundary(cut2) {
                    continue;
                }
                let mut s = Stream::new(r.clone());
                let mut shown = Vec::new();
                for chunk in [&text[..cut], &text[cut..cut2], &text[cut2..]] {
                    shown.push(s.push(chunk));
                }
                let tail = s.finish();
                shown.push(tail.text.clone());
                // Nothing shown at any point, alone or joined, contains the secret or the key.
                let joined = shown.concat();
                assert_eq!(
                    joined, "before [REDACTED] after [REDACTED] end",
                    "cuts {cut},{cut2}"
                );
                for piece in &shown {
                    assert!(!piece.contains("MARKER"), "{piece:?}");
                    assert!(!piece.contains("AAAA"), "{piece:?}");
                }
                assert_eq!(tail.replaced, 2);
            }
        }
    }

    #[test]
    fn ordinary_text_passes_unchanged_and_an_unfinished_secret_tail_is_dropped() {
        let r = Redactor::new(["SYNTH-MARKER-7f3a9c".to_owned(), "abc".to_owned()]);
        let plain = "skip the ghost: sk-short, AKIAs and abc stay; résumé ✓";
        assert_eq!(stream(&r, &[plain]).text, plain);
        let cut = stream(&r, &["the key is SYNTH-MAR"]);
        assert_eq!(cut.text, "the key is ");
        assert!(cut.omitted);
    }

    #[test]
    fn a_runaway_key_token_is_redacted_without_waiting_for_its_end() {
        let r = Redactor::new([]);
        let mut s = Stream::new(r);
        let shown = s.push(&format!("x ghp_{}", "b".repeat(5000)));
        assert_eq!(shown, "x [REDACTED]");
        assert_eq!(s.push(&"b".repeat(100)), "");
        assert_eq!(s.push(" ok"), " ok");
    }

    #[test]
    fn final_text_replaces_the_streamed_text_even_when_shorter() {
        let r = Redactor::new([]);
        let policy = CapturePolicy::default();
        let start = Instant::now();
        let mut b = Block::new("i1".into(), r.clone(), start, &policy);
        b.delta("Hello wor", start, &policy);
        b.delta("ld, long draft", start, &policy);
        assert_eq!(b.flush().unwrap().text, "Hello world, long draft");
        let fact = b.complete("Hi", &r, start);
        assert_eq!(fact["payload_json"]["text"], "Hi");
        assert_eq!(fact["payload_json"]["stats"]["delta_count"], 2);
        // The trace stays off unless the policy allows it.
        assert!(fact["payload_json"].get("trace").is_none());
        let _: sei_types::event::EventContent = serde_json::from_value(fact).unwrap();
    }

    #[test]
    fn an_enabled_trace_keeps_gaps_and_lengths_only_within_its_bound() {
        let r = Redactor::new([]);
        let policy = CapturePolicy {
            trace: true,
            trace_points: 2,
            ..Default::default()
        };
        let start = Instant::now();
        let mut b = Block::new("i1".into(), r.clone(), start, &policy);
        for word in ["secretive ", "words ", "here"] {
            b.delta(word, start, &policy);
        }
        let fact = b.interrupt(&r, start);
        let trace = &fact["payload_json"]["trace"];
        assert_eq!(trace["points"], json!([[0, 10], [0, 6]]));
        assert_eq!(trace["truncated"], true);
        assert!(!trace.to_string().contains("words"));
        assert_eq!(fact["payload_json"]["capture"]["completeness"], "partial");
        let _: sei_types::event::EventContent = serde_json::from_value(fact).unwrap();
    }

    #[test]
    fn large_output_is_redacted_before_it_moves_to_a_blob_and_beyond_the_limit_is_a_loss() {
        let secret = "SYNTH-MARKER-7f3a9c";
        let r = Redactor::new([secret.to_owned()]);
        let policy = CapturePolicy {
            inline_bytes: 64,
            max_object_bytes: 40_000,
            ..Default::default()
        };
        let (inline, blob) = tool_output("small", &r, &policy);
        assert_eq!((inline["text"].as_str(), blob), (Some("small"), None));
        let big = format!("{secret}{}", "y".repeat(30_000));
        let (result, blob) = tool_output(&big, &r, &policy);
        let blob = blob.unwrap();
        assert!(blob.starts_with("[REDACTED]") && !blob.contains(secret));
        assert_eq!(result["byte_length"], blob.len());
        assert!(result["text"].as_str().unwrap().len() <= PREVIEW_BYTES + 8);
        let huge = "z".repeat(50_000);
        let (result, blob) = tool_output(&huge, &r, &policy);
        assert!(blob.is_none());
        assert_eq!(result["capture"]["completeness"], "partial");
        assert!(
            result["capture"]["losses"][0]["reason"]
                .as_str()
                .unwrap()
                .starts_with("spill_capped")
        );
    }
}
