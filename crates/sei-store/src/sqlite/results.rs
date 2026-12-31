//! What Tasks found and delivered, for other work in the same project. It is kept with the Task it
//! came of. Another one sees it only while the user shares it and lets this project's agents read;
//! the search index only suggests what may match, and every answer is made from the rows here.
use super::{
    Result, StoreError, StorePool, bots, bots::IN_SCOPE, brief, feed, inputs, project::NOW, scope,
    ways,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{PhysicalSessionId, ProjectId},
    sanitize::canonical_content_sha256,
    store::{
        Cited, FeedCard, HandedIn, LedElsewhere, NewFinding, OwnedResult, PartResult, ResultPage,
        ResultStore, Shared, SharedResult, Sharing, StoreCaller, StoreResult, Within,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Longest title and summary, in bytes.
const TITLE: usize = 200;
const SUMMARY: usize = 2000;
/// Most versions of results that one Task keeps, and most results that one names.
const VERSIONS: usize = 50;
const CITED: usize = 20;
const PAGE: usize = 10;
const TOO_MANY: StoreError = StoreError::CannotRun("name 20 other results at most");
/// Whether a project's agents may read what is shared in it, in the project's `meta_json`.
pub(super) const READ: &str = "coalesce(p.meta_json->>'$.read_results',0)=1";
/// `w` or something above it was made of what somebody outside wrote.
pub(super) const OUTSIDE: &str = "EXISTS(WITH RECURSIVE up(id) AS (SELECT w.id
      UNION SELECT x.parent_id FROM up JOIN work_items x ON x.id=up.id WHERE x.parent_id IS NOT NULL)
    SELECT 1 FROM up JOIN work_items x ON x.id=up.id WHERE x.origin_role<>'owner')";
/// The Session `a` was told something by one that works on what somebody outside wrote.
pub(super) const HEARD: &str = "EXISTS(SELECT 1 FROM agent_queue_items q
    JOIN work_items o ON o.bound_agent_id=replace(q.sender_ref,'/answer','')
    WHERE q.agent_id=a.id AND q.origin_host=1 AND o.origin_role<>'owner')";
/// `w` and all that it is a part of or for are shared, and so is its project `p`.
pub(super) const OPEN: &str = "p.deleted_at IS NULL AND p.default_visibility='project_shared'
    AND NOT EXISTS(WITH RECURSIVE up(id) AS (SELECT w.id
      UNION SELECT coalesce(x.parent_id,x.goal_id) FROM up JOIN work_items x ON x.id=up.id WHERE coalesce(x.parent_id,x.goal_id) IS NOT NULL)
    SELECT 1 FROM up JOIN work_items x ON x.id=up.id WHERE x.visibility<>'project_shared' OR x.origin_role<>'owner')";

/// The user says that what the Task `of` delivered is wrong.
pub(super) fn rejected(of: &str) -> String {
    format!(
        "coalesce((SELECT x.value->>'$.state' FROM json_each({of}.artifacts_json) x
           WHERE x.value->>'$.kind'='report' ORDER BY x.key DESC LIMIT 1),'')='rejected'"
    )
}

/// What was handed in for this Task or Goal, or for what it consists of, and does not count any
/// more, each with why.
pub(super) fn gone(db: &Connection, id: &str) -> Result<Vec<(String, String)>> {
    let mut query = db.prepare_cached(
        "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION
           SELECT w.id FROM work_items w JOIN tree ON w.parent_id=tree.id)
         SELECT x.value->>'$.artifact_id' || '@' || (x.value->>'$.version'),
           concat_ws(' ',nullif(x.value->>'$.state','submitted'),x.value->>'$.gone') FROM tree JOIN work_items w ON w.id=tree.id,
           json_each(w.artifacts_json) x WHERE (x.value->>'$.state'='rejected' OR x.value->>'$.gone' IS NOT NULL) ORDER BY 1",
    )?;
    let gone = query.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut gone = gone.collect::<rusqlite::Result<Vec<_>>>()?;
    gone.extend(inputs::gone(db, id)?);
    gone.sort();
    gone.dedup();
    Ok(gone)
}

const NONE: StoreError = StoreError::CannotRun("there is no such result that you may read");

/// One version of a result. Nothing but its state and who may see it ever changes, until it is
/// erased: then only its name stays, so that no other version is ever taken for it.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    artifact_id: String,
    version: u32,
    kind: String,
    pub title: String,
    pub summary: String,
    digest: String,
    /// `submitted`, `verified` or `rejected`. That it was rejected holds also after it was erased.
    state: String,
    /// `erased`, or `unsure` if it is from before erased versions left their name behind, when a
    /// newer one of it may have been erased.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gone: Option<String>,
    /// The Bot `by` that leads work based on it has reason to think that it is wrong, and `why`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    doubt: Option<Value>,
    /// As it was where it was handed in, so that moving its Task opens nothing.
    visibility: String,
    /// The turn it came of. It goes when anything of that turn is erased.
    turn: String,
    #[serde(default)]
    based_on: Vec<Cited>,
    #[serde(default)]
    disputes: Vec<Cited>,
    /// The notes about the project, by their names, that it speaks against.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    against_notes: Vec<String>,
    /// The Tasks that whoever found it wants to know.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tasks: Vec<String>,
}

/// What a finding is against or for.
#[derive(Default)]
struct Meant {
    against_notes: Vec<String>,
    tasks: Vec<String>,
}

impl Entry {
    pub fn reference(&self) -> String {
        format!("{}@{}", self.artifact_id, self.version)
    }

    fn cited(&self) -> Cited {
        Cited {
            result: self.reference(),
            digest: self.digest.clone(),
        }
    }

    fn stands(&self) -> bool {
        self.gone.is_none() && self.state != "rejected"
    }

    /// What the user reads. What still speaks against its Task comes first.
    fn shown(&self) -> &str {
        match self.gone.as_deref() {
            _ if self.state == "rejected" => "rejected",
            Some("erased") => "erased",
            Some(_) => "unknown",
            None if self.doubt.is_some() => "doubted",
            None => &self.state,
        }
    }

    fn open(&self) -> bool {
        self.visibility == "project_shared" && self.stands()
    }
}

fn parse(kept: Option<String>) -> Result<Vec<Entry>> {
    Ok(kept.map_or(Ok(Vec::new()), |kept| serde_json::from_str(&kept))?)
}

/// The place in the list of what others may see now: the newest version of each result.
pub(super) fn current(entries: &[Entry]) -> impl Iterator<Item = (usize, &Entry)> {
    (entries.iter().enumerate()).filter(|(_, e)| {
        e.open()
            && !(entries.iter()).any(|o| o.artifact_id == e.artifact_id && o.version > e.version)
    })
}

