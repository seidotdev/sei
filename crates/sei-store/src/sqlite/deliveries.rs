//! What was delivered to the lines of a project, in the same ledger as every other action whose
//! end could be missed. The line itself is in Git and moves outside of any transaction.
use super::{
    Result, StoreError, StorePool, estop, evidence, feed, graph, inputs, project::NOW, results,
    runs::against, session, ways,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use sei_types::{
    id::{CheckoutId, ProjectId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{
        Deliverable, DeliveryIntent, DeliveryStore, DeliveryView, EffectFact, Environment,
        FeedCard, Passed, StoreResult,
    },
};
use serde_json::{Value, json};

/// The kind of these among the actions of the ledger.
pub(super) const ACTION: &str = "line";
const OF: &str = "operation_id,work_item_id,payload_json,state,last_error,updated_at,channel_key";

fn view(r: &Row<'_>) -> rusqlite::Result<DeliveryView> {
    let kept: String = r.get(2)?;
    let kept: Value = serde_json::from_str(&kept).unwrap_or_default();
    let text = |name: &str| kept[name].as_str().map(str::to_owned);
    let key: String = r.get(6)?;
    Ok(DeliveryView {
        operation_id: r.get(0)?,
        task_id: r.get(1)?,
        line: key.split_once('/').map_or("", |(_, line)| line).into(),
        repository: text("repository"),
        state: r.get(3)?,
        old: text("old"),
        commit: text("new"),
        reason: r.get(4)?,
        elsewhere: serde_json::from_value(kept["elsewhere"].clone()).ok(),
        at: r.get(5)?,
    })
}

/// The last delivery of each Task to each line.
pub(super) fn last(db: &Connection, task: Option<&str>) -> Result<Vec<DeliveryView>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT {OF} FROM effect_receipts WHERE rowid IN (SELECT max(rowid) FROM effect_receipts
           WHERE action='{ACTION}' AND (?1 IS NULL OR work_item_id=?1) GROUP BY work_item_id,channel_key) ORDER BY rowid"
    ))?;
    Ok(query
        .query_map([task], view)?
        .collect::<rusqlite::Result<_>>()?)
}

fn one(db: &Connection, id: &str) -> Result<Option<DeliveryView>> {
    let sql =
        format!("SELECT {OF} FROM effect_receipts WHERE operation_id=? AND action='{ACTION}'");
    Ok(db.query_row(&sql, [id], view).optional()?)
}

