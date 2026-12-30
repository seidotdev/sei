//! What the last run of a Task shows about the Task as it reads now. A person may change the text or
//! the check after that. Then each thing goes on counting as far as it was about the same, and a
//! check that passed never stands for text that nobody held the work against.
use super::{Result, inputs};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

/// Whether the run was given the words that the Task has now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Text {
    Same,
    Changed,
    /// What it was given was erased, so nobody can tell.
    Erased,
}

/// Whether what the run left passed the check that the Task has now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Check {
    /// The Task has none.
    None,
    Passed,
    NotPassed,
    /// It was held against another one, or none.
    Changed,
    Erased,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct Shown {
    pub text: Text,
    pub check: Check,
    #[serde(skip)]
    completed: bool,
}

impl Shown {
    /// No other check is needed for what the run left.
    pub fn checked(self) -> bool {
        self.completed && matches!(self.check, Check::None | Check::Passed)
    }
}

/// `None` if it never ran.
pub(super) fn of(db: &Connection, task: &str) -> Result<Option<Shown>> {
    // The number of the revision does not count: text that was changed back is the same again.
    Ok(db
        .prepare_cached(&format!(
            "SELECT coalesce(r.outcome='completed',0),r.definition_snapshot_json->>'$.title' IS NULL,
               (d.title,d.objective,d.done_when,coalesce(r.definition_snapshot_json->'$.inputs','[]')) IS (w.title,w.objective_md,w.done_when_md,{}),
               w.verifier_json->>'$.command' IS NULL,d.command IS w.verifier_json->>'$.command'
             FROM work_items w JOIN runs r ON r.id=(SELECT id FROM runs l WHERE l.task_id=w.id ORDER BY l.admitted_at DESC,l.id DESC LIMIT 1)
             JOIN (SELECT id,definition_snapshot_json->>'$.title' AS title,definition_snapshot_json->>'$.objective' AS objective,
                 definition_snapshot_json->>'$.done_when' AS done_when,definition_snapshot_json->>'$.verify.command' AS command FROM runs) d ON d.id=r.id
             WHERE w.id=?",
            inputs::list("w")
        ))?
        .query_row([task], |r| {
            let (completed, erased, same): (bool, bool, bool) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let (unchecked, same_check): (bool, bool) = (r.get(3)?, r.get(4)?);
            Ok(Shown {
                text: match (erased, same) {
                    (true, _) => Text::Erased,
                    (_, true) => Text::Same,
                    _ => Text::Changed,
                },
                check: match () {
                    () if unchecked => Check::None,
                    () if erased => Check::Erased,
                    () if !same_check => Check::Changed,
                    () if completed => Check::Passed,
                    () => Check::NotPassed,
                },
                completed,
            })
        })
        .optional()?)
}