/// What the open Tasks of this Bot handed in so far besides their reports, newest first, with the
/// Task of each.
pub(super) fn found(db: &Connection, bot: &str) -> Result<Vec<(String, (String, String))>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT w.id,w.artifacts_json FROM work_items w WHERE w.owner_agent_id=? AND w.lifecycle='open'
           AND w.artifacts_json IS NOT NULL AND NOT {OUTSIDE}"
    ))?;
    let hidden = ways::hidden(db, "")?;
    let rows = query.query_map([bot], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
    let mut found = Vec::new();
    for row in rows {
        let (task, kept) = row?;
        if hidden.contains(&task) {
            continue;
        }
        let all = parse(kept)?;
        let newer = |e: &Entry| {
            (all.iter()).any(|o| o.artifact_id == e.artifact_id && o.version > e.version)
        };
        let its = (all.iter().rev()).filter(|e| e.kind == "finding" && e.stands() && !newer(e));
        found.extend(its.map(|e| {
            let title = match e.against_notes.is_empty() {
                true => e.title.clone(),
                false => format!("Corrects {}: {}", e.against_notes.join(", "), e.title),
            };
            (task.clone(), (e.reference(), title))
        }));
    }
    Ok(found)
}

/// Most parts, and most results of one, that a Bot is shown of what others lead.
const PARTS: usize = 50;

/// What is a part of a Goal of the Bot but has another lead. It sees what these handed in, where it
/// works or may read just that, and nothing of any other project, not even that there is something. What a
/// result says it sees where it works itself, or where the user shares it. A context of `within` gets no
/// more than that holds.
pub(super) fn led_elsewhere(
    db: &Connection,
    bot: &str,
    within: &Within,
) -> Result<Vec<LedElsewhere>> {
    let mut query = db.prepare_cached(&format!(
        "WITH RECURSIVE down(goal,id,its) AS (
           SELECT id,id,1 FROM work_items WHERE owner_agent_id=?1 AND kind='goal' AND lifecycle='open' AND plan_status='ready'
           UNION SELECT d.goal,c.id,c.owner_agent_id IS ?1 FROM down d JOIN work_items c ON c.parent_id=d.id WHERE d.its)
         SELECT w.id,min(down.goal),w.kind,iif({OUTSIDE},NULL,w.title),w.project_id,a.slug,w.lifecycle
         FROM down JOIN work_items w ON w.id=down.id LEFT JOIN agents a ON a.id=w.owner_agent_id
         WHERE NOT down.its AND w.plan_status='ready' GROUP BY w.id ORDER BY w.id DESC"
    ))?;
    let parts = query.query_map([bot], |r| {
        Ok(LedElsewhere {
            id: r.get(0)?,
            goal: r.get(1)?,
            kind: r.get(2)?,
            title: r.get(3)?,
            project_id: r.get(4)?,
            lead: r.get(5)?,
            lifecycle: r.get(6)?,
            results: Vec::new(),
        })
    })?;
    let hidden = ways::hidden(db, "")?;
    let sees = |project: &Option<String>| match project {
        Some(project) => scope::sees(db, bot, within, project),
        None => Ok(Some(true)),
    };
    let mut all = Vec::new();
    for part in parts {
        let mut part = part?;
        if hidden.contains(&part.id) || sees(&part.project_id)?.is_none() {
            continue;
        }
        let mut inner = db.prepare_cached(&format!(
            "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT c.id FROM work_items c JOIN tree ON c.parent_id=tree.id)
             SELECT w.id,w.project_id,w.artifacts_json,{OPEN} FROM tree JOIN work_items w ON w.id=tree.id LEFT JOIN projects p ON p.id=w.project_id
             WHERE w.lifecycle='completed' AND w.artifacts_json IS NOT NULL AND NOT {OUTSIDE} ORDER BY w.updated_at DESC,w.id"
        ))?;
        let kept = inner.query_map([&part.id], |r| {
            let open: Option<bool> = r.get(3)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get(2)?,
                open == Some(true),
            ))
        })?;
        for one in kept {
            let (id, project, entries, open): (_, Option<String>, _, _) = one?;
            if part.results.len() == CITED || hidden.contains(&id) {
                continue;
            }
            let Some(all) = sees(&project)? else {
                continue;
            };
            let last = parse(entries)?
                .into_iter()
                .rev()
                .find(|e| e.kind == "report");
            part.results
                .extend(last.filter(Entry::stands).map(|e| PartResult {
                    result: e.reference(),
                    // It is the end of what was said there, which can quote anything of that project.
                    summary: (all || (open && e.open())).then_some(e.summary),
                    title: e.title,
                    project_id: project,
                }));
        }
        all.push(part);
        if all.len() == PARTS {
            break;
        }
    }
    Ok(all)
}

pub(super) struct Holder {
    pub rowid: i64,
    task: String,
    pub project: String,
    pub entries: Vec<Entry>,
}

