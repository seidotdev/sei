//! Portable conversation values.
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// A protocol discriminator whose boolean value cannot disagree with the variant.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Flag<const B: bool>;

impl<const B: bool> Serialize for Flag<B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(B)
    }
}
impl<'de, const B: bool> Deserialize<'de> for Flag<B> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        if bool::deserialize(input)? == B {
            Ok(Self)
        } else {
            Err(de::Error::custom("invalid boolean discriminator"))
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Producer {
    pub provider: Option<String>,
    pub api: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        blob_sha256: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<i64>,
    },
    Document {
        blob_sha256: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<i64>,
    },
    Audio {
        blob_sha256: String,
        mime_type: String,
    },
    ToolReference {
        tool_name: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Message {
    pub text: String,
    pub content_blocks: Vec<ContentBlock>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ToolArguments {
    Structured {
        input: serde_json::Map<String, serde_json::Value>,
        input_is_raw_string: Flag<false>,
    },
    Raw {
        input: String,
        input_is_raw_string: Flag<true>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolCall {
    pub tool_call_id: NonBlank,
    pub tool_name: String,
    pub producer: Producer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(flatten)]
    pub arguments: ToolArguments,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolResult {
    pub tool_call_id: NonBlank,
    pub is_error: bool,
    pub content_blocks: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Readable,
    Redacted,
    Encrypted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Provenance {
    pub record_index: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Sourced<T> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
    #[serde(flatten)]
    pub content: T,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Dialogue {
    User(Message),
    Assistant {
        #[serde(flatten)]
        message: Message,
        producer: Producer,
    },
    System(Message),
    Tool(Message),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Signature {
    pub provider: String,
    pub api: String,
    pub model: String,
    pub opaque: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct NonBlank(String);

impl TryFrom<String> for NonBlank {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.trim().is_empty() {
            return Err("empty identity");
        }
        Ok(Self(value))
    }
}

impl NonBlank {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "ThinkingFields")]
pub struct Thinking(ThinkingFields);

impl Thinking {
    pub fn fields(&self) -> &ThinkingFields {
        &self.0
    }
}

impl TryFrom<ThinkingFields> for Thinking {
    type Error = &'static str;
    fn try_from(value: ThinkingFields) -> Result<Self, Self::Error> {
        if !matches!(value.visibility, Visibility::Readable) && value.text.is_some() {
            return Err("hidden thinking cannot contain readable text");
        }
        Ok(Self(value))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ThinkingFields {
    pub visibility: Visibility,
    pub producer: Producer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_signature: Option<Signature>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Compaction {
    pub summary_text: String,
    pub boundary_stream_seq: u64,
    pub source_subtype: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Context {
    pub source: String,
    pub privileged: bool,
    pub content_blocks: Vec<ContentBlock>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Opaque {
    pub raw_kind: String,
    pub raw_protocol: String,
    pub vendor_ext: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    Message(Dialogue),
    ToolCall(ToolCall),
    ToolResult(ToolResult),
    Thinking(Thinking),
    Compaction(Compaction),
    Context(Context),
    Opaque(Opaque),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Event {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
    pub data: Content,
}

/// Assign IDs in a fresh destination session. Validate the complete batch before changing any ID.
pub fn remap_tool_pairs(events: &mut [Event]) -> Result<(), &'static str> {
    use std::collections::HashMap;
    let mut pairs = HashMap::new();
    for (index, event) in events.iter().enumerate() {
        let (id, call) = match &event.data {
            Content::ToolCall(c) => (&c.tool_call_id, true),
            Content::ToolResult(r) => (&r.tool_call_id, false),
            _ => continue,
        };
        let provenance = event.provenance.as_ref().ok_or("missing_source")?;
        let session = provenance
            .source_session
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or("missing_source")?;
        let key = (provenance.harness.as_deref(), session, id.as_str());
        let (request, result) = pairs.entry(key).or_insert((None, None));
        if (if call { request } else { result })
            .replace(index)
            .is_some()
        {
            return Err("duplicate_tool_record");
        }
    }
    let positions: Vec<_> = pairs
        .into_values()
        .map(|(a, b)| a.zip(b).ok_or("unpaired_tool_record"))
        .collect::<Result<_, _>>()?;
    for (call, result) in positions {
        let new_id = NonBlank(format!("call_{}", call + 1));
        if let Content::ToolCall(c) = &mut events[call].data {
            c.tool_call_id = new_id.clone();
        }
        if let Content::ToolResult(r) = &mut events[result].data {
            r.tool_call_id = new_id;
        }
    }
    Ok(())
}
