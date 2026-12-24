//! What was filled in in a panel and is not sent yet. All devices of the user write into the same
//! draft. Each says what it saw where it changes something, so nothing is overwritten that
//! somebody has not seen.
use super::{
    StoreError,
    panels::CHANGED,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{DeviceId, DraftId, PanelId},
    sanitize::canonical_content_sha256,
    store::{DraftConflict, DraftEdit, DraftSeen, DraftView, StoreResult},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, StoreError>;

/// How many edits are remembered, so that they do not count twice.
const SEEN: usize = 64;
/// What a draft may hold.
const CHANGES: usize = 1000;
const BYTES: usize = 256 * 1024;

/// Something that differs from the data of the panel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Change {
    path: String,
    /// What the panel itself has there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    device: Option<DeviceId>,
}

#[derive(Default)]
struct Draft {
    changes: Vec<Change>,
    conflicts: Vec<DraftConflict>,
}

const TOO_MUCH: &str = "this is too much for one panel";
const LIST: &str = "a list is changed as a whole, because nothing says which entry is which";
const NO_PLACE: &str = "there is no such place in the data of this panel";

/// What is there. In a panel `null` says that there is nothing.
fn at<'a>(model: &'a Value, path: &str) -> Option<&'a Value> {
    model.pointer(path).filter(|there| !there.is_null())
}

/// The keys on the way to a place, if there can be such a place.
fn keys(model: &Value, path: &str) -> Result<Vec<String>> {
    let rest = (path.strip_prefix('/')).ok_or(StoreError::CannotRun(NO_PLACE))?;
    let keys: Vec<_> = (rest.split('/'))
        .map(|key| key.replace("~1", "/").replace("~0", "~"))
        .collect();
    let mut at = Some(model);
    for key in &keys {
        at = match at {
            Some(Value::Object(of)) => of.get(key),
            Some(Value::Array(_)) => return Err(StoreError::CannotRun(LIST)),
            Some(_) => return Err(StoreError::CannotRun(NO_PLACE)),
            None => None,
        };
    }
    Ok(keys)
}

/// Put it there, or take out what is there.
fn put(model: &mut Value, path: &str, value: Option<Value>) -> Result<()> {
    let keys = keys(model, path)?;
    let (last, way) = keys.split_last().expect("one at least");
    let mut at = model;
    for key in way {
        let of = at.as_object_mut().ok_or(StoreError::CannotRun(NO_PLACE))?;
        if value.is_none() && !of.contains_key(key) {
            return Ok(());
        }
        at = (of.entry(key.clone())).or_insert_with(|| Value::Object(Default::default()));
    }
    let of = at.as_object_mut().ok_or(StoreError::CannotRun(NO_PLACE))?;
    match value {
        Some(value) => of.insert(last.clone(), value),
        None => of.remove(last),
    };
    Ok(())
}

impl Draft {
    fn model(&self, base: &Value) -> Result<Value> {
        let mut model = base.clone();
        for one in &self.changes {
            put(&mut model, &one.path, one.value.clone())?;
        }
        Ok(model)
    }

    /// `id` stands for this edit among all of the draft.
    fn edit(&mut self, base: &Value, edit: &DraftEdit, id: i64) -> Result<()> {
        if edit.changes.len() > CHANGES {
            return Err(StoreError::CannotRun(TOO_MUCH));
        }
        let mut model = self.model(base)?;
        self.conflicts.retain(|one| !edit.settles.contains(&one.id));
        for (n, change) in edit.changes.iter().enumerate() {
            let path = &change.path;
            let [was, value] =
                [&change.was, &change.value].map(|it| it.clone().filter(|it| !it.is_null()));
            keys(&model, path)?;
            let now = at(&model, path);
            if now == value.as_ref() {
                continue;
            }
            if now != was.as_ref() {
                let same = |one: &DraftConflict| one.path == *path && one.other == value;
                if !self.conflicts.iter().any(same) {
                    self.conflicts.push(DraftConflict {
                        id: id * CHANGES as i64 + n as i64,
                        path: path.clone(),
                        other: value.clone(),
                        device: edit.device,
                    });
                }
                continue;
            }
            put(&mut model, path, value.clone())?;
            let under = format!("{path}/");
            (self.changes).retain(|one| one.path != *path && !one.path.starts_with(&under));
            let of_base = at(base, path);
            let above = |one: &Change| under.starts_with(&format!("{}/", one.path));
            if of_base != value.as_ref() || self.changes.iter().any(above) {
                self.changes.push(Change {
                    path: path.clone(),
                    base: of_base.cloned(),
                    value: value.clone(),
                    device: edit.device,
                });
            }
        }
        Ok(())
    }

