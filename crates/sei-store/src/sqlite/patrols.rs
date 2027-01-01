//! Checks that belong to a Goal. A check delivers nothing and has no runs. At its times somebody
//! looks whether there is something to do: the Bot that leads the Goal, or, where the user named
//! what to read, models without any tool, since others write there. All that comes of it is
//! suggested. One round at a time, which is a duty of the lead.
use super::{
    Result, StoreError, StorePool, bots, duties, estop, feed, graph,
    project::{NOW, new_id},
    routes,
    runs::against,
    schedule::{self, STOPPED},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{DeviceId, WorkItemId},
    policy::OutboundGrant,
    sanitize::canonical_content_sha256,
    store::{
        CheckCounts, CheckRecord, CheckStore, CheckView, FeedCard, Finding, Lane, LastRound,
        Noticed, Round, RoundEnd, StoreResult, Subject, Timing,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

/// Most places that one check reads.
const READS: usize = 8;
/// Longest a check may have its suggestions start without being asked.
const MOST_DAYS: u32 = 90;
/// Most Tasks of the Goal that a round is told of, the latest ones.
const KNOWN: usize = 50;
/// After so many failures in a row nobody looks any more until a person asks for it.
const FAILURES: u32 = 5;
/// After so many of its suggestions in a row that the user said no to, a check makes no more; after
/// so many good ones the user is asked whether they start by themselves; and after so many of those
/// that turned out wrong, each is asked about again.
// shortcut: all three are guesses; measure them in real use before they are changed.
const REFUSED: u32 = 5;
const GOOD: u32 = 5;
const WRONG: u32 = 3;
/// A suggestion that nobody did anything about for so long gives up its place.
// shortcut: a guess, as well.
const STALE: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now','-14 days')";
/// How many earlier records are kept.
const BEFORE: usize = 10;
pub(super) const QUIET: &str = "the user turned down what this check suggested several times in a row, so it suggests nothing for now. Say \
    in your answer what you found; if harm is done before the user reads that, ask them with sei_report_conflict";
const OPEN: &str =
    "duty_kind='patrol' AND status IN ('watching_batch','awaiting_fulfillment','escalated')";

/// As `work_refs_json` keeps it.
#[derive(Default, Serialize, Deserialize)]
struct Sources {
    read: Vec<OutboundGrant>,
    /// The digest of what was there when a round last dealt with it.
    #[serde(default)]
    seen: BTreeMap<String, String>,
    /// So many rounds in a row failed. Neither a new time nor another text starts this over.
    #[serde(default)]
    failed: u32,
    #[serde(default)]
    why: Option<String>,
    #[serde(default)]
    record: Record,
    /// The Goals that it watched for before. What it suggested there counts as suggested.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    was_in: Vec<String>,
}

/// How its suggestions fared, for as long as it says the same.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    since: Option<String>,
    /// So many in a row.
    refused: u32,
    good: u32,
    wrong: u32,
    quiet: bool,
    /// What it suggests was allowed to start by itself, and Sei asks again.
    back: bool,
    /// The user knows of these.
    told: bool,
    no_offer: bool,
    before: Vec<CheckCounts>,
}

/// What became of a suggestion.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    Approved,
    Refused,
    Good,
    Wrong,
}

fn sources(db: &Connection, check: &str) -> Result<Sources> {
    let kept: Option<String> = db.query_row(
        "SELECT work_refs_json FROM work_items WHERE id=?",
        [check],
        |r| r.get(0),
    )?;
    Ok(match kept {
        Some(kept) => serde_json::from_str(&kept)?,
        None => Sources::default(),
    })
}

/// Make the new Task `id` a check.
pub(super) fn create(tx: &Transaction<'_>, id: &str, read: &[OutboundGrant]) -> Result<()> {
    if read.len() > READS {
        return Err(StoreError::CannotRun("a check reads from 8 places at most"));
    }
    let kept = Sources {
        read: read.to_vec(),
        ..Sources::default()
    };
    keep(tx, id, &kept)
}

fn keep(tx: &Transaction<'_>, check: &str, kept: &Sources) -> Result<()> {
    tx.execute(
        "UPDATE work_items SET work_refs_json=? WHERE id=?",
        (serde_json::to_string(kept)?, check),
    )?;
    Ok(())
}

/// Why nobody looks now, if so.
pub(super) fn hinders(db: &Connection, check: &str) -> Result<Option<&'static str>> {
    let used_up = format!(
        "EXISTS({} SELECT 1 FROM up JOIN budget_ledgers b ON b.scope_id=up.id WHERE b.scope_kind='work_item' AND b.spent_microusd>=b.limit_microusd)",
        super::graph::UP
    );
    against(
        db,
        check,
        &[
            ("w.execution_mode<>'wake_bot'", "this Task is no check"),
            (
                "w.lifecycle<>'open' OR g.lifecycle IS NOT 'open'",
                "the check or its Goal has ended",
            ),
            (
                "NOT EXISTS(SELECT 1 FROM projects p WHERE p.id=w.project_id AND p.deleted_at IS NULL)",
                "the project of the check was removed",
            ),
            (estop::OF_WORK, "an emergency stop is in force"),
            estop::PAUSED,
            (bots::PAUSED.0, bots::PAUSED.1),
            (bots::UNBOUND.0, bots::UNBOUND.1),
            (bots::ROLELESS.0, bots::ROLELESS.1),
            (
                "NOT EXISTS(SELECT 1 FROM agents a WHERE a.id=w.owner_agent_id AND a.deleted_at IS NULL AND a.model_config_json<>'{}')",
                "the check has no Bot that can look; `sei bot set --harness` gives it one",
            ),
            (&used_up, "the budget of the Goal is used up"),
        ],
    )
}

/// Why nobody looks by themselves any more, if so.
pub(super) fn given_up(db: &Connection, check: &str) -> Result<Option<&'static str>> {
    Ok((sources(db, check)?.failed >= FAILURES)
        .then_some("it failed 5 times in a row, so it waits until you have it look again"))
}

