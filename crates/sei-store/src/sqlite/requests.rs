//! Requests to services outside that plugins have sent. Which ones is what the user allowed, and
//! each is in the ledger of all that leaves before it is sent.
use super::{
    Result, StoreError, StorePool, effects, feed,
    project::{NOW, new_id},
    schedule, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_plugin::{
    request::{Became, Request, State},
    schema,
};
use sei_types::{
    id::{DeviceId, PluginId, ProjectId, RequestId},
    store::{
        EffectFact, EffectView, FeedCard, PluginRequest, RequestBy, RequestDraft, RequestLeft,
        RequestPayload, RequestStore, StoreResult,
    },
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub(super) const ACTION: &str = "request";
/// A grant `q` of what the plugin `p` still says in the same words.
const HOLDS: &str = "q.ended_at IS NULL AND p.removed_at IS NULL \
    AND p.manifest_json->('$.requests.'||json_quote(q.request))=q.said_json";

/// The user still allows the action `e`, and what wanted it still waits for it.
pub(super) fn allowed() -> String {
    format!(
        "(e.action='{ACTION}' AND EXISTS(SELECT 1 FROM plugin_requests q JOIN plugins p ON p.id=q.plugin_id
           WHERE q.id=e.grant_ref AND {HOLDS})
         AND (e.payload_json->>'$.flow' IS NULL OR EXISTS(SELECT 1 FROM plugin_flows f WHERE f.id=e.payload_json->>'$.flow'
           AND f.phase='waiting' AND f.wait_json->>'$.request'=e.operation_id)))"
    )
}

fn parse<T: std::str::FromStr>(text: String) -> Result<T> {
    text.parse().map_err(|_| StoreError::Reconcile)
}

pub(super) fn some(db: &Connection, also: &str, of: &str) -> Result<Vec<PluginRequest>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT q.id,q.plugin_id,p.package,q.request,q.credential,q.said_json,q.only_json,q.created_at,
                p.removed_at IS NULL,{HOLDS}
         FROM plugin_requests q JOIN plugins p ON p.id=q.plugin_id WHERE q.ended_at IS NULL AND {also}=? ORDER BY q.id"
    ))?;
    let mut rows = query.query([of])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        all.push(PluginRequest {
            id: parse(row.get(0)?)?,
            plugin: parse(row.get(1)?)?,
            package: row.get(2)?,
            request: row.get(3)?,
            credential: row.get(4)?,
            said: serde_json::from_str(&row.get::<_, String>(5)?)?,
            only: serde_json::from_str(&row.get::<_, String>(6)?)?,
            created_at: row.get(7)?,
            broken: match (row.get(8)?, row.get::<_, Option<bool>>(9)?) {
                (_, Some(true)) => None,
                (true, _) => Some("the plugin no longer has this as you allowed it".into()),
                (false, _) => Some("the plugin was removed".into()),
            },
        });
    }
    Ok(all)
}

fn allow(
    tx: &Transaction<'_>,
    plugin: PluginId,
    request: &str,
    credential: &str,
    only: &BTreeMap<String, String>,
    device: Option<DeviceId>,
) -> Result<PluginRequest> {
    let said: Option<Option<String>> = tx
        .query_row(
            "SELECT manifest_json->('$.requests.'||json_quote(?)) FROM plugins WHERE id=? AND removed_at IS NULL",
            (request, plugin.to_string()),
            |r| r.get(0),
        )
        .optional()?;
    let said = said
        .ok_or(StoreError::CannotRun("there is no such plugin"))?
        .ok_or(StoreError::CannotRun("that plugin has no such request"))?;
    let takes = serde_json::from_str::<Request>(&said)?.input;
    let takes = |path: &str| {
        let name = path.split('.').next().unwrap_or_default();
        takes["properties"].get(name).is_some()
    };
    if !only.keys().all(|path| takes(path)) {
        return Err(StoreError::CannotRun(
            "that request does not take what you want to limit",
        ));
    }
    tx.execute(
        &format!("UPDATE plugin_requests SET ended_at={NOW} WHERE plugin_id=? AND request=? AND ended_at IS NULL"),
        (plugin.to_string(), request),
    )?;
    let id: RequestId = new_id("prq_");
    tx.execute(
        &format!("INSERT INTO plugin_requests(id,plugin_id,request,credential,said_json,only_json,granted_by_device,created_at) VALUES(?,?,?,?,?,?,?,{NOW})"),
        (
            id.to_string(),
            plugin.to_string(),
            request,
            credential,
            said,
            serde_json::to_string(only)?,
            device.map(|id| id.to_string()),
        ),
    )?;
    (some(tx, "q.id", &id.to_string())?.pop()).ok_or(StoreError::Reconcile)
}

