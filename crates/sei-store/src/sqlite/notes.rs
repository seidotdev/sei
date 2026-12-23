//! What plugins keep for themselves from one call to the next, such as how far they read a list.
use super::{Result, StoreError, StorePool, project::NOW};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::{PluginId, ProjectId},
    store::{Kept, NoteStore, StoreResult},
};
use serde_json::Value;

const VALUE: usize = 64 << 10;
const NOTES: i64 = 1000;
const ALL: i64 = 4 << 20;

fn write(
    tx: &Transaction<'_>,
    (plugin, format, key): (&str, u32, &str),
    value: Option<&Value>,
    revision: i64,
) -> Result<i64> {
    let refused = |why: String| Err(StoreError::Refused(why));
    if !(1..=200).contains(&key.chars().count()) || key.chars().any(char::is_control) {
        return refused("a key has 1 to 200 characters".into());
    }
    let here = "SELECT 1 FROM plugins WHERE id=? AND removed_at IS NULL";
    if !tx.prepare_cached(here)?.exists([plugin])? {
        return Err(StoreError::CannotRun("there is no such plugin"));
    }
    let at = "plugin_id=?1 AND format=?2 AND key=?3";
    let now: Option<i64> = tx
        .query_row(
            &format!("SELECT revision FROM plugin_notes WHERE {at}"),
            (plugin, format, key),
            |r| r.get(0),
        )
        .optional()?;
    let now = now.unwrap_or(0);
    if now != revision {
        return refused(format!(
            "{key} has revision {now} now and not {revision}, so read it again"
        ));
    }
    let Some(value) = value else {
        let gone = format!("DELETE FROM plugin_notes WHERE {at}");
        tx.execute(&gone, (plugin, format, key))?;
        return Ok(0);
    };
    let text = value.to_string();
    let (others, bytes): (i64, i64) = tx.query_row(
        "SELECT count(*),coalesce(sum(length(CAST(value_json AS BLOB))),0) FROM plugin_notes
         WHERE plugin_id=?1 AND NOT (format=?2 AND key=?3)",
        (plugin, format, key),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if text.len() > VALUE || others >= NOTES || bytes + text.len() as i64 > ALL {
        return refused(
            "it can keep 1000 things, each up to 64 KB, and 4 MB in all; delete some".into(),
        );
    }
    let next: i64 = tx.query_row(
        "UPDATE plugins SET noted=noted+1 WHERE id=? RETURNING noted",
        [plugin],
        |r| r.get(0),
    )?;
    tx.execute(
        &format!(
            "INSERT INTO plugin_notes(plugin_id,format,key,revision,value_json,updated_at) VALUES(?,?,?,?,?,{NOW})
             ON CONFLICT DO UPDATE SET revision=excluded.revision,value_json=excluded.value_json,updated_at=excluded.updated_at"
        ),
        (plugin, format, key, next, text),
    )?;
    Ok(next)
}

/// Give what one that was removed kept to one that is there.
fn restore(tx: &Transaction<'_>, to: &str, from: &str) -> Result<()> {
    let format: Option<Option<u32>> = tx
        .query_row(
            "SELECT n.manifest_json->>'$.keeps.version' FROM plugins n JOIN plugins o ON o.id=?2
             WHERE n.id=?1 AND n.removed_at IS NULL AND o.removed_at IS NOT NULL AND n.project_id=o.project_id
               AND n.package=o.package AND n.source=o.source AND n.publisher=o.publisher",
            (to, from),
            |r| r.get(0),
        )
        .optional()?;
    let format = format.ok_or(StoreError::CannotRun(
        "only a plugin that is installed can get it, from one that was removed from the same project, \
         with the same name, source and signature",
    ))?;
    let has = "SELECT 1 FROM plugin_notes WHERE plugin_id=? AND format=?";
    if tx.prepare(has)?.exists((to, format))? {
        return Err(StoreError::CannotRun(
            "it keeps something already, and nothing says how to join the two; clear that first",
        ));
    }
    let moved = tx.execute(
        "UPDATE plugin_notes SET plugin_id=?1 WHERE plugin_id=?2 AND format=?3",
        (to, from, format),
    )?;
    if moved == 0 {
        return Err(StoreError::CannotRun(
            "nothing is there in the form that this version reads",
        ));
    }
    tx.execute(
        "UPDATE plugins SET noted=max(noted,(SELECT noted FROM plugins WHERE id=?2)) WHERE id=?1",
        (to, from),
    )?;
    Ok(())
}

impl NoteStore for StorePool {
    async fn plugin_note(
        &self,
        plugin: PluginId,
        format: u32,
        key: &str,
    ) -> StoreResult<(Value, i64)> {
        let key = key.to_owned();
        self.reading(move |db| {
            let found: Option<(String, i64)> = db
                .query_row(
                    "SELECT value_json,revision FROM plugin_notes n JOIN plugins p ON p.id=n.plugin_id
                     WHERE plugin_id=? AND format=? AND key=? AND removed_at IS NULL",
                    (plugin.to_string(), format, key),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match found {
                Some((value, revision)) => Ok((serde_json::from_str(&value)?, revision)),
                None => Ok((Value::Null, 0)),
            }
        })
        .await
    }

    async fn keep_plugin_note(
        &self,
        plugin: PluginId,
        format: u32,
        key: &str,
        value: Option<&Value>,
        revision: i64,
    ) -> StoreResult<i64> {
        let (key, value) = (key.to_owned(), value.cloned());
        self.queued(move |tx| {
            let at = (&*plugin.to_string(), format, &*key);
            write(tx, at, value.as_ref(), revision)
        })
        .await
    }

    async fn plugin_notes(&self, project: ProjectId) -> StoreResult<Vec<Kept>> {
        self.reading(move |db| {
            let mut query = db.prepare(
                "SELECT p.id,p.package,p.version,p.source,p.publisher,n.format,count(*),sum(length(CAST(n.value_json AS BLOB))),
                   max(n.updated_at),p.removed_at FROM plugin_notes n JOIN plugins p ON p.id=n.plugin_id
                 WHERE p.project_id=? GROUP BY p.id,n.format ORDER BY p.package,p.installed_at,p.id,n.format",
            )?;
            let mut rows = query.query([project.to_string()])?;
            let mut all = Vec::new();
            while let Some(r) = rows.next()? {
                let id: String = r.get(0)?;
                all.push(Kept {
                    plugin: id.parse().map_err(|_| StoreError::Reconcile)?,
                    package: r.get(1)?,
                    version: r.get(2)?,
                    source: r.get(3)?,
                    publisher: r.get(4)?,
                    format: r.get(5)?,
                    notes: r.get(6)?,
                    bytes: r.get(7)?,
                    updated_at: r.get(8)?,
                    removed_at: r.get(9)?,
                });
            }
            Ok(all)
        })
        .await
    }

    async fn restore_plugin_notes(&self, to: PluginId, from: PluginId) -> StoreResult<()> {
        self.queued(move |tx| restore(tx, &to.to_string(), &from.to_string()))
            .await
    }

    async fn clear_plugin_notes(&self, plugin: PluginId) -> StoreResult<()> {
        self.queued(move |tx| {
            let clear = "DELETE FROM plugin_notes WHERE plugin_id=?";
            match tx.execute(clear, [plugin.to_string()])? {
                0 => Err(StoreError::CannotRun("it keeps nothing")),
                _ => Ok(()),
            }
        })
        .await
    }
}