/// A look worked, whatever it found.
pub(super) fn works(tx: &Transaction<'_>, check: &str) -> Result<()> {
    let mut kept = sources(tx, check)?;
    (kept.failed, kept.why) = (0, None);
    keep(tx, check, &kept)
}

/// The look `duty`, which the lead took beside its conversation, failed.
pub(super) fn failed(tx: &Transaction<'_>, duty: &str, check: &str, why: &str) -> Result<()> {
    let mut kept = sources(tx, check)?;
    (kept.failed, kept.why) = (kept.failed + 1, Some(why.to_owned()));
    keep(tx, check, &kept)?;
    tx.execute(
        &format!("UPDATE coordination_duties SET status='fulfilled',fulfillment_kind='summary',fulfillment_ref=?,deadline_at=NULL,left_ms=NULL,updated_at={NOW} WHERE id=?"),
        (json!({ "failed": why }).to_string(), duty),
    )?;
    over(tx, duty)
}

/// Somebody looks now because its time came or something happened.
pub(super) fn begin(tx: &Transaction<'_>, check: &str, why: &str) -> Result<()> {
    match given_up(tx, check)? {
        Some(why) => Err(StoreError::CannotRun(why)),
        None => look(tx, check, why),
    }
}

/// What became of the suggestion `task` counts for each check that came upon it, once.
pub(super) fn fared(tx: &Transaction<'_>, task: &str, fate: Fate) -> Result<()> {
    let checks: Vec<(String, bool)> = tx
        .prepare_cached(
            "SELECT c.id,coalesce(w.work_refs_json->>'$.let'=c.id,0) FROM work_items w JOIN work_items c ON c.goal_id=w.goal_id AND c.execution_mode='wake_bot'
             WHERE w.id=? AND w.parent_id IS w.goal_id AND w.created_at>=coalesce(c.work_refs_json->>'$.record.since','')
               AND EXISTS(SELECT 1 FROM coordination_duties d JOIN json_each(d.members_json) m WHERE d.work_item_id=c.id AND d.duty_kind='patrol' AND m.value=w.id)",
        )?
        .query_map([task], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if checks.is_empty() {
        return Ok(());
    }
    let name = match fate {
        Fate::Approved => "approved",
        Fate::Refused => "refused",
        Fate::Good => "good",
        Fate::Wrong => "wrong",
    };
    let new = tx.execute(
        "UPDATE work_items SET work_refs_json=json_set(coalesce(work_refs_json,'{}'),'$.fared',?2) WHERE id=?1 AND work_refs_json->>'$.fared' IS NOT ?2",
        (task, name),
    )?;
    if new == 0 {
        return Ok(());
    }
    for (check, by_itself) in checks {
        let mut kept = sources(tx, &check)?;
        let record = &mut kept.record;
        match fate {
            Fate::Approved => record.refused = 0,
            Fate::Refused => {
                record.refused += 1;
                record.good = 0;
                if record.refused >= REFUSED && !record.quiet {
                    (record.quiet, record.told) = (true, false);
                }
            }
            Fate::Good => {
                record.good += 1;
                if by_itself {
                    record.wrong = 0;
                }
            }
            Fate::Wrong => {
                record.good = 0;
                record.wrong += u32::from(by_itself);
                if record.wrong >= WRONG {
                    let held = tx.execute(
                        &format!("UPDATE standing_grants SET suspended_at={NOW} WHERE scope=? AND revoked_at IS NULL AND suspended_at IS NULL"),
                        [&check],
                    )?;
                    record.wrong = 0;
                    if held > 0 {
                        (record.back, record.told) = (true, false);
                    }
                }
            }
        }
        keep(tx, &check, &kept)?;
    }
    Ok(())
}

fn counts(db: &Connection, check: &str, since: Option<&str>) -> Result<CheckCounts> {
    Ok(db
        .prepare_cached(
            "SELECT count(*),count(*) FILTER(WHERE w.plan_status NOT IN ('draft','rejected')),count(*) FILTER(WHERE w.plan_status='rejected'),
               count(*) FILTER(WHERE w.lifecycle='completed')
             FROM work_items w WHERE w.goal_id=(SELECT goal_id FROM work_items WHERE id=?1) AND w.created_at>=coalesce(?2,'')
               AND EXISTS(SELECT 1 FROM coordination_duties d JOIN json_each(d.members_json) m WHERE d.work_item_id=?1 AND d.duty_kind='patrol' AND m.value=w.id)",
        )?
        .query_row((check, since), |r| {
            Ok(CheckCounts {
                until: None,
                suggested: r.get(0)?,
                approved: r.get(1)?,
                refused: r.get(2)?,
                accepted: r.get(3)?,
            })
        })?)
}

/// The check looks for something else now. What it may do by itself was permitted for what it
/// looked for until now, and so was its record made. That one stays to be read.
pub(super) fn reworded(tx: &Transaction<'_>, check: &str) -> Result<()> {
    revoke(tx, check, "what it says was changed")?;
    let is = tx
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND execution_mode='wake_bot'")?
        .exists([check])?;
    if !is {
        return Ok(());
    }
    let now: String = tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?;
    let mut kept = sources(tx, check)?;
    let mut before = std::mem::take(&mut kept.record.before);
    let was = counts(tx, check, kept.record.since.as_deref())?;
    if was.suggested > 0 {
        before.insert(
            0,
            CheckCounts {
                until: Some(now.clone()),
                ..was
            },
        );
        before.truncate(BEFORE);
    }
    kept.record = Record {
        since: Some(now),
        before,
        ..Record::default()
    };
    keep(tx, check, &kept)
}

/// The user knows that the check does less by itself now.
pub(super) fn seen(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        "UPDATE work_items SET work_refs_json=json_set(work_refs_json,'$.record.told',json('true'))
         WHERE id=? AND execution_mode='wake_bot' AND work_refs_json->'$.record' IS NOT NULL",
        [id],
    )?;
    Ok(())
}

