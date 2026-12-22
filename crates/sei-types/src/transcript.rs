//! Translate retained, authorized transcript data. Imported records never issue host commands.
use crate::event::{EventContent as Host, LossManifest};
pub use transcript_ir::*;

/// Archive preserves authorized evidence. Handoff only admits safe conversation history.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Archive,
    Handoff,
}

fn dropped(category: &str) -> LossManifest {
    let mut loss = LossManifest::default();
    loss.dropped.insert(category.to_owned(), 1);
    loss
}

/// The caller must filter retention-sensitive fields before import.
pub fn import(event: Event) -> Result<Host, LossManifest> {
    let provenance = event.provenance;
    macro_rules! sourced {
        ($content:expr) => {
            Sourced {
                provenance,
                content: $content,
            }
        };
    }
    Ok(match event.data {
        Content::Message(Dialogue::User(m)) => Host::User(sourced!(m)),
        Content::Message(Dialogue::Assistant { message, producer }) => Host::Assistant {
            message: sourced!(message),
            producer,
            capture: None,
            stats: None,
            trace: None,
        },
        Content::Message(Dialogue::System(m)) => Host::System {
            message: sourced!(m),
            privileged: Default::default(),
        },
        Content::Message(Dialogue::Tool(_)) => return Err(dropped("unpaired_tool_message")),
        Content::ToolCall(c) => Host::ToolCall(sourced!(c)),
        Content::ToolResult(r) => Host::ToolResult {
            result: sourced!(r),
            capture: None,
            byte_length: None,
        },
        Content::Thinking(t) => Host::Thinking(sourced!(t)),
        Content::Compaction(c) => Host::Compaction(sourced!(c)),
        Content::Context(c) => Host::Context {
            context: sourced!(c),
            state_key: None,
        },
        Content::Opaque(o) => {
            let serde_json::Value::Object(fields) =
                serde_json::to_value(sourced!(o)).map_err(|_| dropped("unmapped_extension"))?
            else {
                return Err(dropped("unmapped_extension"));
            };
            Host::ProviderUnhandled(fields)
        }
    })
}

pub fn project(host: &Host, target: Target) -> Result<Event, LossManifest> {
    let (provenance, data) = match host {
        Host::User(m) => (
            &m.provenance,
            Content::Message(Dialogue::User(m.content.clone())),
        ),
        Host::Assistant {
            message, producer, ..
        } => (
            &message.provenance,
            Content::Message(Dialogue::Assistant {
                message: message.content.clone(),
                producer: producer.clone(),
            }),
        ),
        Host::System { .. } if target == Target::Handoff => return Err(dropped("privileged")),
        Host::System { message, .. } => (
            &message.provenance,
            Content::Message(Dialogue::System(message.content.clone())),
        ),
        Host::Thinking(_) if target == Target::Handoff => return Err(dropped("thinking")),
        Host::Thinking(t) => (&t.provenance, Content::Thinking(t.content.clone())),
        Host::Context { context: c, .. } if target == Target::Handoff && c.content.privileged => {
            return Err(dropped("privileged"));
        }
        Host::Context { context: c, .. } => (&c.provenance, Content::Context(c.content.clone())),
        Host::Compaction(c) => (&c.provenance, Content::Compaction(c.content.clone())),
        Host::ToolCall(_) | Host::ToolResult { .. } if target == Target::Handoff => {
            return Err(dropped("tool_history"));
        }
        Host::ToolCall(c) => (&c.provenance, Content::ToolCall(c.content.clone())),
        Host::ToolResult { result: r, .. } => {
            (&r.provenance, Content::ToolResult(r.content.clone()))
        }
        Host::ProviderUnhandled(_) if target == Target::Handoff => return Err(dropped("opaque")),
        Host::ProviderUnhandled(fields) => {
            let value = serde_json::Value::Object(fields.clone());
            let opaque: Sourced<transcript_ir::Opaque> =
                serde_json::from_value(value.clone()).map_err(|_| dropped("unmapped_extension"))?;
            if serde_json::to_value(&opaque).ok().as_ref() != Some(&value) {
                return Err(dropped("unmapped_extension"));
            }
            return Ok(Event {
                provenance: opaque.provenance,
                data: Content::Opaque(opaque.content),
            });
        }
        _ => return Err(dropped("host_event")),
    };
    Ok(Event {
        provenance: provenance.clone(),
        data,
    })
}

/// Decode an external record before import. Unknown fields cannot disappear silently.
pub fn decode(value: serde_json::Value) -> Result<Host, LossManifest> {
    let event: Event =
        serde_json::from_value(value.clone()).map_err(|_| dropped("invalid_transcript"))?;
    let known = serde_json::to_value(&event).map_err(|_| dropped("invalid_transcript"))?;
    if !contains_fields(&known, &value) {
        return Err(dropped("unmapped_field"));
    }
    import(event)
}

fn contains_fields(encoded: &serde_json::Value, source: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (encoded, source) {
        (Value::Object(a), Value::Object(b)) => b
            .iter()
            .all(|(k, v)| a.get(k).is_some_and(|known| contains_fields(known, v))),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| contains_fields(a, b))
        }
        (a, b) => a == b,
    }
}

/// Native writers may replay a signature only after their own protocol verifier accepts it.
pub fn native_signature<'a>(
    host: &'a Host,
    target_harness: &str,
    target: &Producer,
    verify: impl FnOnce(&Signature) -> bool,
) -> Result<&'a Signature, LossManifest> {
    let Host::Thinking(t) = host else {
        return Err(dropped("not_thinking"));
    };
    let fields = t.content.fields();
    let signature = fields
        .replay_signature
        .as_ref()
        .ok_or_else(|| dropped("missing_signature"))?;
    let source = &fields.producer;
    let scope_matches = !target_harness.trim().is_empty()
        && t.provenance.as_ref().and_then(|p| p.harness.as_deref()) == Some(target_harness)
        && [
            (&source.provider, &signature.provider, &target.provider),
            (&source.api, &signature.api, &target.api),
            (&source.model, &signature.model, &target.model),
        ]
        .into_iter()
        .all(|(origin, declared, to)| {
            !declared.trim().is_empty()
                && origin.as_ref() == Some(declared)
                && to.as_ref() == Some(declared)
        });
    if scope_matches && verify(signature) {
        Ok(signature)
    } else {
        Err(dropped("signature_scope"))
    }
}
