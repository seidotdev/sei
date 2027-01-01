//! Another Bot takes over what one has led. The work, its Sessions and what each Bot knows stay as
//! they are, and no permission of the one before goes along.
use super::{
    StoreError, StorePool, automations, bots, duties, graph, patrols, project::NOW, race, results,
    routes, scope, session,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{HandOver, HandedOver, StoreResult},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

type Result<T> = std::result::Result<T, StoreError>;

fn plan(db: &Connection, id: &str, to: AgentId, also: &[WorkItemId]) -> Result<HandOver> {
    let bot = to.to_string();
    let is = "SELECT 1 FROM agents WHERE id=? AND kind='bot' AND deleted_at IS NULL AND status<>'archived'";
    if !db.prepare(is)?.exists([&bot])? {
        return Err(StoreError::CannotRun("there is no such Bot"));
    }
    bots::listens(db, &bot)?;
    let of: Option<(Option<String>, bool, bool, bool)> = db
        .query_row(
            &format!(
                "SELECT w.owner_agent_id,w.lead_named,w.execution_mode='wake_bot',{} FROM work_items w
                 WHERE w.id=? AND w.lifecycle IN ('open','parked') AND w.cancel_at IS NULL",
                race::IN
            ),
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (from, named) = match of {
        Some((from, named, false, false)) => (from, named),
        Some(_) => {
            return Err(StoreError::CannotRun(
                "a check goes with its Goal, and a candidate with its race; name that one",
            ));
        }
        None => {
            return Err(StoreError::CannotRun(
                "it is closed, or there is no such Task",
            ));
        }
    };
    let also: BTreeSet<String> = also.iter().map(ToString::to_string).collect();
    // What nobody named a Bot for goes along, down to where somebody did. All of what somebody
    // decides by is in `state`, and nothing of how far it is.
    let mut query = db.prepare(
        "WITH RECURSIVE down(id,goes,deep) AS (SELECT ?1,1,0
           UNION SELECT c.id,c.lead_named=0 OR c.id IN (SELECT value FROM json_each(?2)),down.deep+1
             FROM work_items c JOIN down ON c.parent_id=down.id WHERE down.goes
           UNION SELECT c.id,1,down.deep+1 FROM work_items c JOIN down ON c.goal_id=down.id
             WHERE down.goes AND c.execution_mode='wake_bot')
         SELECT w.id,w.kind,w.title,w.project_id,w.revision,w.bound_agent_id,
           EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL),
           (SELECT count(*) FROM gates q WHERE q.work_item_id=w.id AND q.status='pending'),down.goes,
           w.execution_mode='wake_bot',
           (SELECT count(*) FROM coordination_duties d WHERE d.work_item_id=w.id AND d.status IN ('watching_batch','awaiting_fulfillment','escalated')),
           (SELECT json_group_array(what) FROM (
             SELECT iif(e.state='pending','to be sent: ','nobody knows yet what came of it: ')||e.action||' to '||e.destination AS what
               FROM effect_receipts e WHERE e.work_item_id=w.id AND e.state IN ('pending','sending','unknown')
             UNION ALL SELECT 'allowed, and not done yet: '||g.title FROM gates g WHERE g.work_item_id=w.id AND g.status='approved'
               AND g.payload_json->>'$.request_sha256' IS NOT NULL AND NOT EXISTS(SELECT 1 FROM effect_receipts e WHERE e.grant_ref=g.id)
               AND EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.agent_id=g.agent_id AND r.outcome IS NULL))),
           json_array(w.owner_agent_id,w.parent_id,w.project_id,w.lead_named,w.lifecycle,w.trigger_kind,
             (SELECT json_group_array(g.id) FROM (SELECT id FROM standing_grants WHERE scope=w.id AND revoked_at IS NULL ORDER BY id) g),
             (SELECT json_group_array(r.id||'/'||r.attempt_no) FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL),
             (SELECT json_array(count(*),sum(r.attempt_no)) FROM runs r WHERE r.task_id=w.id),
             (SELECT json_group_array(g.id||g.status) FROM (SELECT id,status FROM gates WHERE work_item_id=w.id AND status IN ('pending','approved') ORDER BY id) g),
             (SELECT json_group_array(e.operation_id||e.state) FROM (SELECT operation_id,state FROM effect_receipts
                WHERE work_item_id=w.id AND state IN ('pending','sending','unknown') ORDER BY operation_id) e),
             (SELECT json_group_array(d.id||d.status) FROM (SELECT id,status FROM coordination_duties WHERE work_item_id=w.id
                AND status IN ('watching_batch','awaiting_fulfillment','escalated') ORDER BY id) d))
         FROM (SELECT id,max(goes) AS goes,min(deep) AS deep FROM down GROUP BY id) down JOIN work_items w ON w.id=down.id
         WHERE w.lifecycle IN ('open','completing','parked') AND w.cancel_at IS NULL
         ORDER BY down.deep,w.id",
    )?;
    let all: Vec<(HandedOver, bool, String)> = query
        .query_map((id, json!(also).to_string()), |r| {
            let one = HandedOver {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                project_id: r.get(3)?,
                revision: r.get(4)?,
                session_id: (r.get::<_, Option<String>>(5)?).and_then(|id| session::named(&id)),
                running: r.get(6)?,
                questions: r.get(7)?,
                check: r.get(9)?,
                duties: r.get(10)?,
                actions: serde_json::from_str(&r.get::<_, String>(11)?).unwrap_or_default(),
            };
            Ok((one, r.get(8)?, r.get(12)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let goes = |of: &String| (all.iter()).any(|(one, goes, _)| *goes && one.id == *of);
    let own = "SELECT 1 FROM work_items WHERE id=? AND lead_named=1 AND execution_mode<>'wake_bot'";
    for one in &also {
        if one == id || !goes(one) || !db.prepare_cached(own)?.exists([one])? {
            return Err(StoreError::CannotRun(
                "one of the parts to go along has no Bot of its own, is closed, or stands below one that stays",
            ));
        }
    }
    // It has to look at all of it in the end, also at what others did.
    let mut needed = scope::of_work(db, id)?;
    for (one, goes, _) in &all {
        match (goes, &one.project_id) {
            (true, Some(project)) if !bots::allows(db, &bot, project)? => {
                return Err(StoreError::CannotRun(
                    "the Bot does not work in every project of what goes over; `sei bot set <bot> --bind <project-id>` changes \
                     that, or name another Bot for that part first",
                ));
            }
            (true, _) => {}
            (false, _) => needed.append(&mut scope::of_work(db, &one.id)?),
        }
    }
    for project in &needed {
        if !scope::reads(db, &bot, project)? {
            return Err(StoreError::CannotRun(
                "the Bot cannot read what a part that stays with another Bot hands in, so it could not tell whether all of it is \
                 done; `sei bot set <bot> --reads <project-id>` lets it read just that",
            ));
        }
    }
    let (mut moves, mut stays, mut what) = (Vec::new(), Vec::new(), Vec::new());
    let mut rules = BTreeMap::new();
    if !named || from.as_ref() != Some(&bot) || !also.is_empty() {
        for (one, goes, state) in all {
            match goes {
                true => {
                    let its = automations::of_work(db, &one.id)?;
                    let cards: Vec<_> = its
                        .iter()
                        .map(|(_, _, gate, lead_of)| (gate, lead_of))
                        .collect();
                    what.push(json!([one.id, one.revision, one.session_id, state, cards]));
                    let its = its.into_iter();
                    rules.extend(its.map(|(rule, looks, _, of)| (rule.id, (rule, looks, of))));
                    moves.push(one);
                }
                false => stays.push(one.id),
            }
        }
    }
    let rules = rules.into_values().map(|(mut rule, looks, of)| {
        rule.ends = of.is_some_and(|of| moves.iter().any(|one| one.id == of));
        // Whoever leads looks. Anything else stays with the Bot that it names, also once approved again.
        if rule.ends && looks {
            rule.bot_id = to;
        }
        rule
    });
    let rules = rules.collect();
    // What it goes on with counts too.
    let on: String = db.query_row(
        "SELECT coalesce(model_config_json,'') FROM agents WHERE id=?",
        [&bot],
        |r| r.get(0),
    )?;
    let mut seen = canonical_content_sha256(&json!([from, bot, on, what, stays, also]))?;
    seen.truncate(12);
    Ok(HandOver {
        from: (from.map(|id| id.parse()).transpose()).map_err(|_| StoreError::Reconcile)?,
        to,
        moves,
        stays,
        rules,
        seen,
    })
}

pub(super) fn hand_over(
    tx: &Transaction<'_>,
    id: &str,
    to: AgentId,
    seen: &str,
    also: &[WorkItemId],
) -> Result<()> {
    let plan = plan(tx, id, to, also)?;
    // It was done, and the answer got lost.
    if plan.moves.is_empty() {
        return Ok(());
    }
    if plan.seen != seen {
        return Err(StoreError::CannotRun(
            "this has changed since you looked at it; look again at what goes over",
        ));
    }
    let to = to.to_string();
    let also = json!(also).to_string();
    // From above to below, so that what follows finds its new lead there.
    for one in &plan.moves {
        // What came back to the one before and is not settled goes along by itself. The Session stays
        // where it was made.
        tx.execute(
            &format!("UPDATE work_items SET owner_agent_id=?1,updated_at={NOW},
               lead_named=CASE WHEN id=?3 THEN 1 WHEN id IN (SELECT value FROM json_each(?4)) THEN 0 ELSE lead_named END WHERE id=?2"),
            (&to, &one.id, id, &also),
        )?;
        patrols::revoke(tx, &one.id, routes::HANDED)?;
        automations::handed(tx, &one.id)?;
    }
    duties::changed(tx, id, "which Bot leads it")
}

/// What goes on without an end does not keep that open which it is a part of. It stands by itself from
/// now on, and stays the same work: its checks, what they saw last and what was turned down go on.
pub(super) fn alone(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let ongoing = format!("NOT (w.kind='goal' AND {})", graph::ONGOING);
    let stopped = graph::over_is("(p.estop_at IS NOT NULL OR p.lifecycle='parked')");
    let limited = format!(
        "w.budget_json IS NULL AND {}",
        graph::over_is("p.budget_json IS NOT NULL")
    );
    let reasons = [
        (
            "w.lifecycle<>'open' OR w.cancel_at IS NOT NULL",
            "it is closed",
        ),
        (
            ongoing.as_str(),
            "only a Goal without an end can go on by itself; `sei tasks edit --ongoing on` makes it one",
        ),
        ("w.parent_id IS NULL", "it stands by itself already"),
        (
            "w.owner_agent_id IS NULL",
            "no Bot leads it, so nobody would go on with it; `sei tasks lead` names one",
        ),
        (
            stopped.as_str(),
            "what it is a part of is stopped or set aside, and by itself it would go on; let that go on first",
        ),
        (
            limited.as_str(),
            "what it is a part of has a budget, which would hold for it no longer; give it one of its own first, with \
          `sei tasks update --budget-usd`",
        ),
    ];
    if let Some(why) = super::runs::against(tx, id, &reasons)? {
        return Err(StoreError::CannotRun(why));
    }
    let closed = graph::over_is("p.visibility<>'project_shared'");
    if super::runs::against(tx, id, &[(&closed, "")])?.is_some() {
        results::set_open(tx, id, false)?;
    }
    let was: String = tx.query_row("SELECT parent_id FROM work_items WHERE id=?", [id], |r| {
        r.get(0)
    })?;
    tx.execute(
        &format!("UPDATE work_items SET parent_id=NULL,goal_id=NULL,lead_named=1,revision=revision+1,updated_at={NOW},
           work_refs_json=json_set(coalesce(work_refs_json,'{{}}'),'$.was_in',?2) WHERE id=?1"),
        (id, &was),
    )?;
    // What it was allowed was allowed as a part of that.
    routes::forget(tx, id, "its Goal stands by itself now", true)?;
    duties::changed(tx, &was, "a Goal in it goes on by itself now")?;
    duties::changed(tx, id, "it is no part of another Goal any more")
}

impl StorePool {
    pub(super) async fn handing_over(
        &self,
        id: WorkItemId,
        to: AgentId,
        also: Vec<WorkItemId>,
    ) -> StoreResult<HandOver> {
        self.reading(move |db| plan(db, &id.to_string(), to, &also))
            .await
    }
}