/// What Sei held back or set aside by itself goes on. Returns whether there was any of that.
pub(super) fn resume(tx: &Transaction<'_>, id: &str) -> Result<bool> {
    let aside: Option<Option<String>> = tx
        .query_row(
            &format!("SELECT goal_id FROM work_items w WHERE id=? AND {ASIDE}"),
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(goal) = aside {
        if let Some(goal) = goal {
            graph::open_goal(tx, &goal)?;
            graph::has_place(tx, &goal, true)?;
        }
        unpark(tx, id)?;
        return Ok(true);
    }
    let is = tx
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND execution_mode='wake_bot' AND lifecycle='open'")?
        .exists([id])?;
    let mut kept = sources(tx, id).ok().filter(|_| is).unwrap_or_default();
    if !kept.record.quiet && !kept.record.back {
        return Ok(false);
    }
    if kept.record.back {
        // One that was withdrawn or has run out meanwhile is only given anew.
        let held: Vec<String> = tx
            .prepare_cached(&format!("SELECT id FROM standing_grants WHERE scope=? AND suspended_at IS NOT NULL AND revoked_at IS NULL AND expires_at>{NOW}"))?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for grant in held {
            estop::restore(tx, &grant, None)?;
        }
    }
    (kept.record.quiet, kept.record.back) = (false, false);
    (kept.record.refused, kept.record.wrong) = (0, 0);
    keep(tx, id, &kept)?;
    Ok(true)
}

const ASIDE: &str = "w.lifecycle='parked' AND w.kind='task' AND w.plan_status='draft'";

/// Whoever does something about a suggestion that was set aside takes it up again.
pub(super) fn unpark(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE work_items AS w SET lifecycle='open',updated_at={NOW} WHERE id=? AND {ASIDE}"
        ),
        [id],
    )?;
    Ok(())
}

/// Suggestions of checks that nobody did anything about give their places to new ones. None that
/// is urgent, or that something waits for.
fn set_aside(tx: &Transaction<'_>, check: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE work_items AS w SET lifecycle='parked',updated_at={NOW} WHERE w.goal_id=(SELECT goal_id FROM work_items WHERE id=?)
               AND w.kind='task' AND w.plan_status='draft' AND w.lifecycle='open' AND w.parent_id IS w.goal_id AND w.cancel_at IS NULL AND w.updated_at<{STALE}
               AND w.work_refs_json->'$.urgent' IS NULL AND NOT EXISTS(SELECT 1 FROM work_item_edges e WHERE e.depends_on_id=w.id)
               AND EXISTS(SELECT 1 FROM work_origins o JOIN work_items c ON c.id=o.ref AND c.execution_mode='wake_bot'
                 WHERE o.work_item_id=w.id AND o.kind='work' AND o.began=1)"
        ),
        [check],
    )?;
    Ok(())
}

