//! A person takes a Task over from its Bot, and gives it back. To look at a Session or to write to it
//! is neither.
use super::{Result, StoreError, StorePool, duties, handoff, project::NOW, session};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::store::{StoreResult, Takeover, TakeoverStore};

struct Of {
    task: String,
    cancelling: bool,
    held_ref: Option<String>,
    held: bool,
    since: Option<i64>,
}

fn of(db: &Connection, target: &str) -> Result<Of> {
    let mut found: Vec<Of> = db
        .prepare_cached(
            "SELECT id,cancel_at IS NOT NULL,held_ref,held_by_member_id IS NOT NULL,held_seq FROM work_items
             WHERE lifecycle IN ('open','completing') AND bound_agent_id IS NOT NULL AND ?1 IN (id,bound_agent_id)",
        )?
        .query_map([target], |r| {
            Ok(Of { task: r.get(0)?, cancelling: r.get(1)?, held_ref: r.get(2)?, held: r.get(3)?, since: r.get(4)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    match (found.pop(), found.is_empty()) {
        (Some(one), true) => Ok(one),
        (Some(_), false) => Err(StoreError::CannotRun(
            "this Session has several open Tasks; name the Task instead",
        )),
        (None, _) => Err(StoreError::CannotRun("there is no open Task that ran here")),
    }
}

fn view(db: &Connection, task: &str) -> Result<Option<Takeover>> {
    db.query_row(
            "SELECT held_ref,held_by_member_id IS NOT NULL,held_at,id,title,bound_agent_id,owner_agent_id
             FROM work_items WHERE id=? AND held_ref IS NOT NULL",
            [task],
            |r| {
                let id = |at: usize| r.get::<_, Option<String>>(at);
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, id(3)?, r.get(4)?, id(5)?, id(6)?))
            },
        )
        .optional()?
        .map(|(held_ref, held, held_at, task, title, session, lead)| {
            let parsed = || {
                Some(Takeover {
                    held_ref,
                    held,
                    held_at,
                    work_item_id: task?.parse().ok()?,
                    title,
                    session_id: session::named(&session?)?,
                    lead: lead.map(|lead| lead.parse()).transpose().ok()?,
                })
            };
            parsed().ok_or(StoreError::Reconcile)
        })
        .transpose()
}

fn take(tx: &Transaction<'_>, target: &str) -> Result<Takeover> {
    let task = of(tx, target)?;
    if task.cancelling {
        return Err(StoreError::CannotRun(super::graph::CANCELLING));
    }
    if !task.held {
        let since = duties::taken_over(tx, &task.task)?;
        // What runs now runs to its end. The Session stays with the Task, so that what a person
        // does in it counts for the Task.
        tx.execute(
            &format!(
                "UPDATE work_items SET held_by_member_id=?1,held_ref=?2,held_at={NOW},
               held_seq=coalesce(?4,(SELECT coalesce(max(seq),0) FROM timeline_events)),
               active_agent_id=bound_agent_id,updated_at={NOW} WHERE id=?3"
            ),
            (
                handoff::LOCAL_OWNER,
                format!("hld_{}", ulid::Ulid::generate()),
                &task.task,
                since,
            ),
        )?;
    }
    view(tx, &task.task)?.ok_or(StoreError::Reconcile)
}

fn give_back(tx: &Transaction<'_>, target: &str, held_ref: &str) -> Result<Takeover> {
    let task = of(tx, target)?;
    if task.held_ref.as_deref() != Some(held_ref) {
        return Err(StoreError::Conflict);
    }
    if task.held {
        let running: bool = tx.query_row(
            "SELECT status='running' FROM agents WHERE id=(SELECT bound_agent_id FROM work_items WHERE id=?)",
            [&task.task],
            |r| r.get(0),
        )?;
        if running {
            return Err(StoreError::CannotRun(
                "a turn is still running in its Session; wait for it or stop it first",
            ));
        }
        tx.execute(
            &format!("UPDATE work_items AS w SET held_by_member_id=NULL,updated_at={NOW},
               active_agent_id=(SELECT agent_id FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL)
             WHERE id=?"),
            [&task.task],
        )?;
        let since = task.since.ok_or(StoreError::Reconcile)?;
        duties::given_back(tx, &task.task, held_ref, since)?;
    }
    view(tx, &task.task)?.ok_or(StoreError::Reconcile)
}

impl TakeoverStore for StorePool {
    async fn takeover(&self, target: &str) -> StoreResult<Option<Takeover>> {
        let (pool, target) = (self.clone(), target.to_owned());
        blocking::unblock(move || pool.read(|db| view(db, &of(db, &target)?.task)))
            .await
            .map_err(Into::into)
    }

    async fn hold_task(&self, target: &str) -> StoreResult<Takeover> {
        let target = target.to_owned();
        self.queued(move |tx| take(tx, &target)).await
    }

    async fn hand_back(&self, target: &str, held_ref: &str) -> StoreResult<Takeover> {
        let (target, held_ref) = (target.to_owned(), held_ref.to_owned());
        self.queued(move |tx| give_back(tx, &target, &held_ref))
            .await
    }
}
