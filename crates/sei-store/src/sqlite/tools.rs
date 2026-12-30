//! Servers of tools that agents share, and which of their tools the user approved.
use super::{
    Result, StoreError, StorePool, feed,
    project::{NOW, new_id},
    results,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{ConnectorId, PhysicalSessionId, ProjectId},
    store::{Approved, FeedCard, StoreResult, ToolServer, ToolStore},
};
use serde_json::json;
use std::collections::BTreeMap;

const NONE: StoreError = StoreError::CannotRun("there is no such server of tools");

fn read(name: String, kept: &str) -> Result<ToolServer> {
    Ok(ToolServer {
        name,
        ..serde_json::from_str(kept)?
    })
}

fn all(db: &Connection) -> Result<Vec<ToolServer>> {
    let sql =
        "SELECT auth_ref,filter_config_json FROM connectors WHERE kind='mcp' ORDER BY auth_ref";
    let mut query = db.prepare(sql)?;
    let rows = query.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
    rows.map(|row| {
        row.map_err(Into::into)
            .and_then(|(name, kept)| read(name, &kept))
    })
    .collect()
}

fn one(db: &Connection, name: &str) -> Result<Option<ToolServer>> {
    let sql = "SELECT filter_config_json FROM connectors WHERE kind='mcp' AND auth_ref=?";
    let kept: Option<String> = db.query_row(sql, [name], |r| r.get(0)).optional()?;
    kept.map(|kept| read(name.to_owned(), &kept)).transpose()
}

fn keep(tx: &Transaction<'_>, server: &ToolServer) -> Result<()> {
    let mut kept = json!(server);
    kept.as_object_mut()
        .ok_or(StoreError::Reconcile)?
        .remove("name");
    let done = tx.execute(
        "UPDATE connectors SET filter_config_json=?,status=? WHERE kind='mcp' AND auth_ref=?",
        (
            kept.to_string(),
            if server.held.is_empty() {
                "connected"
            } else {
                "error"
            },
            &server.name,
        ),
    )?;
    if done == 0 { Err(NONE) } else { Ok(()) }
}

fn add(tx: &Transaction<'_>, new: &ToolServer) -> Result<ToolServer> {
    for project in &new.projects {
        let known = "SELECT 1 FROM projects WHERE id=? AND deleted_at IS NULL";
        if !tx.prepare(known)?.exists([project.to_string()])? {
            return Err(StoreError::CannotRun("there is no such project"));
        }
    }
    let mut server = new.clone();
    let was = one(tx, &new.name)?;
    if was.is_none() {
        tx.execute(
            &format!("INSERT INTO connectors(id,kind,auth_ref,filter_config_json,created_at) VALUES(?,'mcp',?,'{{}}',{NOW})"),
            (new_id::<ConnectorId>("con_").to_string(), &new.name),
        )?;
    }
    let same = |was: &ToolServer| {
        (&was.command, &was.env, &was.credential) == (&new.command, &new.env, &new.credential)
    };
    if let Some(was) = was.filter(same) {
        (server.approved, server.declined) = (was.approved, was.declined);
        (server.held, server.held_since) = (was.held, was.held_since);
    }
    keep(tx, &server)?;
    Ok(server)
}

fn seen(tx: &Transaction<'_>, name: &str, live: BTreeMap<String, String>) -> Result<ToolServer> {
    let mut server = one(tx, name)?.ok_or(NONE)?;
    let known = |tool: &String, digest: &String| {
        (server.approved.get(tool)).is_some_and(|approved| approved.digest == *digest)
            || server.declined.get(tool) == Some(digest)
    };
    let held: BTreeMap<_, _> = (live.into_iter())
        .filter(|(tool, digest)| !known(tool, digest))
        .collect();
    // Before anything was approved there is nothing to warn of.
    let first = server.approved.is_empty() && server.declined.is_empty();
    if !first && held != server.held {
        server.held_since = match held.is_empty() {
            true => None,
            false => Some(tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?),
        };
        server.held = held;
        keep(tx, &server)?;
    }
    Ok(server)
}