/// The Tasks whose results may be seen now, in one project or in all.
pub(super) fn holders(db: &Connection, project: Option<&str>) -> Result<Vec<Holder>> {
    // shortcut: reads all results of a project each time; keep a table of them when a project
    // has thousands.
    let mut query = db.prepare_cached(&format!(
        "SELECT w.rowid,w.id,w.project_id,w.artifacts_json FROM work_items w JOIN projects p ON p.id=w.project_id
         WHERE w.artifacts_json IS NOT NULL AND (?1 IS NULL OR w.project_id=?1) AND {OPEN} ORDER BY w.rowid"
    ))?;
    let rows = query.query_map([project], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    rows.map(|row| {
        let (rowid, task, project, kept) = row?;
        let entries = parse(kept)?;
        Ok(Holder {
            rowid,
            task,
            project,
            entries,
        })
    })
    .collect()
}

/// All that may be seen in one project now.
#[derive(Default)]
struct Board {
    /// By result, the newest version with its Task.
    current: BTreeMap<String, (String, Entry)>,
    /// Versions that a newer one took the place of.
    before: BTreeMap<String, (String, Entry)>,
    /// By result, what speaks against it.
    against: BTreeMap<String, Vec<Cited>>,
}

impl Board {
    /// Without those of the Tasks that are `hidden`.
    fn load(db: &Connection, project: &str, hidden: &BTreeSet<String>) -> Result<Self> {
        let mut board = Self::default();
        for holder in holders(db, Some(project))? {
            if hidden.contains(&holder.task) {
                continue;
            }
            let seen: BTreeSet<String> = (current(&holder.entries))
                .map(|(_, e)| e.reference())
                .collect();
            for entry in holder.entries {
                let of = (holder.task.clone(), entry);
                if seen.contains(&of.1.reference()) {
                    board.current.insert(of.1.artifact_id.clone(), of);
                } else if of.1.open() {
                    board.before.insert(of.1.reference(), of);
                }
            }
        }
        // One whose newest version is not to be seen has no older ones either.
        let Self {
            current,
            before,
            against,
        } = &mut board;
        before.retain(|_, (_, e)| current.contains_key(&e.artifact_id));
        for (_, entry) in current.values() {
            for other in &entry.disputes {
                let id = other.result.split('@').next().unwrap_or_default();
                let list = against.entry(id.to_owned()).or_default();
                list.push(entry.cited());
            }
        }
        Ok(board)
    }

    fn find(&self, reference: &str) -> Option<&(String, Entry)> {
        let id = reference.split('@').next().unwrap_or_default();
        (self.current.get(id))
            .filter(|(_, e)| e.reference() == reference)
            .or_else(|| self.before.get(reference))
    }

    fn show(&self, (task, entry): &(String, Entry)) -> SharedResult {
        // What cannot be seen is not named either.
        let seen = |list: &[Cited]| {
            let list = list.iter().filter(|c| self.find(&c.result).is_some());
            list.cloned().collect()
        };
        let newest = self.current.get(&entry.artifact_id).map(|(_, e)| e);
        SharedResult {
            result: entry.reference(),
            task: task.clone(),
            kind: entry.kind.clone(),
            title: entry.title.clone(),
            summary: entry.summary.clone(),
            checked: entry.state == "verified",
            doubted: entry.doubt.is_some(),
            digest: entry.digest.clone(),
            based_on: seen(&entry.based_on),
            disputes: seen(&entry.disputes),
            disputed_by: self
                .against
                .get(&entry.artifact_id)
                .cloned()
                .unwrap_or_default(),
            newer: newest
                .filter(|e| e.version > entry.version)
                .map(Entry::reference),
        }
    }
}

/// The Task whose Session takes this turn, and its project. None for one that holds what somebody
/// outside wrote, or that heard from such a one.
pub(super) fn worker(db: &Connection, turn: &str) -> Result<Option<(String, String)>> {
    let runs = "s.id=a.active_physical_session_id AND s.status='delivering' AND a.status='running'";
    working(db, turn, runs)
}

/// The same for a turn that may be over.
pub(super) fn worked(db: &Connection, turn: &str) -> Result<Option<String>> {
    Ok(working(db, turn, "true")?.map(|(task, _)| task))
}

fn working(db: &Connection, turn: &str, when: &str) -> Result<Option<(String, String)>> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT w.id,w.project_id FROM agents a JOIN physical_sessions s ON s.agent_id=a.id
             JOIN work_items w ON w.bound_agent_id=a.id AND w.project_id IS NOT NULL
             WHERE s.id=? AND {when} AND a.kind='session' AND a.deleted_at IS NULL
               AND NOT {OUTSIDE} AND NOT {HEARD}
             ORDER BY w.active_agent_id IS a.id DESC,w.rowid DESC LIMIT 1"
        ))?
        .query_row([turn], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

/// The project whose shared results this turn may read. `asked` is only a wish.
pub(super) fn readable(
    db: &Connection,
    turn: PhysicalSessionId,
    asked: Option<ProjectId>,
) -> Result<ProjectId> {
    let (turn, asked) = (turn.to_string(), asked.map(|id| id.to_string()));
    let bot: Option<String> = db
        .query_row(
            "SELECT b.id FROM agents b JOIN physical_sessions s ON s.id=b.active_physical_session_id
             WHERE s.id=? AND s.status='delivering' AND b.kind='bot' AND b.status='running'",
            [&turn],
            |r| r.get(0),
        )
        .optional()?;
    let project = match &bot {
        Some(_) if asked.is_none() => {
            return Err(StoreError::CannotRun(
                "name one project; each is searched by itself",
            ));
        }
        Some(_) => asked,
        None => {
            let own = worker(db, &turn)?.map(|(_, project)| project);
            own.filter(|own| asked.as_ref().is_none_or(|asked| asked == own))
        }
    };
    let allowed = db
        .prepare_cached(&format!(
            "SELECT 1 FROM projects p WHERE p.id=?1 AND p.deleted_at IS NULL AND {READ}
             AND (?2 IS NULL OR EXISTS(SELECT 1 FROM agents b WHERE b.id=?2 AND {IN_SCOPE}))"
        ))?
        .exists((&project, &bot))?;
    match project.filter(|_| allowed) {
        Some(project) => Ok(project.parse().map_err(|_| StoreError::Reconcile)?),
        None => Err(StoreError::CannotRun(
            "the user has not let you read shared results there; `sei project results --read on` does that",
        )),
    }
}

fn save(tx: &Transaction<'_>, task: &str, entries: &[Entry]) -> Result<()> {
    let kept = (!entries.is_empty()).then(|| json!(entries).to_string());
    tx.execute(
        &format!("UPDATE work_items SET artifacts_json=?,updated_at={NOW} WHERE id=?"),
        (kept, task),
    )?;
    Ok(())
}

fn load(db: &Connection, task: &str) -> Result<Vec<Entry>> {
    parse(db.query_row(
        "SELECT artifacts_json FROM work_items WHERE id=?",
        [task],
        |r| r.get(0),
    )?)
}

/// Whether what this Task hands in now can be seen by others.
fn is_open(db: &Connection, task: &str) -> Result<bool> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT 1 FROM work_items w JOIN projects p ON p.id=w.project_id WHERE w.id=? AND {OPEN}"
        ))?
        .exists([task])?)
}

fn add(
    tx: &Transaction<'_>,
    task: &str,
    (kind, turn): (&str, &str),
    (title, summary): (&str, &str),
    replaces: Option<&str>,
    [based_on, disputes]: [Vec<Cited>; 2],
    meant: Meant,
) -> Result<Shared> {
    let mut entries = load(tx, task)?;
    let digest = canonical_content_sha256(&json!([title, summary]))?;
    let newest = |id: &str| entries.iter().rev().find(|e| e.artifact_id == id);
    let before = match replaces {
        None => None,
        Some(old) => Some(newest(old.split('@').next().unwrap_or_default()).ok_or(
            StoreError::CannotRun("only this Task's own finding can be replaced by a new version"),
        )?),
    };
    // Asked again after a lost answer, or with nothing new to say.
    let same = |e: &&Entry| {
        e.digest == digest
            && e.stands()
            && e.based_on == based_on
            && e.disputes == disputes
            && e.against_notes == meant.against_notes
            && e.tasks == meant.tasks
    };
    let again = match (before, replaces) {
        (Some(newest), Some(old)) => {
            // Each version is corrected once: what was made of `old` is the version after it.
            let next = (entries.iter()).find(|e| {
                e.artifact_id == newest.artifact_id
                    && format!("{}@{}", e.artifact_id, e.version - 1) == old
            });
            let was = entries.iter().any(|e| e.reference() == old);
            let again = next.or(Some(newest)).filter(|e| was && same(e));
            if again.is_none() {
                corrects(newest, old)?;
            }
            again
        }
        _ => current_any(&entries).filter(|e| e.kind == kind).find(same),
    };
    if let Some(again) = again {
        return Ok(Shared {
            result: again.reference(),
            shared: again.open() && is_open(tx, task)?,
        });
    }
    if entries.len() >= VERSIONS {
        return Err(StoreError::CannotRun(
            "this Task has handed in 50 results already; put the rest in its report",
        ));
    }
    let shared = is_open(tx, task)?;
    let entry = Entry {
        artifact_id: before.map_or_else(
            || format!("art_{}", ulid::Ulid::generate()),
            |e| e.artifact_id.clone(),
        ),
        version: before.map_or(1, |e| e.version + 1),
        kind: kind.into(),
        title: title.into(),
        summary: summary.into(),
        digest,
        state: "submitted".into(),
        gone: None,
        doubt: None,
        visibility: if shared {
            "project_shared"
        } else {
            "restricted"
        }
        .into(),
        turn: turn.into(),
        based_on,
        disputes,
        against_notes: meant.against_notes,
        tasks: meant.tasks,
    };
    let result = entry.reference();
    entries.push(entry);
    save(tx, task, &entries)?;
    Ok(Shared { result, shared })
}

