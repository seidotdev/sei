//! What became of a command, by the ID that its caller gave it. This is for commands that keep no
//! receipt of their own with what they change.
use super::{StoreError, StorePool};
use rusqlite::OptionalExtension;
use sei_types::{
    sanitize::canonical_content_sha256,
    store::{Begun, CommandStore, StoreResult},
};
use serde_json::{Value, json};

/// Holds an answer as it was given, unlike the receipts that only name what was made. It may say
/// anything, so it goes when something that it names is purged.
pub(super) const TOLD: &str = "told";

const KEY: &str = "kind='rpc' AND caller_key=? AND idempotency_key=?";

impl CommandStore for StorePool {
    async fn begin(
        &self,
        by: &str,
        key: &str,
        method: &str,
        params: &Value,
        run: &str,
    ) -> StoreResult<Begun> {
        let digest = canonical_content_sha256(params).map_err(StoreError::from)?;
        let (by, key, method) = (by.to_owned(), key.to_owned(), method.to_owned());
        let run = run.to_owned();
        self.queued(move |tx| {
            let prior: Option<(String, String, String, Option<String>)> = tx
                .query_row(
                    &format!(
                        "SELECT method,payload_sha256,state,response_json FROM rpc_idempotency_receipts
                         WHERE {KEY} AND julianday(expires_at)>julianday('now')"
                    ),
                    (&by, &key),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((stored, hash, state, told)) = prior else {
                tx.execute(
                    "INSERT OR REPLACE INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
                     VALUES('rpc',?,?,?,?,'pending',json_quote(?),strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'))",
                    (&by, &key, &method, &digest, &run),
                )?;
                return Ok(Begun::New);
            };
            if stored != method || hash != digest {
                return Err(StoreError::KeyConflict);
            }
            let told: Option<Value> = told.map(|told| serde_json::from_str(&told)).transpose()?;
            Ok(match state.as_str() {
                "completed" => Begun::Done(told.and_then(|mut told| {
                    told.as_object_mut().and_then(|told| told.remove(TOLD))
                })),
                _ if told.is_some_and(|by| by == *run) => Begun::Going,
                _ => Begun::Lost,
            })
        })
        .await
    }

    async fn ended(&self, by: &str, key: &str, told: Option<Option<&Value>>) -> StoreResult<()> {
        let (by, key) = (by.to_owned(), key.to_owned());
        let told = told.map(|told| told.map(|told| json!({ TOLD: told }).to_string()));
        self.queued(move |tx| {
            match told {
                Some(told) => tx.execute(
                    &format!(
                        "UPDATE rpc_idempotency_receipts SET state='completed',response_json=?
                         WHERE state='pending' AND {KEY}"
                    ),
                    (told, by, key),
                )?,
                None => tx.execute(
                    &format!(
                        "DELETE FROM rpc_idempotency_receipts WHERE state='pending' AND {KEY}"
                    ),
                    (by, key),
                )?,
            };
            Ok(())
        })
        .await
    }
}