fn deliverable(db: &Connection, task: WorkItemId) -> Result<Deliverable> {
    let id = task.to_string();
    let (unmet, rejected) = (graph::unmet("w.id"), results::rejected("w"));
    let (wrong, doubted) = (inputs::wrong("w"), inputs::doubted("w"));
    let refused = against(
        db,
        &id,
        &[
            (
                &graph::groups(),
                "a Goal is not delivered; deliver its Tasks",
            ),
            (
                "w.execution_mode='wake_bot'",
                "a check only looks, so it has nothing to deliver",
            ),
            (graph::SPLIT, "this Task is split up; deliver its parts"),
            (
                "NOT EXISTS(SELECT 1 FROM projects p WHERE p.id=w.project_id AND p.deleted_at IS NULL)",
                "the Task's project was removed",
            ),
            ("w.lifecycle='archived'", "the Task was given up"),
            (ways::IS, ways::NOTHING_TO_DELIVER),
            (
                "w.lifecycle<>'completed'",
                "the Task is not completed; accept what it did first, with `sei tasks complete`",
            ),
            (feed::HELD.0, feed::HELD.1),
            (&unmet, graph::UNMET),
            (&rejected, "the user rejected what this Task delivered"),
            (&wrong, inputs::WRONG),
            (&doubted, inputs::DOUBTED),
        ],
    )?;
    if let Some(why) = refused {
        return Err(StoreError::CannotRun(why));
    }
    let (goal, project): (Option<String>, String) = db.query_row(
        "SELECT goal_id,project_id FROM work_items WHERE id=?",
        [&id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    estop::refuse_new(db, goal.as_deref())?;
    estop::refuse_in(db, &project)?;
    type Last = (
        String,
        String,
        String,
        String,
        bool,
        Option<String>,
        bool,
        Option<String>,
    );
    let last: Option<Last> = db
        .query_row(
            "SELECT w.title,w.project_id,h.root_path,a.workspace_id,r.outcome='completed',w.verifier_json->>'$.command',w.review,
               (SELECT s.result_json->>'$.turn_id' FROM run_steps s WHERE s.run_id=r.id AND s.kind='agent_turn' ORDER BY s.rowid DESC LIMIT 1)
             FROM work_items w JOIN project_hosts h ON h.project_id=w.project_id JOIN runs r ON r.task_id=w.id JOIN agents a ON a.id=r.agent_id
             WHERE w.id=? ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1",
            [&id],
            |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            },
        )
        .optional()?;
    let Some((title, project, root, workspace, passed, check, looked_at, turn)) = last else {
        return Err(StoreError::CannotRun(
            "no run of this Task changed anything",
        ));
    };
    if !passed {
        return Err(StoreError::CannotRun(
            "the last run of this Task did not succeed",
        ));
    }
    if check.is_none() && !looked_at {
        return Err(StoreError::CannotRun(
            "this Task has no check, and nobody looked at what it did, so nothing shows that it is good",
        ));
    }
    let left: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT c.id,o.root_path,o.repos_json FROM checkpoints c JOIN workspaces k ON k.id=c.workspace_id JOIN checkouts o ON o.id=k.checkout_id
             WHERE c.workspace_id=? AND c.turn_id=? AND c.kind='turn_end' AND c.status='ready' ORDER BY c.ordinal DESC LIMIT 1",
            (&workspace, &turn),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((snapshot, checkout, repositories)) = left else {
        return Err(StoreError::CannotRun(
            "there is no snapshot of what the last run of this Task left",
        ));
    };
    let checked = evidence::of(db, &task.to_string())?.is_some_and(|shown| shown.checked());
    let passed = match &check {
        Some(command) if checked => Some(Passed {
            snapshot: snapshot.parse().map_err(|_| StoreError::Reconcile)?,
            check: canonical_content_sha256(&json!(command))?,
            environment: ran_in(db, &id, &snapshot)?,
        }),
        _ => None,
    };
    let id = || StoreError::Reconcile;
    Ok(Deliverable {
        title,
        project: (project.parse().map_err(|_| id())?, root),
        checkout,
        repositories: (repositories.map(|all| serde_json::from_str(&all))).transpose()?,
        snapshot: snapshot.parse().map_err(|_| id())?,
        checked,
        check,
        passed,
    })
}

/// Where the check of what `snapshot` holds ran, if that was kept.
fn ran_in(db: &Connection, task: &str, snapshot: &str) -> Result<Option<Environment>> {
    let observed = session::OBSERVED;
    let kept: Option<Option<String>> = db
        .prepare_cached(&format!(
            "SELECT {observed}->'$.content_blocks[0].environment' FROM work_items w JOIN timeline_events e ON e.agent_id=w.bound_agent_id
               AND e.physical_session_id IN (SELECT id FROM physical_sessions WHERE agent_id=w.bound_agent_id)
             WHERE w.id=? AND e.kind='execution.observed' AND e.codec=0 AND {observed}->>'$.scope'='verification'
               AND {observed}->>'$.candidate_revision'=? ORDER BY e.seq DESC LIMIT 1"
        ))?
        .query_row((task, snapshot), |r| r.get(0))
        .optional()?;
    Ok(kept
        .flatten()
        .and_then(|kept| serde_json::from_str(&kept).ok()))
}

fn put(tx: &Transaction<'_>, new: &DeliveryIntent, state: &str, why: Option<&str>) -> Result<()> {
    if new.line.is_empty() || new.operation_id.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    if let Some((card, seen)) = &new.by_card {
        feed::unchanged(tx, card, seen)?;
    }
    let project: String = tx.query_row(
        "SELECT project_id FROM work_items WHERE id=?",
        [new.task_id.to_string()],
        |r| r.get(0),
    )?;
    let key = format!("{project}/{}", new.line);
    let under_way = tx
        .prepare("SELECT 1 FROM effect_receipts WHERE action=? AND channel_key=? AND state IN ('pending','sending','unknown')")?
        .exists((ACTION, &key))?;
    if under_way && state != "failed" {
        return Err(StoreError::CannotRun(
            "another delivery to this branch is not over yet; see `sei feed list`",
        ));
    }
    let mut payload = json!({ "old": new.old, "new": new.new, "snapshot": new.snapshot });
    if let Some(path) = &new.repository {
        payload["repository"] = json!(path);
    }
    // Where nobody kept it, it may have been here.
    let elsewhere = (new.passed.as_ref()).filter(|passed| passed.environment.is_some());
    if state == "failed" && !new.unchecked {
        payload["elsewhere"] = json!(elsewhere);
    }
    if new.released {
        let card = new.by_card.as_ref().map(|(card, _)| card);
        payload["released"] = json!({ "card": card, "passed": new.passed });
    }
    let digest = canonical_content_sha256(&json!([key, new.task_id, payload]))?;
    tx.execute(
        &format!("INSERT INTO effect_receipts(id,operation_id,work_item_id,action,channel_key,destination,request_sha256,payload_json,grant_ref,state,attempts,last_error,created_at,updated_at)
         VALUES(?,?,?,?,?,?,?,?,'user',?,1,?,{NOW},{NOW})"),
        rusqlite::params![
            format!("eff_{}", ulid::Ulid::generate()), new.operation_id, new.task_id.to_string(), ACTION, key, key, digest,
            payload.to_string(), state, why
        ],
    )?;
    Ok(())
}

fn begin(tx: &Transaction<'_>, new: &DeliveryIntent) -> Result<()> {
    let barred = "SELECT EXISTS(SELECT 1 FROM barred WHERE ability='deliver')";
    if tx.query_row(barred, [], |r| r.get(0))? {
        return Err(StoreError::CannotRun(super::estop::BARRED_WHY));
    }
    // It took a while to check, and the user may have changed their mind.
    let now = deliverable(tx, new.task_id)?;
    if now.snapshot != new.snapshot {
        return Err(StoreError::CannotRun(
            "the Task was run again meanwhile; deliver it again",
        ));
    }
    if new.unchecked && (!now.checked || now.passed != new.passed) {
        return Err(StoreError::CannotRun(
            "what showed that its check passed is gone meanwhile; deliver it again",
        ));
    }
    put(tx, new, "sending", None)
}

fn is(tx: &Transaction<'_>, id: &str, fact: &EffectFact) -> Result<DeliveryView> {
    let (state, why) = match fact {
        EffectFact::Arrived(_) => ("sent", None),
        EffectFact::NeverArrived(why) => ("failed", Some(why)),
        EffectFact::Unknown(why) | EffectFact::Accepted(why) => ("unknown", Some(why)),
    };
    // The first proof counts.
    tx.execute(
        &format!("UPDATE effect_receipts SET state=?,last_error=?,updated_at={NOW} WHERE operation_id=? AND action='{ACTION}' AND state IN ('sending','unknown')"),
        (state, why, id),
    )?;
    one(tx, id)?.ok_or(StoreError::Conflict)
}

/// Work that is not where it was to go, until somebody looks.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut cards = Vec::new();
    for one in last(db, None)? {
        let unknown = one.state == "unknown";
        if !unknown && one.state != "failed" {
            continue;
        }
        let (title, project_id, lead): (String, Option<String>, Option<String>) = db.query_row(
            "SELECT title,project_id,owner_agent_id FROM work_items WHERE id=?",
            [&one.task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (what, seen) = match unknown {
            true => (
                "Nobody knows whether this was delivered",
                "Take the branch as it is now",
            ),
            false => ("This was not delivered", "Seen"),
        };
        let mut options = vec![feed::option("seen", seen, None)];
        let mut details = json!({ "line": one.line, "commit": one.commit, "reason": one.reason });
        if let Some(passed) = one.elsewhere.filter(|_| !unknown) {
            options.push(feed::option(
                "deliver",
                "Deliver it, as it passed there",
                None,
            ));
            details["passed_in"] = json!(passed.environment);
        }
        cards.push(FeedCard {
            card_id: one.operation_id,
            kind: "delivery".into(),
            version: String::new(),
            needs_you: true,
            title: format!("{what} to {}: {title}", one.line),
            project_id,
            work_item_id: Some(one.task_id),
            session_id: None,
            lead,
            options,
            details,
            blocks: 0,
            created_at: one.at,
        });
    }
    Ok(cards)
}

impl DeliveryStore for StorePool {
    async fn deliverable(&self, task: WorkItemId) -> StoreResult<Deliverable> {
        self.reading(move |db| deliverable(db, task)).await
    }

    async fn delivery(&self, operation_id: &str) -> StoreResult<Option<DeliveryView>> {
        let id = operation_id.to_owned();
        self.reading(move |db| one(db, &id)).await
    }

    async fn begin_delivery(&self, intent: &DeliveryIntent) -> StoreResult<()> {
        let intent = intent.clone();
        self.queued(move |tx| begin(tx, &intent)).await
    }

    async fn delivery_failed(&self, intent: &DeliveryIntent, why: &str) -> StoreResult<()> {
        let (intent, why) = (intent.clone(), why.to_owned());
        self.queued(move |tx| put(tx, &intent, "failed", Some(&why)))
            .await
    }

    async fn delivery_is(&self, operation_id: &str, fact: EffectFact) -> StoreResult<DeliveryView> {
        let id = operation_id.to_owned();
        self.queued(move |tx| is(tx, &id, &fact)).await
    }

    async fn deliveries_left(&self) -> StoreResult<Vec<(ProjectId, DeliveryView)>> {
        self.reading(|db| {
            let mut query = db.prepare(&format!(
                "SELECT {OF} FROM effect_receipts WHERE action='{ACTION}' AND state IN ('sending','unknown') ORDER BY rowid"
            ))?;
            let left = query.query_map([], |r| Ok((r.get::<_, String>(6)?, view(r)?)))?;
            left.map(|one| {
                let (key, view) = one?;
                let project = key.split('/').next().and_then(|id| id.parse().ok());
                Ok((project.ok_or(StoreError::Reconcile)?, view))
            })
            .collect()
        })
        .await
    }

    async fn checkout_at(&self, root: &str) -> StoreResult<Option<CheckoutId>> {
        let root = root.to_owned();
        self.reading(move |db| {
            let id: Option<String> = db
                .query_row(
                    "SELECT id FROM checkouts WHERE root_path=? AND is_sei_managed=0 LIMIT 1",
                    [root],
                    |r| r.get(0),
                )
                .optional()?;
            id.map(|id| id.parse())
                .transpose()
                .map_err(|_| StoreError::Reconcile)
        })
        .await
    }

    async fn delivery_seen(&self, card: &str, version: &str) -> StoreResult<()> {
        let (id, version) = (card.to_owned(), version.to_owned());
        self.queued(move |tx| {
            feed::unchanged(tx, &id, &version)?;
            tx.execute(
                &format!("UPDATE effect_receipts SET state='dropped',updated_at={NOW} WHERE operation_id=? AND action='{ACTION}' AND state IN ('failed','unknown')"),
                [&id],
            )?;
            Ok(())
        })
        .await
    }
}