/// Refuse a correction of anything but the newest version, and say which one that is.
fn corrects(newest: &Entry, old: &str) -> Result<()> {
    let is = newest.reference();
    Err(StoreError::Refused(match newest.gone.as_deref() {
        Some("unsure") => {
            "nobody can tell any more whether a newer version of it was erased; hand this in as a \
             finding of its own, without `replaces`"
                .into()
        }
        _ if is == old => return Ok(()),
        Some(_) => format!(
            "{is} came after {old} and was erased, so do not say again what it said; to correct it \
             with something else, name {is} in `replaces`"
        ),
        _ => format!(
            "the newest version is {is}, not {old}; open it, bring both together, and name {is} in \
             `replaces`"
        ),
    }))
}

/// The newest version of each, whoever may see it.
fn current_any(entries: &[Entry]) -> impl Iterator<Item = &Entry> {
    (entries.iter()).filter(|e| {
        !(entries.iter()).any(|o| o.artifact_id == e.artifact_id && o.version > e.version)
    })
}

fn share(tx: &Transaction<'_>, turn: PhysicalSessionId, new: &NewFinding) -> Result<Shared> {
    super::estop::refuse_new(tx, None)?;
    let turn = turn.to_string();
    let (task, project) = worker(tx, &turn)?.ok_or(StoreError::CannotRun(
        "only work on a Task of the user's own can hand in a finding",
    ))?;
    let open = tx
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND lifecycle='open'")?
        .exists([&task])?;
    if !open {
        return Err(StoreError::CannotRun("the Task is closed"));
    }
    let (title, summary) = (new.title.trim(), new.summary.trim());
    if title.is_empty() || summary.is_empty() || title.len() > TITLE || summary.len() > SUMMARY {
        return Err(StoreError::CannotRun(
            "a finding has a title of up to 200 bytes and a summary of up to 2000",
        ));
    }
    let (against, disputes): (Vec<String>, Vec<String>) =
        (new.disputes.iter().cloned()).partition(|name| !name.starts_with("art_"));
    if !against.is_empty() {
        let known = brief::for_turn(tx, &turn)?.unwrap_or_default().notes;
        // Who reads an old note does not know what it is now, so it cannot speak against that.
        if (against.iter()).any(|name| !known.iter().any(|note| note.name() == *name)) {
            return Err(StoreError::CannotRun(
                "there is no such note about the project now; `sei_project_notes` shows those that count",
            ));
        }
    }
    let tasks: BTreeSet<String> = new.tasks.iter().cloned().collect();
    for other in &tasks {
        let same = "SELECT 1 FROM work_items o JOIN work_items w ON w.id=?1 WHERE o.id=?2 AND o.id<>w.id AND o.kind='task' AND o.goal_id=w.goal_id";
        if tasks.len() > PAGE || !tx.prepare_cached(same)?.exists([&task, other])? {
            return Err(StoreError::CannotRun(
                "`for` names up to 10 other Tasks of the same Goal",
            ));
        }
    }
    let cites = !(new.based_on.is_empty() && disputes.is_empty());
    let cited = match cites {
        false => [Vec::new(), Vec::new()],
        true => {
            // What the user lets all that work for its Goal read, it can also build on.
            let goal = match super::talk::for_goal(tx, &task)? {
                Some(of) => between(tx, &of, Some(&task))?,
                None => Vec::new(),
            };
            let of_goal = |result: &str| {
                let mut all = goal.iter().flat_map(|one| &one.entries);
                all.find(|e| e.stands() && e.reference() == result)
            };
            let mut all = new.based_on.iter().chain(&disputes);
            let board = match all.all(|result| of_goal(result).is_some()) {
                true => None,
                false => {
                    readable(tx, turn.parse().map_err(|_| StoreError::Reconcile)?, None)?;
                    Some(Board::load(tx, &project, &ways::hidden(tx, &task)?)?)
                }
            };
            let cite = |results: &[String]| match &board {
                _ if results.len() > CITED => Err(TOO_MANY),
                None => Ok(results
                    .iter()
                    .filter_map(|one| of_goal(one))
                    .map(Entry::cited)
                    .collect()),
                Some(board) => (results.iter())
                    .map(|one| {
                        of_goal(one)
                            .or(board.find(one).map(|(_, e)| e))
                            .map(Entry::cited)
                            .ok_or(NONE)
                    })
                    .collect::<Result<Vec<_>>>(),
            };
            [cite(&new.based_on)?, cite(&disputes)?]
        }
    };
    let replaces = new.replaces.as_deref();
    add(
        tx,
        &task,
        ("finding", &turn),
        (title, summary),
        replaces,
        cited,
        Meant {
            against_notes: against,
            tasks: tasks.into_iter().collect(),
        },
    )
}

/// Where a result came of.
pub(super) struct Its {
    pub task: String,
    pub project: String,
}

/// A Task of the Bot's shows this: the result stands, nobody outside wrote what it is about, and it is
/// against exactly the note `instead` as that is now, if it is to take its place.
pub(super) fn shows(
    db: &Connection,
    bot: &str,
    result: &str,
    instead: Option<&str>,
) -> Result<Its> {
    let none = StoreError::CannotRun(
        "no open or finished Task of yours has that result, or it was rejected, erased or doubted, or \
         somebody outside wrote a part of it, or others still have to find the same by themselves",
    );
    let found: Option<(String, String)> = db
        .prepare_cached(&format!(
            "SELECT w.id,w.project_id FROM work_items w,json_each(w.artifacts_json) e WHERE w.owner_agent_id=?1 AND NOT {OUTSIDE} AND NOT {}
               AND w.project_id IS NOT NULL AND e.value->>'$.artifact_id'||'@'||(e.value->>'$.version')=?2 LIMIT 1",
            super::race::UNDECIDED
        ))?
        .query_row((bot, result), |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((task, project)) = found else {
        return Err(none);
    };
    if ways::hidden(db, "")?.contains(&task) {
        return Err(none);
    }
    let all = load(db, &task)?;
    let entry = all
        .iter()
        .find(|e| e.reference() == result)
        .ok_or(StoreError::Reconcile)?;
    let newer = |o: &Entry| o.artifact_id == entry.artifact_id && o.version > entry.version;
    if !entry.stands() || entry.doubt.is_some() || all.iter().any(newer) {
        return Err(none);
    }
    if let Some(name) = instead
        && !entry.against_notes.iter().any(|other| other == name)
    {
        return Err(StoreError::CannotRun(
            "that result was not made about this note as it is now, so it may be older than the note; \
             check it, or note it beside this one",
        ));
    }
    Ok(Its { task, project })
}

/// The Task that a result is of.
pub(super) fn of_task(db: &Connection, result: &str) -> Result<Option<String>> {
    let id = result.split('@').next().unwrap_or_default();
    Ok(db
        .prepare_cached(
            "SELECT w.id FROM work_items w,json_each(w.artifacts_json) e WHERE e.value->>'$.artifact_id'=? LIMIT 1",
        )?
        .query_row([id], |r| r.get(0))
        .optional()?)
}

/// A Task or Goal is as open as its project when it is made.
pub(super) fn begin(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        "UPDATE work_items SET visibility=coalesce((SELECT default_visibility FROM projects p WHERE p.id=work_items.project_id),'restricted') WHERE id=?",
        [id],
    )?;
    Ok(())
}

