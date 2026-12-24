//! Files that go with a message. Each may be used by whoever handed it over, or may read the
//! message it was in, and that is looked at once more when the message goes out.
use super::{
    Result, StoreError, StorePool,
    authorization::readable,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{DeviceId, EventId, UploadId},
    policy::IN_PANEL,
    store::{Attach, Attachment, AttachmentStore, StoreResult},
    transcript::ContentBlock,
};
use serde_json::Value;

const MOST: usize = 8;
/// shortcut: all of a message goes to its Worker in one frame; fetch each apart to allow more.
const TOGETHER: i64 = 2_500_000;
const GONE: StoreError = StoreError::CannotRun(
    "an attached file is not here any more, or is not yours to use; attach it again",
);

/// The files of a message, unless it was purged.
fn of_event(db: &Connection, event: &str) -> Result<Option<(String, Vec<Attachment>)>> {
    let found: Option<(String, String)> = db
        .prepare_cached(
            "SELECT agent_id,payload_json FROM timeline_events
             WHERE id=? AND kind='message.user' AND codec<>254",
        )?
        .query_row([event], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((agent, payload)) = found else {
        return Ok(None);
    };
    let payload: Value = serde_json::from_str(&payload)?;
    Ok(Some((agent, in_message(&payload))))
}

pub(super) fn in_message(payload: &Value) -> Vec<Attachment> {
    let blocks = payload["content_blocks"].as_array().into_iter().flatten();
    let file = |block: &Value| {
        let (ContentBlock::Image {
            blob_sha256,
            mime_type,
            name,
            bytes,
        }
        | ContentBlock::Document {
            blob_sha256,
            mime_type,
            name,
            bytes,
        }) = serde_json::from_value(block.clone()).ok()?
        else {
            return None;
        };
        Some(Attachment {
            name: name?,
            media_type: mime_type,
            bytes: bytes?,
            blob_sha256: Some(blob_sha256),
            from: None,
        })
    };
    blocks.filter_map(file).collect()
}

/// The files of a message that `device` may read, or anybody at the Space's own machine.
fn earlier(db: &Connection, device: Option<DeviceId>, event: EventId) -> Result<Vec<Attachment>> {
    let (agent, files) = of_event(db, &event.to_string())?.ok_or(GONE)?;
    let agent = agent.parse().map_err(|_| StoreError::Reconcile)?;
    match device {
        Some(device) if readable(db, device, vec![agent])?.is_empty() => Err(GONE),
        _ => Ok(files),
    }
}

/// The files that go with a message, as they were chosen for it just now.
pub(super) fn chosen(
    tx: &Transaction<'_>,
    device: Option<DeviceId>,
    asked: &[Attach],
) -> Result<Vec<Attachment>> {
    if asked.len() > MOST {
        return Err(StoreError::CannotRun("a message takes up to 8 files"));
    }
    let mut files = Vec::new();
    for one in asked {
        files.push(match one {
            Attach::Upload { upload } => tx
                .prepare_cached(
                    "SELECT name,media_type,bytes,blob_sha256 FROM uploads WHERE id=? AND device_id IS ?",
                )?
                .query_row((upload.to_string(), device.map(|id| id.to_string())), |r| {
                    Ok(Attachment {
                        name: r.get(0)?,
                        media_type: r.get(1)?,
                        bytes: r.get(2)?,
                        blob_sha256: r.get(3)?,
                        from: None,
                    })
                })
                .optional()?
                .ok_or(GONE)?,
            Attach::Earlier { event, n } => {
                let mut files = earlier(tx, device, *event)?;
                // What was done in a panel is not done again.
                if *n >= files.len() || files[*n].media_type == IN_PANEL {
                    return Err(GONE);
                }
                Attachment {
                    from: Some(*event),
                    ..files.swap_remove(*n)
                }
            }
        });
    }
    if files.iter().map(|file| file.bytes).sum::<i64>() > TOGETHER {
        return Err(StoreError::CannotRun(
            "the files of one message may have 2.5 MB together",
        ));
    }
    Ok(files)
}

pub(super) fn stored(files: &[Attachment]) -> Result<Option<String>> {
    Ok(match files.is_empty() {
        true => None,
        false => Some(serde_json::to_string(files)?),
    })
}

/// The files of an input that waits.
pub(super) fn of_input(db: &Connection, item: &str) -> Result<Vec<Attachment>> {
    let files: Option<String> = db
        .prepare_cached("SELECT attachments_json FROM agent_queue_items WHERE id=?")?
        .query_row([item], |r| r.get(0))?;
    Ok(match files {
        Some(files) => serde_json::from_str(&files)?,
        None => Vec::new(),
    })
}

/// Whether the input may still go out with all of them.
pub(super) fn still(db: &Connection, device: Option<DeviceId>, item: &str) -> Result<bool> {
    for file in of_input(db, item)? {
        let Some(event) = file.from else { continue };
        match earlier(db, device, event) {
            Ok(_) => {}
            Err(StoreError::CannotRun(_)) => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// As history has them. One that is gone since did not come this far.
pub(super) fn blocks(files: &[Attachment]) -> Vec<ContentBlock> {
    let block = |file: &Attachment| {
        let (blob_sha256, mime_type) = (file.blob_sha256.clone()?, file.media_type.clone());
        let (name, bytes) = (Some(file.name.clone()), Some(file.bytes));
        Some(match mime_type.starts_with("image/") {
            true => ContentBlock::Image {
                blob_sha256,
                mime_type,
                name,
                bytes,
            },
            false => ContentBlock::Document {
                blob_sha256,
                mime_type,
                name,
                bytes,
            },
        })
    };
    files.iter().filter_map(block).collect()
}

/// What was purged goes with no message to come either.
pub(super) fn forget(tx: &Transaction<'_>, blobs: &[String]) -> Result<()> {
    for blob in blobs {
        tx.execute("DELETE FROM uploads WHERE blob_sha256=?", [blob])?;
    }
    let waiting = tx
        .prepare(
            "SELECT id FROM agent_queue_items WHERE attachments_json IS NOT NULL
             AND status IN ('pending','paused')",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for item in waiting {
        let mut files = of_input(tx, &item)?;
        let mut changed = false;
        for file in &mut files {
            let Some(event) = file.from else { continue };
            if file.blob_sha256.is_some() && of_event(tx, &event.to_string())?.is_none() {
                file.blob_sha256 = None;
                changed = true;
            }
        }
        if changed {
            tx.execute(
                "UPDATE agent_queue_items SET attachments_json=? WHERE id=?",
                (stored(&files)?, item),
            )?;
        }
    }
    Ok(())
}

/// Those that no message took within a day.
pub(super) fn expire(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "DELETE FROM uploads WHERE created_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 day')",
        [],
    )?;
    Ok(())
}

impl AttachmentStore for StorePool {
    async fn keep_upload(
        &self,
        device: Option<DeviceId>,
        name: &str,
        media_type: &str,
        bytes: i64,
        blob_sha256: &str,
    ) -> StoreResult<UploadId> {
        let id: UploadId = new_id("upl_");
        let row = (
            id.to_string(),
            device.map(|id| id.to_string()),
            name.to_owned(),
            media_type.to_owned(),
            bytes,
            blob_sha256.to_owned(),
        );
        self.queued(move |tx| {
            // The same file once more is the same one, so that a message sent again is too.
            let known: Option<String> = tx
                .prepare_cached(&format!(
                    "UPDATE uploads SET created_at={NOW} WHERE device_id IS ?1 AND name=?2
                     AND media_type=?3 AND bytes=?4 AND blob_sha256=?5 RETURNING id"
                ))?
                .query_row((&row.1, &row.2, &row.3, &row.4, &row.5), |r| r.get(0))
                .optional()?;
            if let Some(known) = known {
                return known.parse().map_err(|_| StoreError::Reconcile);
            }
            tx.execute(
                &format!("INSERT INTO uploads VALUES(?,?,?,?,?,?,{NOW})"),
                row,
            )?;
            Ok(id)
        })
        .await
    }

    async fn attached(&self, event: EventId) -> StoreResult<Vec<Attachment>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| Ok(of_event(db, &event.to_string())?.map_or_else(Vec::new, |(_, f)| f)))
        })
        .await
        .map_err(Into::into)
    }
}