/// Refuse more of a kind while nobody knows whether one arrived: it could do the same again.
pub(super) fn all_known(tx: &Transaction<'_>, kind: &str) -> Result<()> {
    let unknown: Option<String> = tx
        .query_row(
            "SELECT operation_id FROM effect_receipts WHERE channel_key=? AND action=? AND state='unknown' LIMIT 1",
            (kind, ACTION),
            |r| r.get(0),
        )
        .optional()?;
    match unknown {
        None => Ok(()),
        Some(unknown) => Err(StoreError::Refused(format!(
            "it is not known yet whether {unknown} arrived, so nothing more of this kind is sent; \
             the user can say it with `sei outbound settle`"
        ))),
    }
}

/// Write down that this is about to be sent, if it may be. Nothing is written if it may not.
pub(super) fn intend(tx: &Transaction<'_>, new: &RequestDraft) -> Result<()> {
    let name = &new.send.name;
    let grant = (some(tx, "q.plugin_id", &new.plugin.to_string())?.into_iter())
        .find(|grant| grant.request == *name)
        .ok_or(StoreError::CannotRun(
            "the user did not allow this request; they can with `sei plugin allow`",
        ))?;
    if grant.broken.is_some() {
        return Err(StoreError::CannotRun(
            "the user allowed this request as it was in another version of the plugin; they can \
             look at it and allow it again with `sei plugin allow`",
        ));
    }
    let request: Request = serde_json::from_value(grant.said)?;
    let input = &new.send.input;
    let refused = |why: sei_plugin::Invalid| StoreError::Refused(why.0);
    schema::fits(&request.input, input).map_err(refused)?;
    if !schedule::wanted(&[], &grant.only, ("", input)) {
        return Err(StoreError::Refused(format!(
            "the user allowed this only for {}",
            json!(grant.only)
        )));
    }
    let filled = request.fill(input, &new.operation).map_err(refused)?;
    let kind = format!("{}/{}/{name}", new.project, grant.package);
    all_known(tx, &kind)?;
    let (session, flow) = match &new.by {
        RequestBy::Call(session) => (session.map(|id| id.to_string()), None),
        RequestBy::Flow(id) => (None, Some(*id)),
    };
    let run: Option<(String, String)> = tx
        .query_row(
            "SELECT task_id,id FROM runs WHERE agent_id=? AND outcome IS NULL",
            [&session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let destination = format!("{} {}", filled.method.name(), filled.url);
    let payload = json!(RequestPayload {
        project: new.project,
        package: grant.package,
        request: name.clone(),
        credential: grant.credential,
        filled,
        flow,
    });
    let digest = effects::digest(ACTION, &destination, &payload)?;
    let prior: Option<String> = tx
        .query_row(
            "SELECT request_sha256 FROM effect_receipts WHERE operation_id=?",
            [&new.operation],
            |r| r.get(0),
        )
        .optional()?;
    match prior {
        Some(prior) if prior == digest => return Ok(()),
        Some(_) => return Err(StoreError::KeyConflict),
        None => {}
    }
    tx.execute(
        &format!("INSERT INTO effect_receipts(id,operation_id,work_item_id,run_id,agent_id,action,channel_key,destination,request_sha256,payload_json,grant_ref,created_at,updated_at)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,{NOW},{NOW})"),
        (
            format!("eff_{}", ulid::Ulid::generate()),
            &new.operation,
            run.as_ref().map(|(task, _)| task),
            run.as_ref().map(|(_, run)| run),
            session,
            ACTION,
            kind,
            destination,
            digest,
            payload.to_string(),
            grant.id.to_string(),
        ),
    )?;
    Ok(())
}

/// What became of one, once it is settled.
pub(super) fn became(db: &Connection, operation: &str) -> Result<Option<Became>> {
    type Of = (String, Option<String>, Option<String>);
    let (state, why, receipt): Of = db.query_row(
        "SELECT state,last_error,receipt_json FROM effect_receipts WHERE operation_id=?",
        [operation],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let state = match state.as_str() {
        "sent" => State::Done,
        "failed" => State::Failed,
        "withdrawn" | "dropped" => State::Refused,
        "unknown" => State::Unknown,
        _ => return Ok(None),
    };
    let answer: Option<Map<String, Value>> =
        receipt.as_deref().map(serde_json::from_str).transpose()?;
    Ok(Some(Became {
        operation: operation.to_owned(),
        state,
        why,
        answer: answer.unwrap_or_default(),
    }))
}

fn left(db: &Connection, operation: &str) -> Result<RequestLeft> {
    let found = db.query_row(
        &format!(
            "SELECT state,payload_json,destination,{} FROM effect_receipts e WHERE operation_id=? AND action='{ACTION}'",
            allowed_to_look()
        ),
        [operation],
        |r| {
            Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?))
        },
    );
    let (state, payload, destination, may_look) = found.optional()?.ok_or(StoreError::Conflict)?;
    Ok(RequestLeft {
        operation: operation.to_owned(),
        state,
        // What was purged can still be told apart, but not looked for.
        payload: serde_json::from_str(&payload).ok(),
        destination,
        may_look,
    })
}

/// Whether Sei may ask by itself what became of `e`: the user took nothing back since.
fn allowed_to_look() -> &'static str {
    "EXISTS(SELECT 1 FROM plugin_requests q JOIN plugins p ON p.id=q.plugin_id
       WHERE q.id=e.grant_ref AND q.ended_at IS NULL AND p.removed_at IS NULL)"
}