/// The Task is completed: the start of what it said last is its report.
pub(super) fn deliver(tx: &Transaction<'_>, task: &str) -> Result<()> {
    type Last = (String, String, String, String);
    let last: Option<Last> = tx
        .query_row(
            &format!(
                "SELECT w.title,w.project_id,e.physical_session_id,e.payload_json->>'$.text' FROM work_items w
                 JOIN runs r ON r.outcome='completed' AND r.id=(SELECT id FROM runs WHERE task_id=w.id ORDER BY admitted_at DESC,id DESC LIMIT 1)
                 JOIN run_attempts t ON t.run_id=r.id AND t.attempt_no=r.attempt_no
                 JOIN timeline_events e ON e.physical_session_id=t.physical_session_id AND e.seq>w.context_reset_seq
                   AND e.kind='message.assistant' AND e.codec=0 AND e.subagent_key IS NULL
                 JOIN agents a ON a.id=e.agent_id
                 WHERE w.id=? AND w.project_id IS NOT NULL AND NOT {OUTSIDE} AND NOT {HEARD} ORDER BY e.seq DESC LIMIT 1"
            ),
            [task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((title, project, turn, text)) = last.filter(|(.., text)| !text.trim().is_empty())
    else {
        return Ok(());
    };
    let named: BTreeSet<String> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || "_@".contains(c)))
        .filter(|word| word.starts_with("art_") && word.contains('@'))
        .map(str::to_owned)
        .collect();
    let mut based_on = Vec::new();
    if !named.is_empty() {
        let board = Board::load(tx, &project, &ways::hidden(tx, task)?)?;
        let found = named.iter().filter_map(|result| board.find(result));
        based_on.extend(found.take(CITED).map(|(_, e)| e.cited()));
    }
    let cut = |text: &str, most: usize| text[..text.floor_char_boundary(most)].trim().to_owned();
    let entries = load(tx, task)?;
    let before =
        (entries.iter().rev()).find(|e| e.kind == "report" && e.gone.as_deref() != Some("unsure"));
    let before = before.map(Entry::reference);
    if entries.len() >= VERSIONS {
        return Ok(());
    }
    let (title, summary) = (cut(&title, TITLE), cut(text.trim(), SUMMARY));
    add(
        tx,
        task,
        ("report", &turn),
        (&title, &summary),
        before.as_deref(),
        [based_on, Vec::new()],
        Meant::default(),
    )?;
    Ok(())
}

