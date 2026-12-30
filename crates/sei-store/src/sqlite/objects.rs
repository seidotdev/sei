//! Which stored files are still needed. History names a file by its digest. A snapshot of a plain
//! folder names a list, and only that list names the files.
use super::{Result, StoreError, StorePool, blob_fs, transfer};
use rusqlite::Connection;
use std::{collections::HashSet, fs, io::ErrorKind, path::Path, time::Duration};

/// Every 64-digit digest in `text`.
pub(super) fn digests(text: &str, mut found: impl FnMut(&str)) {
    let hex = |b: char| matches!(b, '0'..='9' | 'a'..='f');
    for word in text.split(|b| !hex(b)).filter(|w| w.len() == 64) {
        found(word);
    }
}

/// The files of a folder snapshot, by the list it names. None if the list is gone.
pub(super) fn listed(home: &Path, list: &str) -> Result<Vec<String>> {
    let mut files = Vec::new();
    if list.len() != 64 || !list.is_ascii() {
        return Err(StoreError::Reconcile);
    }
    let path = home.join("blobs").join(&list[..2]).join(&list[2..4]);
    match fs::read(path.join(list)) {
        Ok(text) => digests(&String::from_utf8_lossy(&text), |d| files.push(d.into())),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(files)
}

/// Every digest that the results of these queries name, and what the snapshots' lists name.
fn named(
    db: &Connection,
    home: &Path,
    queries: &[String],
    mut found: impl FnMut(&str),
) -> Result<()> {
    for sql in queries {
        let mut query = db.prepare(sql)?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let text = row.get_ref(0)?.as_str_or_null();
            if let Some(text) = text.map_err(rusqlite::Error::from)? {
                digests(text, &mut found);
            }
        }
    }
    let lists = db
        .prepare(
            "SELECT json_extract(refs_json,'$.manifest_blob') FROM checkpoints
             WHERE status='ready' AND json_extract(refs_json,'$.manifest_blob') IS NOT NULL",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for list in lists {
        for file in listed(home, &list)? {
            found(&file);
        }
    }
    Ok(())
}

impl StorePool {
    /// The digests that history, snapshots and what still waits refer to. What was purged is not
    /// among them.
    pub(super) fn live_objects(&self) -> Result<HashSet<String>> {
        let queries = [
            "SELECT payload_json FROM timeline_events WHERE codec<>254",
            "SELECT blob_refs_json FROM session_seals WHERE purged_at IS NULL",
            "SELECT refs_json FROM checkpoints WHERE status='ready'",
            "SELECT payload_json FROM effect_receipts WHERE state IN ('pending','sending','unknown')",
            "SELECT content FROM agent_queue_items WHERE status IN ('pending','paused')",
            "SELECT attachments_json FROM agent_queue_items WHERE status IN ('pending','paused')",
            "SELECT blob_sha256 FROM uploads",
            "SELECT sha256 FROM library_files WHERE state='kept'",
        ];
        let home = self.path.parent().unwrap();
        let mut live = HashSet::new();
        self.read(|db| {
            named(db, home, &queries.map(String::from), |digest| {
                live.insert(digest.to_owned());
            })
        })?;
        Ok(live)
    }

    /// Remove files that were stored for something that was then never recorded. Kept is whatever
    /// any text in the database names, and what is younger than `grace`. Says how many went.
    pub fn sweep_objects(&self, grace: Duration) -> Result<usize> {
        let _serial = self.purge_lock.lock().unwrap();
        let home = self.path.parent().unwrap();
        // A copy only shows what it has.
        if self.read(transfer::is_frozen)? {
            return Ok(0);
        }
        (self.writer).transaction(None, super::attachments::expire)?;
        let mut unnamed = blob_fs::untouched(home, grace)?;
        if unnamed.is_empty() {
            return Ok(0);
        }
        let idle = unnamed.clone();
        self.read(|db| {
            let columns = db
                .prepare(
                    "SELECT format('SELECT \"%w\" FROM \"%w\"',c.name,t.name) FROM sqlite_schema t
                     JOIN pragma_table_info(t.name) c WHERE t.type='table' AND c.type='TEXT'",
                )?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            named(db, home, &columns, |digest| {
                unnamed.remove(digest);
            })
        })?;
        // What was taken out of a library is still named by what worked from it.
        let gone: Vec<String> = self.read(|db| {
            let mut query = db.prepare("SELECT sha256 FROM library_files WHERE state<>'kept'")?;
            let gone = query.query_map([], |r| r.get(0))?;
            Ok(gone.collect::<rusqlite::Result<_>>()?)
        })?;
        if !gone.is_empty() {
            let live = self.live_objects()?;
            let gone = gone
                .into_iter()
                .filter(|name| idle.contains(name) && !live.contains(name));
            unnamed.extend(gone);
        }
        let mut removed = 0;
        for name in unnamed {
            removed += usize::from(blob_fs::release(home, &name, grace)?);
        }
        Ok(removed)
    }
}