/// Those that nobody knows the end of, for the user.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT operation_id,destination,last_error,channel_key,agent_id,work_item_id,updated_at
         FROM effect_receipts WHERE action='{ACTION}' AND state='unknown' ORDER BY rowid LIMIT 100"
    ))?;
    let mut rows = query.query([])?;
    let mut all = Vec::new();
    while let Some(r) = rows.next()? {
        let (to, why, kind): (String, Option<String>, String) = (r.get(1)?, r.get(2)?, r.get(3)?);
        let (project, name) = kind.split_once('/').ok_or(StoreError::Reconcile)?;
        all.push(FeedCard {
            card_id: r.get(0)?,
            kind: ACTION.into(),
            version: String::new(),
            needs_you: true,
            title: format!("Nobody knows whether this arrived: {name}"),
            project_id: Some(project.to_owned()),
            work_item_id: r.get(5)?,
            session_id: (r.get::<_, Option<String>>(4)?).and_then(|id| session::named(&id)),
            lead: None,
            options: vec![
                feed::option("arrived", "It arrived", None),
                feed::option("not_arrived", "It did not", None),
            ],
            details: json!({ "destination": to, "reason": why }),
            blocks: 0,
            created_at: r.get(6)?,
        });
    }
    Ok(all)
}

impl RequestStore for StorePool {
    async fn allow_request(
        &self,
        plugin: PluginId,
        request: &str,
        credential: &str,
        only: &BTreeMap<String, String>,
    ) -> StoreResult<PluginRequest> {
        let (request, credential) = (request.to_owned(), credential.to_owned());
        let only = only.clone();
        let device = self.writer.acting.map(|acting| acting.device);
        self.queued(move |tx| allow(tx, plugin, &request, &credential, &only, device))
            .await
    }

    async fn end_request(&self, id: RequestId) -> StoreResult<()> {
        self.queued(move |tx| {
            let ended = tx.execute(
                &format!(
                    "UPDATE plugin_requests SET ended_at={NOW} WHERE id=? AND ended_at IS NULL"
                ),
                [id.to_string()],
            )?;
            match ended {
                0 => Err(StoreError::CannotRun("there is no such permission")),
                _ => Ok(()),
            }
        })
        .await
    }

    async fn plugin_requests(&self, project: ProjectId) -> StoreResult<Vec<PluginRequest>> {
        self.reading(move |db| some(db, "p.project_id", &project.to_string()))
            .await
    }

    async fn intend_request(&self, new: &RequestDraft) -> StoreResult<()> {
        let new = new.clone();
        self.queued(move |tx| intend(tx, &new)).await
    }

    async fn request_left(&self, operation: &str) -> StoreResult<RequestLeft> {
        let operation = operation.to_owned();
        self.reading(move |db| left(db, &operation)).await
    }

    async fn unsent_requests(&self) -> StoreResult<Vec<String>> {
        self.reading(|db| {
            if super::estop::refuse_new(db, None).is_err() {
                return Ok(Vec::new());
            }
            let mut query = db.prepare_cached(&format!(
                "SELECT operation_id FROM effect_receipts WHERE action='{ACTION}' AND state='pending' ORDER BY rowid"
            ))?;
            Ok(query
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn settle_request(
        &self,
        operation: &str,
        fact: EffectFact,
        answer: Option<Map<String, Value>>,
    ) -> StoreResult<Became> {
        let operation = operation.to_owned();
        self.queued(move |tx| {
            effects::settle(tx, &operation, &fact)?;
            if let Some(answer) = answer {
                tx.execute(
                    "UPDATE effect_receipts SET receipt_json=? WHERE operation_id=? AND receipt_json IS NULL",
                    (json!(answer).to_string(), &operation),
                )?;
            }
            became(tx, &operation)?.ok_or(StoreError::Reconcile)
        })
        .await
    }

    async fn became(&self, operation: &str) -> StoreResult<Option<Became>> {
        let operation = operation.to_owned();
        self.reading(move |db| became(db, &operation)).await
    }

    async fn sent_requests(&self, project: ProjectId, most: u32) -> StoreResult<Vec<EffectView>> {
        self.reading(move |db| {
            let mut query = db.prepare(&format!(
                "SELECT {} FROM effect_receipts WHERE action='{ACTION}' AND channel_key GLOB ?||'/*' ORDER BY rowid DESC LIMIT ?",
                effects::OF
            ))?;
            Ok(query
                .query_map((project.to_string(), most), effects::view)?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }
}
