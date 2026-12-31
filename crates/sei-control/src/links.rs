//! What the agent of one Session says to that of another, which a person linked to it.
use crate::daemon::error;
use sei_store::{LinkStore, sqlite::StorePool};
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{AgentId, PhysicalSessionId, SessionId},
};
use sei_worker::stream::Redactor;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Without a Session it lists those that are linked.
pub async fn message(
    store: &StorePool,
    (session, turn): (AgentId, PhysicalSessionId),
    clean: &Option<Arc<Redactor>>,
    asked: &Value,
) -> Result<Value, SeiError> {
    let invalid = |message: &str| error(ErrorCode::InvalidParams, message);
    if asked["session"].is_null() && asked["text"].is_null() {
        let linked = store.linked_sessions(session).await?;
        return Ok(json!({ "linked": linked,
            "note": "Only one that `listens` takes a message. The user links them with \
                     `sei session link`." }));
    }
    let to = asked["session"].as_str().and_then(|id| id.parse().ok());
    let to: SessionId = to.ok_or_else(|| invalid("name the Session by its ID"))?;
    let to = to.agent();
    let clean = clean.as_ref().ok_or_else(|| invalid("no such tool"))?;
    let text = clean.all(asked["text"].as_str().unwrap_or_default()).text;
    let key = data_encoding::HEXLOWER.encode(&Sha256::digest(format!("{to}\n{text}")));
    let answers = store.message_session(turn, &key, to, &text).await?;
    Ok(
        json!({ "sent_to": SessionId::from(to), "answer": match answers {
        true => "may come as a later message to you",
        false => "will not come to this Session; the user can read it in the other one",
    } }),
    )
}