/// Something of the turn, or of all turns, was erased, and what was handed in may quote that.
pub(super) fn forget(tx: &Transaction<'_>, agent: &str, turn: Option<&str>) -> Result<()> {
    let tasks: Vec<String> = tx
        .prepare(
            "SELECT id FROM work_items WHERE bound_agent_id=? AND instr(artifacts_json,coalesce(?,''))>0",
        )?
        .query_map((agent, turn), |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for task in tasks {
        let mut entries = load(tx, &task)?;
        for entry in (entries.iter_mut()).filter(|e| turn.is_none_or(|turn| e.turn == turn)) {
            *entry = Entry {
                artifact_id: std::mem::take(&mut entry.artifact_id),
                version: entry.version,
                kind: std::mem::take(&mut entry.kind),
                title: String::new(),
                summary: String::new(),
                digest: String::new(),
                state: match entry.state.as_str() {
                    "rejected" => "rejected".into(),
                    _ => "submitted".into(),
                },
                gone: Some("erased".into()),
                doubt: None,
                visibility: "restricted".into(),
                turn: String::new(),
                based_on: Vec::new(),
                disputes: Vec::new(),
                against_notes: Vec::new(),
                tasks: Vec::new(),
            };
        }
        save(tx, &task, &entries)?;
    }
    Ok(())
}

/// The user says whether others may see what this Task, or the Tasks of this Goal, hand in. What it
/// handed in before follows.
pub(super) fn set_open(tx: &Transaction<'_>, id: &str, on: bool) -> Result<()> {
    let scope = if on { "project_shared" } else { "restricted" };
    tx.execute("UPDATE work_items SET visibility=? WHERE id=?", (scope, id))?;
    let mut entries = load(tx, id)?;
    for entry in &mut entries {
        entry.visibility = scope.into();
    }
    save(tx, id, &entries)
}

/// The user looked at a version and says that it holds, or that the result is wrong altogether.
fn judge(tx: &Transaction<'_>, caller: &StoreCaller, result: &str, holds: bool) -> Result<()> {
    if !matches!(caller, StoreCaller::Host) {
        return Err(StoreError::Forbidden);
    }
    let id = result.split('@').next().unwrap_or_default();
    let task: Option<String> = tx
        .query_row(
            "SELECT w.id FROM work_items w,json_each(w.artifacts_json) e WHERE e.value->>'$.artifact_id'=? LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let gone = || StoreError::CannotRun("there is no such result");
    let task = task.ok_or_else(gone)?;
    let mut entries = load(tx, &task)?;
    if !entries.iter().any(|e| e.reference() == result) {
        return Err(gone());
    }
    // One that work goes by may be an older one.
    let asked = (entries.iter()).find(|e| e.reference() == result && e.doubt.is_some());
    let asked = asked.map(|e| e.version);
    if holds && asked.is_none() && !current_any(&entries).any(|e| e.reference() == result) {
        return Err(StoreError::CannotRun("there is a newer version of it"));
    }
    if !(entries.iter()).any(|e| e.reference() == result && e.gone.is_none()) {
        return Err(StoreError::CannotRun(
            "that version was erased, or a newer one of it may have been",
        ));
    }
    for entry in entries
        .iter_mut()
        .filter(|e| e.artifact_id == id && e.gone.is_none())
    {
        if !holds {
            // Nobody asked about what corrected it since.
            if asked.is_some_and(|asked| entry.version > asked) {
                continue;
            }
            (entry.state, entry.doubt) = ("rejected".into(), None);
            super::told::wrong(tx, &entry.reference())?;
        } else if entry.reference() == result {
            (entry.state, entry.doubt) = ("verified".into(), None);
            super::told::right(tx, result)?;
        }
    }
    save(tx, &task, &entries)
}

/// One version as it is kept, for whoever may see the Task it is of.
pub(super) fn handed(kept: &str) -> Result<HandedIn> {
    let entry: Entry = serde_json::from_str(kept)?;
    Ok(HandedIn {
        result: entry.reference(),
        state: entry.shown().to_owned(),
        summary: entry.summary,
    })
}

/// The newest version of each result of the Task that nothing speaks against.
pub(super) fn sound(db: &Connection, task: &str) -> Result<Vec<String>> {
    let entries = load(db, task)?;
    let newest = |e: &Entry| {
        !(entries.iter()).any(|o| o.artifact_id == e.artifact_id && o.version > e.version)
    };
    let sound = (entries.iter()).filter(|e| e.stands() && e.doubt.is_none() && newest(e));
    Ok(sound.map(Entry::reference).collect())
}

/// This version, with the Task it is of, if it still counts. What came of a stranger's message is
/// no more given to other work by name than it is found there.
fn standing(db: &Connection, project: &str, result: &str) -> Result<Option<(String, Entry)>> {
    let id = result.split('@').next().unwrap_or_default();
    let of: Option<(String, Option<String>)> = db
        .prepare_cached(&format!(
            "SELECT w.id,w.artifacts_json FROM work_items w,json_each(w.artifacts_json) e
             WHERE w.project_id=? AND e.value->>'$.artifact_id'=? AND NOT {OUTSIDE} LIMIT 1"
        ))?
        .query_row([project, id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((task, kept)) = of else {
        return Ok(None);
    };
    let found = (parse(kept)?.into_iter()).find(|e| e.reference() == result && e.stands());
    Ok(found.map(|entry| (task, entry)))
}

/// Where this version is from, and its digest.
pub(super) fn source(
    db: &Connection,
    project: &str,
    result: &str,
) -> Result<Option<(String, String)>> {
    Ok(standing(db, project, result)?.map(|(task, entry)| (task, entry.digest)))
}

/// The title and the summary of this version, if they are still what the digest is of.
pub(super) fn said(
    db: &Connection,
    project: &str,
    result: &str,
    digest: &str,
) -> Result<Option<(String, String)>> {
    let found = standing(db, project, result)?.filter(|(_, entry)| entry.digest == digest);
    Ok(found.map(|(_, entry)| (entry.title, entry.summary)))
}

/// What the Task handed in last, by its last run, as far as work on `reader` may know of it.
pub(super) fn handed_in(db: &Connection, reader: &str, task: &str) -> Result<Option<String>> {
    let entries = load(db, task)?;
    let last = current(&entries).filter(|(_, e)| e.kind == "report").last();
    if let Some((_, last)) = last {
        return Ok(Some(last.reference()));
    }
    let last =
        (entries.iter().rev()).find(|e| e.kind == "report" && e.gone.as_deref() != Some("unsure"));
    let Some(last) = last.map(Entry::reference) else {
        return Ok(None);
    };
    Ok(asked_for(db, reader, &last)?.map(|_| last))
}

/// This version, if `task` had others do the work that it is from. It is theirs to read, whatever
/// the project shares.
fn asked_for(db: &Connection, task: &str, result: &str) -> Result<Option<(String, Entry)>> {
    let mut query =
        db.prepare_cached("SELECT work_item_id FROM delegations WHERE by_work=? ORDER BY rowid")?;
    let others = query.query_map([task], |r| r.get::<_, String>(0))?;
    for other in others {
        let other = other?;
        let mut entries = load(db, &other)?.into_iter();
        if let Some(entry) = entries.find(|e| e.reference() == result && e.stands()) {
            return Ok(Some((other, entry)));
        }
    }
    Ok(None)
}

/// The digest of this version, if work on `task` may read it.
pub(super) fn readable_by(
    db: &Connection,
    task: &str,
    project: &str,
    result: &str,
) -> Result<Option<String>> {
    if let Some((_, entry)) = asked_for(db, task, result)? {
        return Ok(Some(entry.digest));
    }
    if !sharing(db, project)?.read {
        return Ok(None);
    }
    let board = Board::load(db, project, &ways::hidden(db, task)?)?;
    Ok(board.find(result).map(|(_, entry)| entry.digest.clone()))
}

/// What this turn can see there now.
fn seen(db: &Connection, turn: PhysicalSessionId, project: &str) -> Result<Board> {
    let hidden = match worker(db, &turn.to_string())? {
        Some((task, _)) => ways::hidden(db, &task)?,
        None => BTreeSet::new(),
    };
    Board::load(db, project, &hidden)
}

/// Refuse a version that this turn cannot open.
pub(super) fn may_open(
    db: &Connection,
    turn: PhysicalSessionId,
    project: &str,
    result: &str,
) -> Result<()> {
    let id = project.parse().map_err(|_| StoreError::Reconcile)?;
    readable(db, turn, Some(id))?;
    let board = Board::load(db, project, &BTreeSet::new())?;
    board.find(result).map(drop).ok_or(NONE)
}

/// The Bot thinks that this version is wrong, which work that it leads is based on, or does not
/// think so any more. Only the user can say that it holds, or that it is wrong.
fn doubt(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    result: &str,
    why: Option<&str>,
) -> Result<()> {
    let bot = bots::speaking(tx, &turn.to_string())?;
    let of: Option<(String, String)> = tx
        .query_row(
            "SELECT i.from_id,w.project_id FROM work_inputs i JOIN work_items w ON w.id=i.work_item_id
             WHERE i.artifact_id||'@'||i.version=? AND w.owner_agent_id=? AND w.lifecycle<>'archived' LIMIT 1",
            (result, &bot),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (task, project) = of.ok_or(StoreError::CannotRun(
        "no Task that you lead works from exactly that; say what speaks against it in your answer",
    ))?;
    if !bots::allows(tx, &bot, &project)? {
        return Err(StoreError::CannotRun(
            "this Bot does not work in that project",
        ));
    }
    let why = why.map(str::trim);
    if why.is_some_and(|why| why.is_empty() || why.len() > SUMMARY) {
        return Err(StoreError::CannotRun(
            "say in up to 2000 bytes what shows that it is wrong",
        ));
    }
    let mut entries = load(tx, &task)?;
    let entry = (entries.iter_mut()).find(|e| e.reference() == result && e.stands());
    let entry = entry.ok_or(NONE)?;
    let by = (entry.doubt.as_ref()).map(|doubt| doubt["by"].as_str() == Some(&bot));
    match (why, by) {
        // The first one stays, so that the user is asked once.
        (Some(_), Some(_)) | (None, None) => return Ok(()),
        (Some(why), None) => entry.doubt = Some(json!({ "by": bot, "why": why })),
        (None, Some(true)) => entry.doubt = None,
        (None, Some(false)) => {
            return Err(StoreError::CannotRun(
                "another Bot said so; only the user can settle it",
            ));
        }
    }
    save(tx, &task, &entries)
}

/// Results that may be wrong and that work is based on, until the user says which it is.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut query = db.prepare(
        "SELECT s.project_id,e.value,s.updated_at,(SELECT json_group_array(json_object('work_item_id',w.id,'title',w.title))
           FROM work_inputs i JOIN work_items w ON w.id=i.work_item_id AND w.lifecycle<>'archived'
           WHERE i.from_id=s.id AND i.artifact_id=e.value->>'$.artifact_id' AND i.version=e.value->>'$.version')
         FROM work_items s,json_each(s.artifacts_json) e
         WHERE s.artifacts_json IS NOT NULL AND e.value->>'$.doubt' IS NOT NULL",
    )?;
    let rows = query.query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get::<_, String>(1)?,
            r.get(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut cards = Vec::new();
    for row in rows {
        let (project_id, entry, created_at, tasks) = row?;
        let (entry, tasks): (Entry, Value) =
            (serde_json::from_str(&entry)?, serde_json::from_str(&tasks)?);
        let many = tasks.as_array().map_or(0, Vec::len);
        if many == 0 {
            continue;
        }
        let doubt = entry.doubt.clone().unwrap_or_default();
        cards.push(FeedCard {
            card_id: entry.reference(),
            kind: "doubt".into(),
            version: String::new(),
            needs_you: true,
            title: format!(
                "This may be wrong, and work is based on it: {}",
                entry.title
            ),
            project_id,
            work_item_id: None,
            session_id: None,
            lead: doubt["by"].as_str().map(str::to_owned),
            options: vec![
                feed::option("holds", "It holds", None),
                feed::option("wrong", "It is wrong", None),
            ],
            details: json!({ "summary": entry.summary, "reason": doubt["why"], "tasks": tasks }),
            blocks: i64::try_from(many).unwrap_or(i64::MAX),
            created_at,
        });
    }
    Ok(cards)
}

/// All results of a project, for the user, newest first.
fn all(db: &Connection, project: &str) -> Result<Vec<OwnedResult>> {
    let rows: Vec<(String, Option<String>, bool)> = db
        .prepare(&format!(
            "SELECT w.id,w.artifacts_json,{OPEN} FROM work_items w JOIN projects p ON p.id=w.project_id
             WHERE w.project_id=? AND w.artifacts_json IS NOT NULL"
        ))?
        .query_map([project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut all = Vec::new();
    for (task, kept, open) in rows {
        let entries = parse(kept)?;
        let newest: BTreeSet<_> = current_any(&entries).map(Entry::reference).collect();
        for entry in entries {
            let state = entry.shown().to_owned();
            all.push(OwnedResult {
                shared: open && entry.open() && newest.contains(&entry.reference()),
                result: entry.reference(),
                task: task.clone(),
                kind: entry.kind,
                title: entry.title,
                summary: entry.summary,
                state,
            });
        }
    }
    all.sort_by(|a, b| b.result.cmp(&a.result));
    Ok(all)
}

/// Exactly this version. What a Task handed in itself it can always read, to correct it, and so it
/// can what it had others do.
fn one(
    db: &Connection,
    turn: PhysicalSessionId,
    project: Option<ProjectId>,
    result: &str,
) -> Result<SharedResult> {
    let shared = readable(db, turn, project)
        .and_then(|project| seen(db, turn, &project.to_string()))
        .and_then(|board| {
            board
                .find(result)
                .map(|found| board.show(found))
                .ok_or(NONE)
        });
    let Err(refused) = shared else {
        return shared;
    };
    let Some((task, _)) = worker(db, &turn.to_string())? else {
        return Err(refused);
    };
    let own = load(db, &task)?;
    let own = (own.into_iter()).find(|e| e.reference() == result && e.state != "erased");
    let found = match own {
        Some(own) => Some((task, own)),
        None => asked_for(db, &task, result)?,
    };
    // It names no other result, because those may not be read here.
    found
        .map(|found| Board::default().show(&found))
        .ok_or(refused)
}

fn sharing(db: &Connection, project: &str) -> Result<Sharing> {
    db.query_row(
        &format!(
            "SELECT default_visibility='project_shared',{READ} FROM projects p WHERE id=? AND deleted_at IS NULL"
        ),
        [project],
        |r| {
            Ok(Sharing {
                share: r.get(0)?,
                read: r.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or(StoreError::Conflict)
}

fn page(
    db: &Connection,
    turn: PhysicalSessionId,
    project: &str,
    candidates: &BTreeSet<String>,
    after: Option<&str>,
) -> Result<ResultPage> {
    let board = seen(db, turn, project)?;
    let after = after.map(|after| after.split('@').next().unwrap_or_default());
    // The newest first. An ID says when it was made, so a page ends at a place, not at a row that
    // may be gone or hidden by now.
    let mut found = (board.current.iter().rev())
        .filter(|(id, of)| {
            after.is_none_or(|after| id.as_str() < after) && candidates.contains(&of.1.reference())
        })
        .map(|(_, of)| board.show(of));
    let items = found.by_ref().take(PAGE).collect();
    Ok(ResultPage {
        items,
        has_more: found.next().is_some(),
    })
}

/// Because of what one agent may read results of others: all that work for the Goal, or the shared
/// ones of one other project.
#[derive(Clone)]
pub(super) struct Between {
    pub goal: Option<String>,
    pub grant: String,
    pub project: Option<String>,
}

/// The Tasks with what they handed in, without those that nobody on `reader` is to know yet.
// shortcut: reads all results of a Goal each time, as `holders` does of a project.
fn between(db: &Connection, of: &Between, reader: Option<&str>) -> Result<Vec<Holder>> {
    let mut all = match (&of.goal, &of.project) {
        (Some(goal), _) => {
            let mut query = db.prepare_cached(&format!(
                "SELECT w.rowid,w.id,w.project_id,w.artifacts_json FROM work_items w JOIN talk_grants g ON g.id=?2
                 WHERE w.goal_id=?1 AND w.kind='task' AND w.plan_status='ready' AND w.artifacts_json IS NOT NULL
                   AND w.project_id IN (SELECT value FROM json_each(g.projects_json)) AND NOT {OUTSIDE} ORDER BY w.rowid"
            ))?;
            let rows = query.query_map([goal, &of.grant], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            rows.map(|row| {
                let (rowid, task, project, kept) = row?;
                Ok(Holder {
                    rowid,
                    task,
                    project,
                    entries: parse(kept)?,
                })
            })
            .collect::<Result<Vec<_>>>()?
        }
        // What its own agents may not read, no other project's may.
        (None, Some(project)) if sharing(db, project)?.read => {
            let mut all = holders(db, Some(project))?;
            for one in &mut all {
                one.entries.retain(|e| e.visibility == "project_shared");
            }
            all
        }
        _ => Vec::new(),
    };
    let hidden = ways::hidden(db, reader.unwrap_or_default())?;
    all.retain(|one| !hidden.contains(&one.task));
    Ok(all)
}

/// This version in full, with its project, if it counts and `reader` may know it.
pub(super) fn told(
    db: &Connection,
    of: &Between,
    result: &str,
    reader: Option<&str>,
) -> Result<Option<(String, Value)>> {
    for one in between(db, of, reader)? {
        let Some(entry) = (one.entries.iter()).find(|e| e.reference() == result && e.stands())
        else {
            continue;
        };
        let newer = current_any(&one.entries)
            .find(|e| e.artifact_id == entry.artifact_id && e.version > entry.version);
        let mut shown = told_as(&one.task, entry);
        if let Some(newer) = newer {
            shown["newer"] = json!(newer.reference());
        }
        return Ok(Some((one.project, shown)));
    }
    Ok(None)
}

fn told_as(task: &str, entry: &Entry) -> Value {
    json!({ "result": entry.reference(), "task": task, "kind": entry.kind, "title": entry.title, "summary": entry.summary,
        "checked": entry.state == "verified", "doubted": entry.doubt.is_some() })
}

/// All that an answer to somebody who works on `asker` may be made from, newest first.
pub(super) fn for_answer(db: &Connection, of: &Between, asker: Option<&str>) -> Result<Vec<Value>> {
    let mut all = Vec::new();
    for one in between(db, of, asker)?.iter().rev() {
        let its = current_any(&one.entries).filter(|e| e.stands());
        all.extend(its.map(|e| told_as(&one.task, e)));
    }
    Ok(all)
}

/// Whose work a result came of.
pub(super) fn by(db: &Connection, result: &str) -> Result<Option<String>> {
    let Some(task) = of_task(db, result)? else {
        return Ok(None);
    };
    Ok(db.query_row(
        "SELECT bound_agent_id FROM work_items WHERE id=?",
        [task],
        |r| r.get(0),
    )?)
}

/// A result of others that somebody who works on a Task has to know of, and why.
#[derive(Serialize)]
pub(super) struct Concerns {
    result: String,
    task: String,
    title: String,
    why: String,
    checked: bool,
    #[serde(skip)]
    gone: bool,
}

impl Concerns {
    /// What was told once is not told again, but for that it does not count any more.
    pub fn key(&self) -> String {
        match self.gone {
            true => format!("{}/gone", self.result),
            false => self.result.clone(),
        }
    }
}

/// What others in this Goal handed in that somebody named for `work`, or that bears on what `work`
/// builds on.
pub(super) fn concerning(
    db: &Connection,
    of: &Between,
    work: &str,
    seen: &BTreeSet<String>,
) -> Result<Vec<Concerns>> {
    let own = load(db, work)?;
    let mut uses: BTreeSet<String> = db
        .prepare_cached("SELECT artifact_id||'@'||version FROM work_inputs WHERE work_item_id=?")?
        .query_map([work], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let made = own.iter().filter(|e| e.stands());
    uses.extend(made.flat_map(|e| e.based_on.iter().map(|c| c.result.clone())));
    let id = |result: &str| result.split('@').next().unwrap_or_default().to_owned();
    let mine = |result: &str| own.iter().any(|e| e.artifact_id == id(result));
    let mut all = Vec::new();
    for one in between(db, of, Some(work))? {
        if one.task == work {
            continue;
        }
        for entry in current_any(&one.entries) {
            let result = entry.reference();
            let version = |used: &String| {
                (used.split_once('@'))
                    .filter(|(of, _)| *of == entry.artifact_id)
                    .and_then(|(_, version)| version.parse::<u32>().ok())
            };
            let used = uses.iter().filter_map(version).max();
            let against = (entry.disputes.iter())
                .find(|c| mine(&c.result) || uses.iter().any(|used| id(used) == id(&c.result)));
            let gone = !entry.stands();
            let why = match () {
                () if gone && used == Some(entry.version) => {
                    format!("it is {} now, and you build on it", entry.shown())
                }
                () if gone && seen.contains(&result) => {
                    format!("it is {} now, and you were told of it", entry.shown())
                }
                () if gone => continue,
                () if against.is_some() => format!(
                    "it speaks against {}",
                    against.map(|c| c.result.as_str()).unwrap_or_default()
                ),
                () if used.is_some_and(|used| used < entry.version) => {
                    "it is newer than the version that you build on".into()
                }
                () if entry.tasks.iter().any(|task| task == work) => "it was named for you".into(),
                () => continue,
            };
            let one = Concerns {
                result,
                task: one.task.clone(),
                title: entry.title.clone(),
                why,
                checked: entry.state == "verified",
                gone,
            };
            if !seen.contains(&one.key()) {
                all.push(one);
            }
        }
    }
    Ok(all)
}

impl StorePool {
    pub(super) async fn doubted(
        &self,
        turn: PhysicalSessionId,
        result: String,
        why: Option<String>,
    ) -> StoreResult<()> {
        self.queued(move |tx| doubt(tx, turn, &result, why.as_deref()))
            .await
    }
}

impl ResultStore for StorePool {
    async fn share_finding(
        &self,
        turn: PhysicalSessionId,
        new: &NewFinding,
    ) -> StoreResult<Shared> {
        let new = new.clone();
        self.queued(move |tx| share(tx, turn, &new)).await
    }

    async fn readable_results(
        &self,
        turn: PhysicalSessionId,
        project: Option<ProjectId>,
    ) -> StoreResult<ProjectId> {
        self.reading(move |db| readable(db, turn, project)).await
    }

    async fn shared_results(
        &self,
        turn: PhysicalSessionId,
        project: Option<ProjectId>,
        candidates: Vec<String>,
        after: Option<String>,
    ) -> StoreResult<ResultPage> {
        self.reading(move |db| {
            let project = readable(db, turn, project)?.to_string();
            page(
                db,
                turn,
                &project,
                &candidates.into_iter().collect(),
                after.as_deref(),
            )
        })
        .await
    }

    async fn shared_result(
        &self,
        turn: PhysicalSessionId,
        project: Option<ProjectId>,
        result: String,
    ) -> StoreResult<SharedResult> {
        self.reading(move |db| one(db, turn, project, &result))
            .await
    }

    async fn results(&self, project: ProjectId) -> StoreResult<Vec<OwnedResult>> {
        self.reading(move |db| all(db, &project.to_string())).await
    }

    async fn judge_result(
        &self,
        caller: &StoreCaller,
        result: &str,
        holds: bool,
    ) -> StoreResult<()> {
        let (caller, result) = (caller.clone(), result.to_owned());
        self.queued(move |tx| judge(tx, &caller, &result, holds))
            .await
    }

    async fn sharing(&self, project: ProjectId) -> StoreResult<Sharing> {
        self.reading(move |db| sharing(db, &project.to_string()))
            .await
    }

    async fn set_sharing(
        &self,
        caller: &StoreCaller,
        project: ProjectId,
        (share, read): (Option<bool>, Option<bool>),
    ) -> StoreResult<Sharing> {
        let caller = caller.clone();
        self.queued(move |tx| {
            super::project::authorize(tx, &caller)?;
            let project = project.to_string();
            tx.execute(
                &format!("UPDATE projects SET default_visibility=CASE ?1 WHEN 1 THEN 'project_shared' WHEN 0 THEN 'restricted' ELSE default_visibility END,
                   meta_json=iif(?2 IS NULL,meta_json,json_set(coalesce(meta_json,'{{}}'),'$.read_results',?2)),updated_at={NOW} WHERE id=?3 AND deleted_at IS NULL"),
                (share, read, &project),
            )?;
            sharing(tx, &project)
        })
        .await
    }
}