/// Somebody looks now. While they still do, they look once more after that.
pub(super) fn look(tx: &Transaction<'_>, check: &str, why: &str) -> Result<()> {
    if let Some(why) = hinders(tx, check)? {
        return Err(StoreError::CannotRun(why));
    }
    set_aside(tx, check)?;
    let busy = tx.execute(
        &format!(
            "UPDATE coordination_duties SET pending_recheck=1 WHERE work_item_id=? AND {OPEN}"
        ),
        [check],
    )?;
    if busy > 0 {
        return Ok(());
    }
    let duty = format!("dty_{}", ulid::Ulid::generate());
    tx.execute(
        &format!("INSERT INTO coordination_duties(id,work_item_id,batch_id,duty_kind,trigger_item_id,trigger_key,lead_agent_id,status,created_at,updated_at)
         SELECT ?1,id,?1,'patrol',id,'patrol/'||?1,owner_agent_id,'watching_batch',{NOW},{NOW} FROM work_items WHERE id=?2"),
        (&duty, check),
    )?;
    match sources(tx, check)?.read.is_empty() {
        true => duties::wake(tx, &duty, why),
        // The daemon reads.
        false => Ok(()),
    }
}

/// A round is over. What came up during it is looked at once, all together.
pub(super) fn over(tx: &Transaction<'_>, duty: &str) -> Result<()> {
    let check: Option<String> = tx
        .query_row(
            "UPDATE coordination_duties SET pending_recheck=0 WHERE id=? AND duty_kind='patrol' AND pending_recheck=1 RETURNING work_item_id",
            [duty],
            |r| r.get(0),
        )
        .optional()?;
    match check.map(|check| begin(tx, &check, "more came up during the last look")) {
        // Then its next time comes.
        None | Some(Err(StoreError::CannotRun(_))) => Ok(()),
        Some(done) => done,
    }
}

/// What a check is there for, and who looks.
struct Check {
    id: String,
    goal: String,
    project: String,
    lead: String,
}

fn of(tx: &Connection, id: &str) -> Result<Check> {
    Ok(tx.query_row(
        "SELECT id,goal_id,project_id,owner_agent_id FROM work_items WHERE id=? AND execution_mode='wake_bot'",
        [id],
        |r| {
            Ok(Check {
                id: r.get(0)?,
                goal: r.get(1)?,
                project: r.get(2)?,
                lead: r.get(3)?,
            })
        },
    )?)
}

/// The check that a Bot's turn is for. If it is for several, `named` says which.
pub(super) fn of_turn(
    tx: &Transaction<'_>,
    lead: &str,
    turn: &str,
    named: Option<WorkItemId>,
) -> Result<Option<(String, String)>> {
    let mut all: Vec<(String, String)> = tx
        .prepare_cached(&format!(
            "SELECT d.id,d.work_item_id FROM coordination_duties d WHERE {} AND d.duty_kind='patrol'",
            duties::OF_TURN
        ))?
        .query_map((lead, turn), |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(named) = named {
        let named = named.to_string();
        all.retain(|(_, check)| *check == named);
        if all.is_empty() {
            return Err(StoreError::CannotRun("you were not woken for that check"));
        }
    }
    match all.len() {
        0 | 1 => Ok(all.pop()),
        _ => Err(StoreError::CannotRun(
            "you were woken for several checks; say with `check` which one this is for",
        )),
    }
}

fn plain(text: &str) -> String {
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    words.join(" ")
}

/// Only what names the same thing, in the same version, with the same to be done, is one piece of
/// work. Anything less may be another one, however alike they sound.
fn fingerprint(goal: &str, check: &Check, subject: &Subject) -> Result<Option<String>> {
    let all = [&subject.object, &subject.version, &subject.action].map(|text| plain(text));
    match all.iter().any(String::is_empty) {
        true => Ok(None),
        false => Ok(Some(canonical_content_sha256(&json!([
            "check",
            goal,
            check.project,
            all
        ]))?)),
    }
}

pub(super) enum Suggested {
    New(String),
    /// It was suggested before, whatever became of it.
    Known(String),
    /// It would be new, but the check suggests nothing now.
    Held,
}

/// Suggest work for the Goal of the check `of_check`, which found it in the round `duty`.
pub(super) fn suggest(
    tx: &Transaction<'_>,
    (duty, of_check): (&str, &str),
    turn: Option<&str>,
    found: &Finding,
) -> Result<Suggested> {
    let check = of(tx, of_check)?;
    graph::open_goal(tx, &check.goal)?;
    let same = match &found.subject {
        Some(subject) => fingerprint(&check.goal, &check, subject)?,
        None => None,
    };
    let mut known: Option<String> = None;
    if let Some(subject) = &found.subject {
        let was_in = sources(tx, of_check)?.was_in;
        for goal in std::iter::once(&check.goal).chain(was_in.iter().rev()) {
            known = tx
                .query_row(
                    "SELECT id FROM work_items WHERE goal_id=? AND work_fingerprint=? ORDER BY created_at DESC,id DESC LIMIT 1",
                    (goal, fingerprint(goal, &check, subject)?),
                    |r| r.get(0),
                )
                .optional()?;
            if known.is_some() {
                break;
            }
        }
    }
    let suggested = match known {
        Some(known) => Suggested::Known(known),
        None if !found.urgent && sources(tx, of_check)?.record.quiet => return Ok(Suggested::Held),
        None => {
            let mut refs = serde_json::Map::new();
            if let Some(subject) = &found.subject {
                refs.insert("subject".into(), json!(subject));
            }
            if found.urgent {
                refs.insert("urgent".into(), json!(true));
            }
            graph::has_place(tx, &check.goal, true)?;
            let id: WorkItemId = new_id("wrk_");
            // A Bot's own turn has only what its user and Sei told it.
            let origin = turn.map_or("unknown", |_| "owner");
            tx.execute(
                &format!("INSERT INTO work_items(id,kind,origin_role,owner_agent_id,lead_named,parent_id,goal_id,project_id,title,objective_md,done_when_md,plan_status,proposed_in,work_fingerprint,work_refs_json,created_at,updated_at)
                 VALUES(?1,'task',?2,?3,(SELECT owner_agent_id FROM work_items WHERE id=?4) IS NOT ?3,?4,?4,?5,?6,?7,?8,'draft',?9,?10,?11,{NOW},{NOW})"),
                (id.to_string(), origin, &check.lead, &check.goal, &check.project, &found.title,
                 &found.objective, &found.done_when, turn, same,
                 (!refs.is_empty()).then(|| json!(refs).to_string())),
            )?;
            super::results::begin(tx, &id.to_string())?;
            super::origins::made_for(tx, &id.to_string(), "work", Some(of_check))?;
            Suggested::New(id.to_string())
        }
    };
    let (Suggested::New(id) | Suggested::Known(id)) = &suggested else {
        return Ok(suggested);
    };
    tx.execute(
        "UPDATE coordination_duties SET members_json=json_insert(coalesce(members_json,'[]'),'$[#]',?1)
         WHERE id=?2 AND NOT EXISTS(SELECT 1 FROM json_each(members_json) WHERE value=?1)",
        (id, duty),
    )?;
    Ok(suggested)
}

/// The last one of the Goal that the user said no to, if it was to do the same to the same thing as
/// the suggestion `id`, in another version.
pub(super) fn refused_before(db: &Connection, id: &str) -> Result<Option<serde_json::Value>> {
    let Some((goal, own)) = db
        .prepare_cached(
            "SELECT goal_id,work_refs_json->'$.subject' FROM work_items
             WHERE id=? AND goal_id IS NOT NULL AND work_refs_json->'$.subject' IS NOT NULL",
        )?
        .query_row([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let own: Subject = serde_json::from_str(&own)?;
    let mut query = db.prepare_cached(
        "SELECT title,updated_at,work_refs_json->'$.subject' FROM work_items
         WHERE goal_id IN (SELECT ?1 UNION SELECT j.value FROM work_items c,json_each(c.work_refs_json,'$.was_in') j
             WHERE c.goal_id=?1 AND c.execution_mode='wake_bot')
           AND id<>?2 AND plan_status='rejected' AND work_refs_json->'$.subject' IS NOT NULL ORDER BY rowid DESC",
    )?;
    let all = query.query_map((goal, id), |r| {
        Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?))
    })?;
    let same = |a: &str, b: &str| plain(a) == plain(b);
    for before in all {
        let (title, at, subject): (String, String, String) = before?;
        let before: Subject = serde_json::from_str(&subject)?;
        if same(&before.object, &own.object) && same(&before.action, &own.action) {
            return Ok(Some(json!({ "title": title, "at": at,
                "version": before.version, "now": own.version })));
        }
    }
    Ok(None)
}

/// The permission by which what this check suggests starts without being asked, as it is now.
fn allowed(db: &Connection, check: &Check) -> Result<Option<String>> {
    let Some(choice) = bots::choice(db, &check.lead)? else {
        return Ok(None);
    };
    let of = (check.lead.as_str(), check.project.as_str());
    Ok(routes::granted(db, of, &check.id, &choice, "1")?.map(|(id, _)| id))
}

/// Approve the new suggestion `id` if that was allowed before it was made. An older one is never
/// asked about here. One that does not say exactly what it is about may be what the user said no
/// to, and so may another version of that.
pub(super) fn approve_new(tx: &Transaction<'_>, check: &str, id: &str) -> Result<bool> {
    let named: bool = tx.query_row(
        "SELECT work_fingerprint IS NOT NULL FROM work_items WHERE id=?",
        [id],
        |r| r.get(0),
    )?;
    let its = of(tx, check)?;
    let Some(grant) = allowed(tx, &its)?.filter(|_| named) else {
        return Ok(false);
    };
    let runs = bots::choice(tx, &its.lead)?;
    if refused_before(tx, id)?.is_some() || !routes::within(tx, id, &its.project, runs.as_ref())? {
        return Ok(false);
    }
    match graph::approve(tx, id) {
        Ok(()) => {
            tx.execute(
                "UPDATE work_items SET work_refs_json=json_set(coalesce(work_refs_json,'{}'),'$.let',?1),granted_by=?3 WHERE id=?2",
                (check, id, grant),
            )?;
            Ok(true)
        }
        // It waits for the user, as any other does.
        Err(StoreError::CannotRun(_) | StoreError::Seals(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn allow(
    tx: &Transaction<'_>,
    id: &str,
    days: Option<u32>,
    device: Option<DeviceId>,
    lanes: &[Lane],
) -> Result<()> {
    let refused = against(
        tx,
        id,
        &[("w.execution_mode<>'wake_bot'", "this Task is no check")],
    )?;
    if let Some(why) = refused {
        return Err(StoreError::CannotRun(why));
    }
    revoke(tx, id, "replaced")?;
    // Whoever answered this once is not asked again.
    let mut kept = sources(tx, id)?;
    kept.record.no_offer = days.is_none();
    (kept.record.back, kept.record.wrong) = (false, 0);
    keep(tx, id, &kept)?;
    let Some(days) = days else { return Ok(()) };
    if let Some(why) = hinders(tx, id)? {
        return Err(StoreError::CannotRun(why));
    }
    estop::refuse_new(tx, None)?;
    if days == 0 || days > MOST_DAYS {
        return Err(StoreError::CannotRun("it holds for 1 to 90 days"));
    }
    let check = of(tx, id)?;
    let choice = bots::choice(tx, &check.lead)?.ok_or(StoreError::Conflict)?;
    let policy =
        json!({ "on": routes::of(tx, lanes, &check.project, std::slice::from_ref(&choice))? });
    let (member, device) = bots::giver(tx, device)?;
    tx.execute(
        &format!("INSERT INTO standing_grants(id,bot_id,project_id,scope,model,grant_kind,policy_json,granted_by_member,granted_by_device,expires_at,created_at)
         VALUES(?,?,?,?,?,'auto_dispatch',?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||?||' days'),{NOW})"),
        (format!("grt_{}", ulid::Ulid::generate()), &check.lead, &check.project, id,
         bots::runs_on(&choice), policy.to_string(), member, device, days),
    )?;
    Ok(())
}

pub(super) fn revoke(tx: &Transaction<'_>, check: &str, why: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE standing_grants SET revoked_at={NOW},revoked_reason=? WHERE scope=? AND revoked_at IS NULL"),
        (why, check),
    )?;
    Ok(())
}

/// Whether a crontab only moved to another time of the same days, as often as before.
fn only_moved(from: &Timing, to: &Timing) -> bool {
    let (Timing::Cron { expr: a, zone: x }, Timing::Cron { expr: b, zone: y }) = (from, to) else {
        return from == to;
    };
    let (a, b): (Vec<_>, Vec<_>) = (
        a.split_whitespace().collect(),
        b.split_whitespace().collect(),
    );
    let once = |field: &str| field.bytes().all(|c| c.is_ascii_digit());
    x == y
        && a.len() == 5
        && b.len() == 5
        && a[2..] == b[2..]
        && (0..2).all(|i| a[i] == b[i] || (once(a[i]) && once(b[i])))
}

/// The times of a check were changed. What it may do by itself was allowed for how it was.
pub(super) fn rescheduled(
    tx: &Transaction<'_>,
    check: &str,
    from: Option<&Timing>,
    to: Option<&Timing>,
) -> Result<()> {
    match (from, to) {
        (Some(from), Some(to)) if only_moved(from, to) => Ok(()),
        _ => revoke(tx, check, "the check was changed"),
    }
}

/// Nobody begins to look any more in the checks `which`. A turn that already does ends as it does.
fn stop(tx: &Transaction<'_>, which: &str, id: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE coordination_duties SET pending_recheck=0 WHERE {OPEN} AND work_item_id IN (SELECT id FROM work_items WHERE {which})"),
        [id],
    )?;
    tx.execute(
        &format!("UPDATE coordination_duties SET status='cancelled',updated_at={NOW} WHERE {OPEN}
         AND NOT (status='awaiting_fulfillment' AND admitted_ref IS NOT NULL) AND work_item_id IN (SELECT id FROM work_items WHERE {which})"),
        [id],
    )?;
    tx.execute(
        &format!("UPDATE work_items SET lifecycle='archived',trigger_kind='none',next_run_at=NULL,event_match_key=NULL,updated_at={NOW}
         WHERE execution_mode='wake_bot' AND lifecycle='open' AND {which}"),
        [id],
    )?;
    Ok(())
}

/// Let the check watch for another Goal from now on. What it saw last, its times and what is still to
/// be looked at go along; what it may start by itself does not. Returns whether it was a check.
pub(super) fn moved(tx: &Transaction<'_>, id: &str, goal: &str) -> Result<bool> {
    let is = tx
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND execution_mode='wake_bot'")?
        .exists([id])?;
    if !is {
        return Ok(false);
    }
    let check = of(tx, id)?;
    if check.goal == goal {
        return Ok(true);
    }
    if let Some(why) = against(tx, id, &[("w.lifecycle<>'open'", "the check has ended")])? {
        return Err(StoreError::CannotRun(why));
    }
    graph::open_goal(tx, goal)?;
    let lead: Option<String> = tx.query_row(
        "SELECT iif(o.owner_agent_id IS ?3,n.owner_agent_id,?3) FROM work_items o,work_items n WHERE o.id=?1 AND n.id=?2 AND n.plan_status='ready'",
        (&check.goal, goal, &check.lead),
        |r| r.get(0),
    ).optional()?.flatten();
    let lead = lead.ok_or(StoreError::CannotRun(
        "that Goal is not approved yet or has no Bot, so nobody would look",
    ))?;
    if !bots::allows(tx, &lead, &check.project)? {
        return Err(StoreError::CannotRun(
            "the Bot of that Goal does not work in the project of this check",
        ));
    }
    graph::leaves(tx, id, goal)?;
    let mut kept = sources(tx, id)?;
    kept.was_in.push(check.goal.clone());
    keep(tx, id, &kept)?;
    revoke(tx, id, "it watches for another Goal")?;
    tx.execute(
        &format!("UPDATE work_items SET goal_id=?2,owner_agent_id=?3,updated_at={NOW} WHERE id=?1"),
        (id, goal, &lead),
    )?;
    duties::changed(
        tx,
        &check.goal,
        "a check of it watches for another Goal now",
    )?;
    duties::changed(tx, goal, "what is watched for it")?;
    Ok(true)
}

/// Give up a check. Returns whether it was one.
pub(super) fn cancel(tx: &Transaction<'_>, id: &str) -> Result<bool> {
    let is = tx
        .prepare("SELECT 1 FROM work_items WHERE id=? AND execution_mode='wake_bot' AND lifecycle='open'")?
        .exists([id])?;
    if is {
        revoke(tx, id, "the check was cancelled")?;
        stop(tx, "id=?", id)?;
    }
    Ok(is)
}

/// Nothing new is begun for the Goal: no check, no suggestion, no next time. What was approved is
/// still carried out.
pub(super) fn end(tx: &Transaction<'_>, goal: &str) -> Result<()> {
    graph::open_goal(tx, goal)?;
    // The Goals in it end with it, the innermost first.
    for inner in ids(
        tx,
        "goal_id=? AND kind='goal' AND lifecycle='open' AND plan_status='ready'",
        goal,
    )? {
        end(tx, &inner)?;
    }
    tx.execute(
        &format!("UPDATE work_items SET lifecycle='completing',updated_at={NOW} WHERE id=?"),
        [goal],
    )?;
    let checks: Vec<String> = ids(tx, "goal_id=? AND execution_mode='wake_bot'", goal)?;
    for check in checks {
        revoke(tx, &check, "the Goal was ended")?;
    }
    stop(tx, "goal_id=?", goal)?;
    let scheduled = "goal_id=? AND trigger_kind<>'none' AND lifecycle='open'";
    // What was set stays on record, and by it the Task is known as one that gets no other run.
    for task in ids(tx, scheduled, goal)? {
        tx.execute(
            &format!("UPDATE work_items SET trigger_kind='none',next_run_at=NULL,updated_at={NOW},
               event_match_key=CASE WHEN event_match_key LIKE 'con_%' THEN NULL ELSE event_match_key END WHERE id=?"),
            [&task],
        )?;
        graph::settle(tx, &task)?;
    }
    Ok(())
}

fn ids(tx: &Transaction<'_>, which: &str, id: &str) -> Result<Vec<String>> {
    let mut query = tx.prepare(&format!(
        "SELECT id FROM work_items WHERE {which} ORDER BY id"
    ))?;
    let ids = query.query_map([id], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// The rounds in which something has to be read.
fn rounds(db: &Connection) -> Result<Vec<Round>> {
    let duties: Vec<(String, String)> = db
        .prepare_cached("SELECT id,work_item_id FROM coordination_duties WHERE duty_kind='patrol' AND status='watching_batch' ORDER BY id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all = Vec::new();
    for (duty_id, id) in duties {
        let check = of(db, &id)?;
        let kept = sources(db, &id)?;
        let (title, objective): (String, Option<String>) = db.query_row(
            "SELECT title,objective_md FROM work_items WHERE id=?",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let known = db
            .prepare_cached(
                "SELECT id,title,CASE WHEN plan_status='ready' THEN lifecycle ELSE plan_status END FROM work_items
                 WHERE parent_id=? ORDER BY created_at DESC,id DESC LIMIT ?",
            )?
            .query_map((&check.goal, KNOWN as i64), |r| {
                Ok([r.get(0)?, r.get(1)?, r.get(2)?])
            })?
            .collect::<rusqlite::Result<_>>()?;
        let parse = || StoreError::Reconcile;
        all.push(Round {
            duty_id,
            check_id: id.parse().map_err(|_| parse())?,
            project_id: check.project.parse().map_err(|_| parse())?,
            lead: check.lead.parse().map_err(|_| parse())?,
            title,
            objective,
            read: kept.read,
            seen: kept.seen,
            known,
            full: match graph::has_place(db, &check.goal, true) {
                Ok(()) => false,
                Err(StoreError::CannotRun(_)) => true,
                Err(e) => return Err(e),
            },
        });
    }
    Ok(all)
}

/// How a round ended whose `duty` the daemon had. Returns what may start now.
fn round_over(
    tx: &Transaction<'_>,
    duty: &str,
    seen: BTreeMap<String, String>,
    end: &RoundEnd,
) -> Result<Vec<WorkItemId>> {
    let check: Option<String> = tx
        .query_row(
            "SELECT work_item_id FROM coordination_duties WHERE id=? AND duty_kind='patrol' AND status='watching_batch'",
            [duty],
            |r| r.get(0),
        )
        .optional()?;
    // It was given up meanwhile.
    let Some(check) = check else {
        return Ok(Vec::new());
    };
    let (mut start, mut left_out, mut failed) = (Vec::new(), 0, None);
    let mut held = Vec::new();
    // All of it is looked at once more: the user may have changed their mind since.
    match (hinders(tx, &check)?, end) {
        (Some(why), _) => failed = Some(why.to_owned()),
        (None, RoundEnd::Failed(why)) => {
            let mut kept = sources(tx, &check)?;
            (kept.failed, kept.why) = (kept.failed + 1, Some(why.clone()));
            keep(tx, &check, &kept)?;
            failed = Some(why.clone());
        }
        (None, RoundEnd::NotNow(why)) => failed = Some(why.clone()),
        (None, RoundEnd::Full) => left_out = 1,
        (None, RoundEnd::Found(found)) => {
            for finding in found {
                match suggest(tx, (duty, &check), None, finding) {
                    Ok(Suggested::New(id)) => {
                        if approve_new(tx, &check, &id)? {
                            start.push(id.parse().map_err(|_| StoreError::Reconcile)?);
                        }
                    }
                    Ok(Suggested::Known(_)) => {}
                    Ok(Suggested::Held) => held.push(&finding.title),
                    Err(StoreError::CannotRun(_)) => left_out += 1,
                    Err(e) => return Err(e),
                }
            }
        }
    }
    if failed.is_none() {
        let mut kept = sources(tx, &check)?;
        (kept.failed, kept.why) = (0, None);
        // Else the next round looks at the same again.
        if left_out == 0 {
            kept.seen = seen;
        }
        keep(tx, &check, &kept)?;
    }
    tx.execute(
        &format!("UPDATE coordination_duties SET status='fulfilled',fulfillment_kind='summary',fulfillment_ref=?,updated_at={NOW} WHERE id=?"),
        (json!({ "left_out": left_out, "failed": failed, "held": held }).to_string(), duty),
    )?;
    over(tx, duty)?;
    Ok(start)
}

pub(super) fn view(db: &Connection, id: &str) -> Result<CheckView> {
    type Row = (String, Option<String>, Option<String>, String, bool);
    let last: Option<Row> = db
        .prepare_cached(
            "SELECT status,members_json,fulfillment_ref,updated_at,pending_recheck FROM coordination_duties
             WHERE work_item_id=? AND duty_kind='patrol' ORDER BY created_at DESC,id DESC LIMIT 1",
        )?
        .query_row([id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let last = last.map(|(status, tasks, how, at, again)| {
        let tasks = tasks.and_then(|t| serde_json::from_str(&t).ok());
        let how: serde_json::Value =
            (how.and_then(|how| serde_json::from_str(&how).ok())).unwrap_or_default();
        LastRound {
            state: match status.as_str() {
                "fulfilled" if how["failed"].is_string() => "failed",
                "fulfilled" => "done",
                "escalated" => "unknown",
                "cancelled" => "given up",
                _ => "looking",
            }
            .into(),
            at,
            tasks: tasks.unwrap_or_default(),
            left_out: how["left_out"].as_u64().unwrap_or_default() as u32,
            held: serde_json::from_value(how["held"].clone()).unwrap_or_default(),
            failed: how["failed"].as_str().map(str::to_owned),
            again,
        }
    });
    let led: bool = db.query_row(
        "SELECT owner_agent_id IS NOT NULL FROM work_items WHERE id=?",
        [id],
        |r| r.get(0),
    )?;
    let Sources { read, record, .. } = sources(db, id)?;
    let starts_until = match led {
        true => allowed(db, &of(db, id)?)?
            .map(|grant| {
                let until = "SELECT expires_at FROM standing_grants WHERE id=?";
                db.query_row(until, [grant], |r| r.get(0))
            })
            .transpose()?,
        false => None,
    };
    Ok(CheckView {
        read,
        last,
        record: CheckRecord {
            now: counts(db, id, record.since.as_deref())?,
            since: record.since,
            before: record.before,
            quiet: record.quiet,
            asks_again: record.back,
            offer: record.good >= GOOD
                && !record.no_offer
                && !record.quiet
                && !record.back
                && starts_until.is_none(),
        },
        starts_until,
    })
}

/// The checks that nobody looks for any more, because they only failed, or whoever set when they
/// look has no access any more.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    // It failed too often, and nobody is looking.
    let given_up = format!(
        "w.work_refs_json->>'$.failed'>={FAILURES} AND NOT EXISTS(SELECT 1 FROM coordination_duties WHERE work_item_id=w.id AND {OPEN})"
    );
    let mut query = db.prepare_cached(&format!(
        "SELECT w.id,w.title,w.project_id,w.owner_agent_id,w.updated_at,w.trigger_config_json,
           CASE WHEN {given_up}
             THEN coalesce(w.work_refs_json->>'$.why','nobody knows why') END
         FROM work_items w JOIN work_items g ON g.id=w.goal_id
         WHERE w.execution_mode='wake_bot' AND g.lifecycle='open' AND {STOPPED}"
    ))?;
    let mut rows = query.query([])?;
    let mut all = Vec::new();
    while let Some(r) = rows.next()? {
        let (id, kept): (String, String) = (r.get(0)?, r.get(5)?);
        let (mut options, was) = schedule::stopped(db, &kept, "Cancel the check")?;
        let mut reason = schedule::WHY.to_owned();
        if let Some(why) = r.get::<_, Option<String>>(6)? {
            options.insert(0, feed::option("look", "Look again now", None));
            reason += &format!(". Before that it failed {FAILURES} times in a row: {why}");
        }
        all.push(FeedCard {
            card_id: id.clone(),
            kind: "stopped".into(),
            version: String::new(),
            needs_you: true,
            title: r.get(1)?,
            project_id: r.get(2)?,
            work_item_id: Some(id),
            session_id: None,
            lead: r.get(3)?,
            options,
            details: json!({ "reason": reason, "schedule": was }),
            blocks: 0,
            created_at: r.get(4)?,
        });
    }
    let mut query = db.prepare_cached(&format!(
        "SELECT w.id,w.title,w.project_id,w.owner_agent_id,w.updated_at,w.work_refs_json->>'$.why' FROM work_items w JOIN work_items g ON g.id=w.goal_id
         WHERE w.execution_mode='wake_bot' AND w.lifecycle='open' AND g.lifecycle='open' AND {given_up} AND NOT {STOPPED}"
    ))?;
    let cards = query.query_map([], |r| {
        let id: String = r.get(0)?;
        let title: String = r.get(1)?;
        Ok(FeedCard {
            card_id: id.clone(),
            kind: "check".into(),
            version: String::new(),
            needs_you: true,
            title: format!("A check failed {FAILURES} times in a row and stopped: {title}"),
            project_id: r.get(2)?,
            work_item_id: Some(id),
            session_id: None,
            lead: r.get(3)?,
            options: vec![
                feed::option("look", "Look again now, and go on if that works", None),
                feed::option("cancel", "Cancel the check", None),
            ],
            details: json!({ "reason": r.get::<_, Option<String>>(5)? }),
            blocks: 0,
            created_at: r.get(4)?,
        })
    })?;
    all.extend(cards.collect::<rusqlite::Result<Vec<_>>>()?);
    let mut query = db.prepare_cached(&format!(
        "SELECT w.id,w.title,w.project_id,w.owner_agent_id,w.updated_at,coalesce(w.work_refs_json->>'$.record.quiet',0),coalesce(w.work_refs_json->>'$.record.back',0)
         FROM work_items w JOIN work_items g ON g.id=w.goal_id
         WHERE w.execution_mode='wake_bot' AND w.lifecycle='open' AND g.lifecycle='open' AND NOT {given_up} AND NOT {STOPPED}
           AND 1 IN (w.work_refs_json->>'$.record.quiet',w.work_refs_json->>'$.record.back') AND w.work_refs_json->>'$.record.told'=0"
    ))?;
    let less = query.query_map([], |r| {
        let (id, title): (String, String) = (r.get(0)?, r.get(1)?);
        let (quiet, back): (bool, bool) = (r.get(5)?, r.get(6)?);
        let mut why = Vec::new();
        if quiet {
            why.push(format!("You turned down {REFUSED} of its suggestions in a row, so it makes no more. It still looks."));
        }
        if back {
            why.push(format!("{WRONG} in a row that it started by itself failed their check, so you are asked about each again."));
        }
        Ok(FeedCard {
            card_id: id.clone(),
            kind: "check".into(),
            version: String::new(),
            needs_you: false,
            title: format!("A check does less by itself now: {title}"),
            project_id: r.get(2)?,
            work_item_id: Some(id),
            session_id: None,
            lead: r.get(3)?,
            options: vec![
                feed::option("seen", "Leave it so", None),
                feed::option("resume", "Let it go on as before", None),
            ],
            details: json!({ "reason": why.join(" ") }),
            blocks: 0,
            created_at: r.get(4)?,
        })
    })?;
    all.extend(less.collect::<rusqlite::Result<Vec<_>>>()?);
    Ok(all)
}

/// How often checks came upon the work that `task` is for.
pub(super) fn noticed(db: &Connection, task: &str) -> Result<Option<Noticed>> {
    let (times, last): (u32, Option<String>) = db
        .prepare_cached(
            "SELECT count(*),max(d.updated_at) FROM work_items w JOIN work_items c ON c.goal_id=w.goal_id AND c.execution_mode='wake_bot'
             JOIN coordination_duties d ON d.work_item_id=c.id AND d.duty_kind='patrol'
             WHERE w.id=? AND EXISTS(SELECT 1 FROM json_each(d.members_json) m WHERE m.value=w.id)",
        )?
        .query_row([task], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(last.map(|last| Noticed { times, last }))
}

impl CheckStore for StorePool {
    async fn rounds(&self) -> StoreResult<Vec<Round>> {
        self.reading(rounds).await
    }

    async fn round_over(
        &self,
        duty: &str,
        seen: BTreeMap<String, String>,
        end: RoundEnd,
    ) -> StoreResult<Vec<WorkItemId>> {
        let duty = duty.to_owned();
        self.queued(move |tx| round_over(tx, &duty, seen, &end))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_time_of_the_same_days_leaves_a_permission_in_force() {
        let cron = |expr: &str, zone: &str| Timing::Cron {
            expr: expr.into(),
            zone: zone.into(),
        };
        let daily = cron("0 9 * * 1-5", "Europe/Paris");
        for (to, kept) in [
            (cron("30 10 * * 1-5", "Europe/Paris"), true),
            (cron("0 9 * * 1-5", "Asia/Tokyo"), false),
            (cron("0 9 * * *", "Europe/Paris"), false),
            (cron("0 9,17 * * 1-5", "Europe/Paris"), false),
            (cron("* 9 * * 1-5", "Europe/Paris"), false),
            (Timing::Every { seconds: 86400 }, false),
        ] {
            assert_eq!(only_moved(&daily, &to), kept, "{to:?}");
        }
        assert!(!only_moved(
            &Timing::Every { seconds: 3600 },
            &Timing::Every { seconds: 7200 }
        ));
    }
}