fn uses(db: &Connection, turn: &str) -> Result<Option<ProjectId>> {
    let project: Option<String> = db
        .prepare_cached(&format!(
            "SELECT a.project_id FROM agents a JOIN physical_sessions s ON s.id=a.active_physical_session_id
             WHERE s.id=? AND s.status='delivering' AND a.kind='session' AND a.status='running' AND a.deleted_at IS NULL
               AND a.project_id IS NOT NULL AND NOT {}
               AND NOT EXISTS(SELECT 1 FROM work_items w WHERE w.bound_agent_id=a.id AND ({} OR {}))",
            results::HEARD,
            results::OUTSIDE,
            super::ways::IS
        ))?
        .query_row([turn], |r| r.get(0))
        .optional()?;
    let id = |id: String| id.parse().map_err(|_| StoreError::Reconcile);
    project.map(id).transpose()
}

/// A tool that says something else than what the user approved, or that is new.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut cards = Vec::new();
    for server in all(db)? {
        let Some(created_at) = server.held_since else {
            continue;
        };
        let changed: Vec<_> = (server.held.keys())
            .filter(|tool| server.approved.contains_key(*tool))
            .collect();
        let new: Vec<_> = (server.held.keys())
            .filter(|tool| !server.approved.contains_key(*tool))
            .collect();
        let what = match changed.is_empty() {
            true => "has new tools",
            false => "changed tools that you approved",
        };
        cards.push(FeedCard {
            card_id: format!("tools:{}", server.name),
            kind: "tools".into(),
            version: String::new(),
            // Work that uses a changed one is held up. What is new nobody misses yet.
            needs_you: !changed.is_empty(),
            title: format!("The tool server {} {what}", server.name),
            project_id: None,
            work_item_id: None,
            session_id: None,
            lead: None,
            options: vec![feed::option("decline", "Go on without them", None)],
            details: json!({ "server": server.name, "changed": changed, "new": new,
                "look": format!("sei mcp pins {}", server.name) }),
            blocks: 0,
            created_at,
        });
    }
    Ok(cards)
}

impl ToolStore for StorePool {
    async fn add_tools(&self, new: &ToolServer) -> StoreResult<ToolServer> {
        let new = new.clone();
        self.queued(move |tx| add(tx, &new)).await
    }

    async fn remove_tools(&self, name: &str) -> StoreResult<()> {
        let name = name.to_owned();
        self.queued(move |tx| {
            let gone = tx.execute(
                "DELETE FROM connectors WHERE kind='mcp' AND auth_ref=?",
                [name],
            )?;
            if gone == 0 { Err(NONE) } else { Ok(()) }
        })
        .await
    }

    async fn tool_servers(&self) -> StoreResult<Vec<ToolServer>> {
        self.reading(all).await
    }

    async fn approve_tools(
        &self,
        name: &str,
        approved: BTreeMap<String, Approved>,
        declined: BTreeMap<String, String>,
    ) -> StoreResult<()> {
        let name = name.to_owned();
        self.queued(move |tx| {
            let server = one(tx, &name)?.ok_or(NONE)?;
            let server = ToolServer {
                approved,
                declined,
                held: BTreeMap::new(),
                held_since: None,
                ..server
            };
            keep(tx, &server)
        })
        .await
    }

    async fn decline_tools(&self, card: &str, seen: &str) -> StoreResult<()> {
        let (card, seen) = (card.to_owned(), seen.to_owned());
        self.queued(move |tx| {
            feed::unchanged(tx, &card, &seen)?;
            let name = card.strip_prefix("tools:").ok_or(NONE)?;
            let mut server = one(tx, name)?.ok_or(NONE)?;
            server
                .approved
                .retain(|tool, _| !server.held.contains_key(tool));
            server.declined.append(&mut server.held);
            server.held_since = None;
            keep(tx, &server)
        })
        .await
    }

    async fn tools_seen(
        &self,
        name: &str,
        live: BTreeMap<String, String>,
    ) -> StoreResult<ToolServer> {
        let name = name.to_owned();
        self.queued(move |tx| seen(tx, &name, live)).await
    }

    async fn uses_tools(&self, turn: PhysicalSessionId) -> StoreResult<Option<ProjectId>> {
        self.reading(move |db| uses(db, &turn.to_string())).await
    }
}