    /// The panel itself has other data now. What does not go together with that is kept apart, and
    /// what its maker has counts.
    fn rebase(&mut self, base: &Value, id: i64) {
        let mut kept = Self::default();
        std::mem::swap(&mut kept.conflicts, &mut self.conflicts);
        for (n, one) in std::mem::take(&mut self.changes).into_iter().enumerate() {
            let now = at(base, &one.path);
            if now == one.value.as_ref() {
                continue;
            }
            let above = |of: &DraftConflict| one.path.starts_with(&format!("{}/", of.path));
            let as_before = now == one.base.as_ref() && !kept.conflicts.iter().any(above);
            kept.changes.push(one);
            if as_before && kept.model(base).is_ok() {
                continue;
            }
            let one = kept.changes.pop().expect("it was put in just now");
            kept.conflicts.push(DraftConflict {
                id: id * CHANGES as i64 + n as i64,
                path: one.path,
                other: one.value,
                device: one.device,
            });
        }
        *self = kept;
    }
}

struct Row {
    id: DraftId,
    revision: i64,
    is: Draft,
    seen: Vec<String>,
}

fn row(db: &Connection, panel: PanelId) -> Result<Option<Row>> {
    let sql = "SELECT id,revision,changes_json,conflicts_json,seen_json FROM panel_drafts WHERE panel_id=?";
    let found: Option<(String, i64, String, String, String)> = db
        .query_row(sql, [panel.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((id, revision, changes, conflicts, seen)) = found else {
        return Ok(None);
    };
    Ok(Some(Row {
        id: id.parse().map_err(|_| StoreError::Reconcile)?,
        revision,
        is: Draft {
            changes: serde_json::from_str(&changes)?,
            conflicts: serde_json::from_str(&conflicts)?,
        },
        seen: serde_json::from_str(&seen)?,
    }))
}

fn write(tx: &Transaction<'_>, panel: PanelId, row: &Row) -> Result<()> {
    let changes = serde_json::to_string(&row.is.changes)?;
    let conflicts = serde_json::to_string(&row.is.conflicts)?;
    let sql = format!(
        "INSERT INTO panel_drafts(id,panel_id,revision,changes_json,conflicts_json,seen_json,updated_at)
         VALUES(?1,?2,?3,?4,?5,?6,{NOW}) ON CONFLICT(id) DO UPDATE SET revision=?3,changes_json=?4,
           conflicts_json=?5,seen_json=?6,updated_at={NOW}"
    );
    let seen = serde_json::to_string(&row.seen)?;
    tx.execute(
        &sql,
        (
            row.id.to_string(),
            panel.to_string(),
            row.revision,
            changes,
            conflicts,
            seen,
        ),
    )?;
    Ok(())
}

pub(super) fn view(db: &Connection, panel: PanelId, base: &Value) -> Result<Option<DraftView>> {
    let Some(row) = row(db, panel)? else {
        return Ok(None);
    };
    Ok(Some(shown(&row, base)?))
}

fn shown(row: &Row, base: &Value) -> Result<DraftView> {
    Ok(DraftView {
        id: row.id,
        revision: row.revision,
        model: row.is.model(base)?,
        conflicts: row.is.conflicts.clone(),
    })
}

pub(super) fn edit(
    tx: &Transaction<'_>,
    panel: PanelId,
    (revision, base): (i64, &Value),
    edits: &[DraftEdit],
) -> Result<Vec<StoreResult<DraftView>>> {
    let mut now = row(tx, panel)?;
    let mut said = Vec::new();
    for edit in edits {
        let fits = match edit.draft {
            Some(draft) => now.as_ref().is_some_and(|now| now.id == draft),
            None => edit.revision == revision,
        };
        if !fits {
            let why = match edit.draft {
                Some(_) => {
                    "what you filled in belongs to something that was sent or cleared meanwhile, so nothing was put in"
                }
                None => CHANGED,
            };
            said.push(Err(StoreError::CannotRun(why).into()));
            continue;
        }
        let mut row = now.take().unwrap_or_else(|| Row {
            id: new_id("dft_"),
            revision: 0,
            is: Draft::default(),
            seen: Vec::new(),
        });
        let by = (edit.device).map_or("host".to_owned(), |device| device.to_string());
        let by = format!("{by}/{}", edit.key);
        let what: Vec<_> = (edit.changes.iter())
            .map(|one| (&one.path, &one.was, &one.value))
            .collect();
        let what = canonical_content_sha256(&json!([what, edit.settles]))?;
        let before = (row.seen.iter()).find_map(|seen| {
            let (of, what) = seen.rsplit_once(' ')?;
            (of == by).then_some(what)
        });
        if let Some(before) = before {
            said.push(match before == what {
                true => Ok(shown(&row, base)?),
                false => Err(StoreError::KeyConflict.into()),
            });
            now = Some(row);
            continue;
        }
        let mut is = Draft {
            changes: row.is.changes.clone(),
            conflicts: row.is.conflicts.clone(),
        };
        let done = is.edit(base, edit, row.revision + 1).and_then(|()| {
            let bytes = serde_json::to_vec(&(&is.changes, &is.conflicts))?.len();
            match is.changes.len() + is.conflicts.len() > CHANGES || bytes > BYTES {
                true => Err(StoreError::CannotRun(TOO_MUCH)),
                false => Ok(()),
            }
        });
        said.push(match done {
            Ok(()) => {
                row.is = is;
                row.revision += 1;
                row.seen.push(format!("{by} {what}"));
                let over = row.seen.len().saturating_sub(SEEN);
                row.seen.drain(..over);
                Ok(shown(&row, base)?)
            }
            Err(e @ StoreError::CannotRun(_)) => Err(e.into()),
            Err(e) => return Err(e),
        });
        now = (row.revision > 0).then_some(row);
    }
    if let Some(row) = now {
        write(tx, panel, &row)?;
    }
    Ok(said)
}

pub(super) fn rebase(tx: &Transaction<'_>, panel: PanelId, base: &Value) -> Result<()> {
    let Some(mut row) = row(tx, panel)? else {
        return Ok(());
    };
    row.revision += 1;
    row.is.rebase(base, row.revision);
    write(tx, panel, &row)
}

pub(super) fn drop(tx: &Transaction<'_>, panel: PanelId) -> Result<()> {
    tx.execute(
        "DELETE FROM panel_drafts WHERE panel_id=?",
        [panel.to_string()],
    )?;
    Ok(())
}

/// What is in the panel is sent now, which is what `seen` stands for and nothing else.
pub(super) fn sent(tx: &Transaction<'_>, panel: PanelId, seen: Option<DraftSeen>) -> Result<()> {
    let now = row(tx, panel)?;
    if now.as_ref().map(|now| (now.id, now.revision)) != seen {
        return Err(StoreError::CannotRun(
            "something was filled in in this panel since you saw it; open it again and look",
        ));
    }
    if now.is_some_and(|now| !now.is.conflicts.is_empty()) {
        return Err(StoreError::CannotRun(
            "two devices filled in different things; choose which one counts first",
        ));
    }
    drop(tx, panel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_types::store::DraftChange;
    use serde_json::json;

    /// Every client can be held to the same file.
    #[test]
    fn devices_that_fill_in_one_panel_come_to_what_the_shared_cases_say() {
        let all = include_str!("../../../../conformance/drafts-1.0/cases.json");
        let all: Value = serde_json::from_str(all).unwrap();
        for case in all["cases"].as_array().unwrap() {
            let name = &case["name"];
            let (mut base, mut draft) = (case["base"].clone(), Draft::default());
            for (id, step) in (1..).zip(case["steps"].as_array().unwrap()) {
                if let Some(new) = step.get("base") {
                    base = new.clone();
                    draft.rebase(&base, id);
                    continue;
                }
                let changes = step["changes"].as_array().unwrap().iter();
                let changes = changes.map(|one| DraftChange {
                    path: one["path"].as_str().unwrap().into(),
                    was: one.get("was").cloned(),
                    value: one.get("value").cloned(),
                });
                let settles = match step["settles"] == "all" {
                    true => draft.conflicts.iter().map(|one| one.id).collect(),
                    false => Vec::new(),
                };
                let edit = DraftEdit {
                    key: String::new(),
                    draft: None,
                    revision: 1,
                    changes: changes.collect(),
                    settles,
                    device: None,
                };
                let mut next = Draft {
                    changes: draft.changes.clone(),
                    conflicts: draft.conflicts.clone(),
                };
                let done = next.edit(&base, &edit, id);
                assert_eq!(done.is_err(), step["refused"] == true, "{name}: {done:?}");
                if done.is_ok() {
                    draft = next;
                }
            }
            assert_eq!(draft.model(&base).unwrap(), case["model"], "{name}");
            let conflicts = draft.conflicts.iter().map(|one| match &one.other {
                Some(other) => json!({ "path": one.path, "other": other }),
                None => json!({ "path": one.path }),
            });
            let conflicts: Vec<_> = conflicts.collect();
            assert_eq!(json!(conflicts), case["conflicts"], "{name}");
        }
    }
}
