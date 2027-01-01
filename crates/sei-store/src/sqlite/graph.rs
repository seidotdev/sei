//! What waits for what: Tasks, their parts, what they depend on, and the places a Goal has.
use super::{
    Result, StoreError, StorePool, budget, duties, effects, evidence, feed, handed, inputs, moving,
    patrols,
    project::NOW,
    queue, race, results, review, routes,
    runs::{self, against},
    session, steps,
};
use rusqlite::{Connection, Transaction};
use sei_types::{
    id::{AgentId, DeviceId, WorkItemId},
    sanitize::canonical_content_sha256,
    store::{CancelProgress, GoalView, Lane, MutualWait, StoreCaller, StoreResult, WorkItemChange},
};
use serde_json::json;
use std::collections::{HashMap, HashSet};

/// Of each, unless the Goal says otherwise.
const LIMIT: i64 = 5;
/// How many ways to approve drafts are tried before nothing is claimed about them.
const TRIES: u32 = 256;
/// A Task or a Goal that is neither delivered nor given up. A patrol delivers nothing.
pub(super) const UNDONE: &str = "w.execution_mode<>'wake_bot' AND w.lifecycle NOT IN ('completed','archived','parked') AND w.plan_status<>'rejected'";

/// It has no end, so nothing can wait for one.
pub(super) const ONGOING: &str = "coalesce(w.plan_artifact_json->>'$.ongoing',0)";

/// It was split up, and only its parts are carried out. A suggestion for it splits nothing up.
pub(super) const SPLIT: &str = "EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id AND c.plan_status NOT IN ('draft','rejected'))";
/// The Goal `w` is made of what is in it. One that nobody split up, and that delivered something when a
/// Goal still ran, is accepted as a Task is.
pub(super) fn groups() -> String {
    format!(
        "(w.kind='goal' AND ({ONGOING} OR {SPLIT} OR coalesce((SELECT r.outcome FROM runs r WHERE r.task_id=w.id
           ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1),'')<>'completed'))"
    )
}
/// What is above `w`, and `w` itself, as `up`. A patrol is under the Goal that it watches.
pub(super) const UP: &str = "WITH RECURSIVE up(id) AS (SELECT w.id UNION SELECT coalesce(x.parent_id,x.goal_id) FROM work_items x JOIN up ON x.id=up.id WHERE coalesce(x.parent_id,x.goal_id) IS NOT NULL)";
/// A Goal above `w` takes nothing new, or is closed.
pub(super) fn above_is(how: &str) -> String {
    over_is(&format!("p.kind='goal' AND {how}"))
}
/// The same of all above it: a Task that was split up can hold for its parts too.
pub(super) fn over_is(how: &str) -> String {
    format!(
        "EXISTS({UP} SELECT 1 FROM up JOIN work_items p ON p.id=up.id WHERE p.id<>w.id AND {how})"
    )
}

/// Who leads `w` if it goes on: what is over keeps whoever led it, also where another Bot leads all else.
pub(super) const LEAD_NOW: &str = "(WITH RECURSIVE up(above,named,lead) AS (SELECT w.parent_id,w.lead_named,w.owner_agent_id
    UNION ALL SELECT p.parent_id,p.lead_named,p.owner_agent_id FROM up JOIN work_items p ON p.id=up.above WHERE up.named=0)
    SELECT lead FROM up WHERE named=1 OR above IS NULL)";

/// A Task that repeats and waits for its next time. It takes no place until then.
const RESTS: &str = "(w.next_run_at IS NOT NULL OR w.trigger_kind='webhook' OR w.trigger_config_json->>'$.stopped' IS NOT NULL) AND w.trigger_kind<>'none' AND w.trigger_kind<>'once' AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL)";

/// Whether its next run finds no place in its Goal.
pub(super) fn no_place() -> String {
    format!(
        "{RESTS} AND g.id IS NOT NULL AND (SELECT count(*) FROM work_items o WHERE o.parent_id=g.id
           AND o.plan_status<>'draft' AND {} AND NOT ({}))>=coalesce(g.max_open,{LIMIT})",
        UNDONE.replace("w.", "o."),
        RESTS.replace("w.", "o."),
    )
}

/// Whether something holds for `task` or anything it is a part of, as `p`.
fn line(task: &str, holds: &str) -> String {
    format!(
        "EXISTS(WITH RECURSIVE up(id) AS (SELECT {task} UNION
           SELECT c.parent_id FROM work_items c JOIN up ON c.id=up.id WHERE c.parent_id IS NOT NULL)
         SELECT 1 FROM up JOIN work_items p ON p.id=up.id WHERE {holds})"
    )
}

/// Whether something `task` needs is not delivered, or is no good after all. What a Task needs, all
/// of its parts need.
pub(super) fn unmet(task: &str) -> String {
    let (rejected, wrong) = (results::rejected("d"), inputs::wrong("d"));
    line(
        task,
        &format!(
            "EXISTS(SELECT 1 FROM work_item_edges e JOIN work_items d ON d.id=e.depends_on_id
               WHERE e.task_id=p.id AND (d.lifecycle<>'completed' OR {rejected} OR {wrong}))"
        ),
    )
}
pub(super) const UNMET: &str = "a Task it depends on is not completed, or the user rejected what it delivered or worked from; `sei results verify` takes that back, and `sei tasks update --not-depends-on` drops it";

/// Whether something `task` needs will never be delivered.
pub(super) fn given_up(task: &str) -> String {
    line(
        task,
        "EXISTS(SELECT 1 FROM work_item_edges e JOIN work_items d ON d.id=e.depends_on_id
           WHERE e.task_id=p.id AND (d.lifecycle='archived' OR (d.plan_status='rejected' AND d.lifecycle<>'completed')))",
    )
}
pub(super) const GIVEN_UP: &str = "a Task it depends on was given up; plan again, or drop it with `sei tasks update --not-depends-on`";

pub(super) fn not_ready(task: &str) -> String {
    line(task, "p.plan_status<>'ready' OR p.blocked_by IS NOT NULL")
}

/// Whether `task` or something it is a part of is being cancelled.
pub(super) fn cancelling(task: &str) -> String {
    line(task, "p.cancel_at IS NOT NULL")
}
pub(super) const CANCELLING: &str =
    "the Task or what it is a part of is being cancelled; `sei tasks cancel` goes on with it";

/// Every undone Task and Goal, and what has to be finished before each. What stands directly in a Goal,
/// or alone, takes the place there for all of its parts: it is the root of these.
struct Plan {
    ids: Vec<String>,
    waits: Vec<Vec<usize>>,
    /// Something it needs was given up, or it has no end.
    never: Vec<bool>,
    root: Vec<usize>,
    /// The Goal around the root, itself a part of another or not.
    over: Vec<Option<usize>>,
    /// Of the root: its Goal, and whether it still waits to be approved.
    goal: Vec<Option<String>>,
    draft: Vec<bool>,
    /// The root waits for its next time, and takes no place.
    rests: Vec<bool>,
    limits: HashMap<String, i64>,
}

/// One way things may go on from here.
#[derive(Clone)]
struct Course {
    done: Vec<bool>,
    admitted: Vec<bool>,
    places: HashMap<String, i64>,
}

impl Plan {
    // shortcut: reads every undone Task of the Space, until one has many thousands of them.
    fn load(db: &Connection) -> Result<Self> {
        type Row = (String, Option<String>, Option<String>, bool, bool, bool);
        let rows: Vec<Row> = db
            .prepare(&format!(
                "SELECT w.id,w.parent_id,w.goal_id,w.plan_status='draft',{} OR {ONGOING},{RESTS} FROM work_items w WHERE {UNDONE} ORDER BY w.id",
                given_up("w.id")
            ))?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let at: HashMap<&str, usize> = (rows.iter().enumerate())
            .map(|(i, row)| (row.0.as_str(), i))
            .collect();
        let find = |id: &str| at.get(id).copied();
        let mut needs = vec![Vec::new(); rows.len()];
        let mut edges = db.prepare("SELECT task_id,depends_on_id FROM work_item_edges")?;
        let mut edges = edges.query([])?;
        while let Some(edge) = edges.next()? {
            let (task, on): (String, String) = (edge.get(0)?, edge.get(1)?);
            if let (Some(task), Some(on)) = (find(&task), find(&on)) {
                needs[task].push(on);
            }
        }
        let parent: Vec<Option<usize>> = (rows.iter())
            .map(|row| row.1.as_deref().and_then(find))
            .collect();
        let mut waits = needs.clone();
        let mut root: Vec<usize> = (0..rows.len()).collect();
        for i in 0..rows.len() {
            // A draft in a Goal is only a suggestion.
            if let Some(parent) = parent[i].filter(|_| rows[i].1 != rows[i].2 || !rows[i].3) {
                waits[parent].push(i);
            }
            let (mut at, mut found) = (i, false);
            loop {
                if !found {
                    root[i] = at;
                    found = rows[at].1 == rows[at].2;
                }
                let Some(up) = parent[at] else { break };
                waits[i].extend(&needs[up]);
                at = up;
            }
        }
        let limits = db
            .prepare(&format!(
                "SELECT id,coalesce(max_open,{LIMIT}) FROM work_items WHERE kind='goal'"
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            over: root.iter().map(|&r| parent[r]).collect(),
            goal: root.iter().map(|&r| rows[r].2.clone()).collect(),
            draft: root.iter().map(|&r| rows[r].3).collect(),
            rests: root.iter().map(|&r| rows[r].5).collect(),
            never: rows.iter().map(|row| row.4).collect(),
            ids: rows.into_iter().map(|row| row.0).collect(),
            waits,
            root,
            limits,
        })
    }

    fn roots(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.ids.len()).filter(|&i| self.root[i] == i)
    }

    fn now(&self) -> Course {
        let mut places = self.limits.clone();
        for root in self.roots().filter(|&r| !self.draft[r] && !self.rests[r]) {
            if let Some(places) = self.goal[root].as_ref().and_then(|g| places.get_mut(g)) {
                *places -= 1;
            }
        }
        Course {
            done: vec![false; self.ids.len()],
            // Without a Goal there is no place to wait for.
            admitted: (0..self.ids.len())
                .map(|i| !self.draft[i] || self.goal[i].is_none())
                .collect(),
            places,
        }
    }

    fn can_finish(&self, course: &Course, i: usize) -> bool {
        let mut up = Some(i);
        while let Some(at) = up {
            if !course.admitted[self.root[at]] {
                return false;
            }
            up = self.over[at];
        }
        !course.done[i] && !self.never[i] && self.waits[i].iter().all(|&w| course.done[w])
    }

    /// `root` approved, if its Goal has a place left.
    fn admit(&self, course: &Course, root: usize) -> Option<Course> {
        let goal = self.goal[root].as_ref()?;
        if course.admitted[root] || course.places.get(goal).is_none_or(|&left| left <= 0) {
            return None;
        }
        let mut next = course.clone();
        next.admitted[root] = true;
        *next.places.get_mut(goal)? -= 1;
        Some(next)
    }

    /// Finish one Task, which leaves its place if it had one.
    fn finish(&self, course: &mut Course, i: usize) {
        course.done[i] = true;
        if let Some(goal) = self.goal[i].as_ref().filter(|_| self.root[i] == i) {
            *course.places.entry(goal.clone()).or_default() += 1;
        }
    }

    /// Finish all that can be, without a decision that could turn out wrong.
    fn go_on(&self, course: &mut Course) {
        loop {
            let mut moved = false;
            for i in 0..self.ids.len() {
                if self.can_finish(course, i) {
                    self.finish(course, i);
                    moved = true;
                }
            }
            for root in self.roots() {
                // One that can be finished at once gives its place back.
                if let Some(mut next) = self.admit(course, root) {
                    while let Some(i) = (0..self.ids.len())
                        .find(|&i| self.root[i] == root && self.can_finish(&next, i))
                    {
                        self.finish(&mut next, i);
                    }
                    if next.done[root] {
                        *course = next;
                        moved = true;
                    }
                }
            }
            if !moved {
                return;
            }
        }
    }

    /// The most that can still be finished, looking no further once `wanted` is.
    fn best(&self, mut course: Course, wanted: &[bool], tries: &mut u32) -> Vec<bool> {
        self.go_on(&mut course);
        let covers = |done: &[bool]| wanted.iter().zip(done).all(|(&w, &d)| d || !w);
        let count = |done: &[bool]| done.iter().filter(|&&d| d).count();
        let mut best = course.done.clone();
        for root in self.roots() {
            if covers(&best) || *tries == 0 {
                break;
            }
            // It helps now only if a part of it can be finished now.
            let next = self.admit(&course, root).filter(|next| {
                (0..self.ids.len()).any(|i| self.root[i] == root && self.can_finish(next, i))
            });
            if let Some(next) = next {
                *tries -= 1;
                let found = self.best(next, wanted, tries);
                if covers(&found) || count(&found) > count(&best) {
                    best = found;
                }
            }
        }
        best
    }

    fn all(&self) -> Vec<bool> {
        vec![true; self.ids.len()]
    }

    /// The roots of all that `from` waits for.
    fn behind(&self, from: usize) -> HashSet<usize> {
        let (mut seen, mut todo) = (HashSet::new(), vec![from]);
        while let Some(i) = todo.pop() {
            if seen.insert(i) {
                todo.extend(&self.waits[i]);
            }
        }
        seen.into_iter().map(|i| self.root[i]).collect()
    }

    /// Drafts that open Tasks wait for while those take every place the drafts would need.
    fn stuck(&self) -> Vec<MutualWait> {
        let mut tries = TRIES;
        let done = self.best(self.now(), &self.all(), &mut tries);
        // Not every way was tried, so nothing is proven.
        if tries == 0 {
            return Vec::new();
        }
        let mut wide = self.now();
        wide.admitted.fill(true);
        // What more places would not help waits for something else.
        self.go_on(&mut wide);
        let caught = |i: usize| !done[i] && wide.done[i];
        let drafts: Vec<usize> = self
            .roots()
            .filter(|&r| self.draft[r] && caught(r))
            .collect();
        let first = |r: &usize| {
            let behind = self.behind(*r);
            !drafts.iter().any(|d| d != r && behind.contains(d))
        };
        let mut firsts: Vec<usize> = drafts.iter().copied().filter(first).collect();
        if firsts.is_empty() {
            firsts = drafts;
        }
        let name = |i: usize| self.ids[i].clone();
        firsts
            .into_iter()
            .map(|r| {
                let mut waiting: Vec<usize> = (self.roots())
                    .filter(|&o| !self.draft[o] && caught(o) && self.behind(o).contains(&r))
                    .collect();
                // A Goal that waits because something in it does is not named as well.
                let over: HashSet<_> = waiting.iter().filter_map(|&o| self.over[o]).collect();
                waiting.retain(|o| !over.contains(o));
                MutualWait {
                    goal_id: self.goal[r].clone(),
                    first: name(r),
                    waiting: waiting.into_iter().map(name).collect(),
                }
            })
            .filter(|wait| !wait.waiting.is_empty())
            .collect()
    }
}

/// How many Tasks of the Goal are open or wait for approval, and how many may.
fn places(db: &Connection, goal: &str, draft: bool) -> Result<(i64, i64)> {
    let (column, is) = if draft {
        ("max_drafts", "=")
    } else {
        ("max_open", "<>")
    };
    Ok(db.query_row(
        &format!(
            "SELECT (SELECT count(*) FROM work_items w WHERE w.parent_id=g.id AND {UNDONE} AND NOT ({RESTS}) AND w.plan_status{is}'draft'),
               coalesce(g.{column},{LIMIT}) FROM work_items g WHERE g.id=? AND g.kind='goal'"
        ),
        [goal],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// Whether one more fits. Ask before it is added.
pub(super) fn has_place(db: &Connection, goal: &str, draft: bool) -> Result<()> {
    let (used, most) = places(db, goal, draft)?;
    match (used < most, draft) {
        (true, _) => Ok(()),
        (false, true) => Err(StoreError::CannotRun(
            "the Goal has as many drafts as it may; approve or cancel one, or raise `--max-drafts`",
        )),
        (false, false) => Err(StoreError::CannotRun(
            "the Goal has as many open Tasks as it may; add a draft instead, finish or cancel one, or raise `--max-open`",
        )),
    }
}

/// Let a draft take a place among its Goal's open Tasks, unless that would leave no way to
/// finish something it could have finished. A refusal changes nothing.
pub(super) fn approve(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let (given_up, ended) = (given_up("w.id"), above_is("p.lifecycle<>'open'"));
    refuse(against(
        tx,
        id,
        &[
            (
                "w.plan_status<>'draft' OR w.lifecycle<>'open' OR w.parent_id IS NOT w.goal_id",
                "only a draft can be approved",
            ),
            (
                &ended,
                "the Task's Goal has ended, so nothing new is begun for it",
            ),
            (
                "EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.parent_id AND r.outcome IS NULL)",
                "its Goal has a run of its own under way, so it cannot be split up now",
            ),
            (super::estop::OF_WORK, "an emergency stop is in force"),
            super::estop::PAUSED,
            (&given_up, GIVEN_UP),
        ],
    )?)?;
    let mut plan = Plan::load(tx)?;
    let root = plan.ids.iter().position(|known| known == id);
    let root = root.ok_or(StoreError::Reconcile)?;
    if let Some(goal) = plan.goal[root].clone() {
        has_place(tx, &goal, false)?;
        let before = plan.best(plan.now(), &plan.all(), &mut TRIES.clone());
        for i in 0..plan.ids.len() {
            plan.draft[i] &= plan.root[i] != root;
        }
        let mut tries = TRIES;
        let after = plan.best(plan.now(), &before, &mut tries);
        let lost = (0..after.len()).filter(|&i| before[i] && !after[i] && plan.root[i] == i);
        let lost: Vec<&str> = lost.map(|i| plan.ids[i].as_str()).collect();
        let stuck = plan.stuck();
        // Either others lose their way out, or it would wait for a draft it keeps out itself.
        let caught = stuck
            .iter()
            .any(|wait| wait.waiting.iter().any(|w| w == id));
        if caught || (!lost.is_empty() && tries > 0) {
            let first: Vec<&str> = stuck.iter().map(|wait| wait.first.as_str()).collect();
            let first = if first.is_empty() { lost } else { first };
            return Err(StoreError::Seals(first.join(", ")));
        }
    }
    tx.execute(
        &format!("UPDATE work_items SET plan_status='ready',updated_at={NOW} WHERE id=?"),
        [id],
    )?;
    duties::split_up(tx, id)
}

fn refuse(why: Option<&'static str>) -> Result<()> {
    why.map_or(Ok(()), |why| Err(StoreError::CannotRun(why)))
}

/// `task` waits for `on` from now on, with all of its parts.
pub(super) fn depend(tx: &Transaction<'_>, task: &str, on: &str) -> Result<()> {
    if task == on {
        return Err(StoreError::CannotRun(LOOP));
    }
    refuse(against(
        tx,
        task,
        &[(
            &format!("NOT ({UNDONE})"),
            "only an open Task or Goal can depend on another",
        )],
    )?)?;
    refuse(against(tx, task, &[(ONGOING, ENDLESS)])?)?;
    refuse(against(
        tx,
        on,
        &[
            (ONGOING, ENDLESS),
            (
                "w.execution_mode='wake_bot'",
                "nothing can depend on a Task that only wakes its Bot",
            ),
            (
                "w.lifecycle='archived' OR (w.plan_status='rejected' AND w.lifecycle<>'completed')",
                "the Task it would depend on was given up",
            ),
        ],
    )?)?;
    let added = tx.execute(
        &format!("INSERT OR IGNORE INTO work_item_edges(task_id,depends_on_id,created_at) VALUES(?,?,{NOW})"),
        (task, on),
    );
    // The database refuses the plainest of these by itself.
    if matches!(&added, Err(rusqlite::Error::SqliteFailure(_, Some(why))) if why.contains("cycle"))
    {
        return Err(StoreError::CannotRun(LOOP));
    }
    added?;
    match loops(tx, task)? {
        true => Err(StoreError::CannotRun(LOOP)),
        false => Ok(()),
    }
}
const ENDLESS: &str = "a Goal without an end is never done, so nothing can depend on it, nor it on anything; depend on a Task or a Goal in it that ends";
const LOOP: &str =
    "that waits for this one, or for what this is a part of, so neither could ever finish";

/// Whether `id` can only start or finish after itself. Nothing starts before all that it and what it
/// is a part of need is finished, and nothing is finished before all of its parts are.
fn loops(tx: &Transaction<'_>, id: &str) -> Result<bool> {
    let after = |(id, ends): &(String, bool)| -> Result<Vec<(String, bool)>> {
        let mut query = tx.prepare_cached(match ends {
            true => {
                "SELECT ?1,0 UNION ALL SELECT id,1 FROM work_items WHERE parent_id=?1 AND lifecycle<>'archived' AND plan_status<>'rejected'"
            }
            false => {
                "SELECT depends_on_id,1 FROM work_item_edges WHERE task_id=?1
                 UNION ALL SELECT parent_id,0 FROM work_items WHERE id=?1 AND parent_id IS NOT NULL"
            }
        })?;
        let found = query.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(found.collect::<rusqlite::Result<_>>()?)
    };
    for ends in [false, true] {
        let own = (id.to_owned(), ends);
        let (mut seen, mut todo) = (HashSet::new(), after(&own)?);
        while let Some(one) = todo.pop() {
            if one == own {
                return Ok(true);
            }
            if !seen.contains(&one) {
                todo.extend(after(&one)?);
                seen.insert(one);
            }
        }
    }
    Ok(false)
}

/// Make `root`, with all of its parts and their Sessions, a part of `goal`. What it used until now
/// stays with what it was a part of then.
pub(super) fn attach(tx: &Transaction<'_>, root: &str, goal: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE work_items SET parent_id=?2,goal_id=?2,updated_at={NOW} WHERE id=?1"),
        (root, goal),
    )?;
    match loops(tx, root)? {
        true => Err(StoreError::CannotRun(LOOP)),
        false => Ok(()),
    }
}

/// Let what stands alone, or directly in a Goal, work towards `goal` from now on.
pub(super) fn link(tx: &Transaction<'_>, root: &str, goal: &str) -> Result<()> {
    if patrols::moved(tx, root, goal)? {
        return Ok(());
    }
    const TREE: &str = "WITH RECURSIVE tree(id) AS (SELECT w.id UNION SELECT c.id FROM work_items c JOIN tree ON c.parent_id=tree.id)";
    refuse(against(
        tx,
        root,
        &[
            (&format!("NOT ({UNDONE})"), "only an open Task or Goal can be given a Goal"),
            (
                "w.parent_id IS NOT w.goal_id",
                "a part has the Goal of what it is a part of; give that the Goal",
            ),
            (
                &format!("EXISTS({TREE} SELECT 1 FROM tree JOIN runs r ON r.task_id=tree.id AND r.outcome IS NULL)"),
                "a run of the Task or of a part of it is under way",
            ),
            (
                &format!("EXISTS({TREE} SELECT 1 FROM tree JOIN work_items t ON t.id=tree.id
                   WHERE EXISTS(SELECT 1 FROM work_items o WHERE o.bound_agent_id=t.bound_agent_id AND o.id NOT IN (SELECT id FROM tree)))"),
                "a Session of the Task also works on something else; add a new Task to the Goal and give it the results you choose",
            ),
        ],
    )?)?;
    open_goal(tx, goal)?;
    let (within, draft): (bool, bool) = tx.query_row(
        "WITH RECURSIVE up(id) AS (SELECT ?2 UNION SELECT w.parent_id FROM work_items w JOIN up ON w.id=up.id WHERE w.parent_id IS NOT NULL)
         SELECT ?1 IN (SELECT id FROM up),plan_status='draft' FROM work_items WHERE id=?1",
        (root, goal),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if within {
        return Err(StoreError::CannotRun(
            "a Goal cannot be a part of itself, nor of what is a part of it",
        ));
    }
    let there = tx
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND parent_id=?")?
        .exists((root, goal))?;
    if there {
        return Ok(());
    }
    has_place(tx, goal, draft)?;
    leaves(tx, root, goal)?;
    let other = format!(
        "w.lead_named=0 AND w.owner_agent_id IS NOT (SELECT o.owner_agent_id FROM work_items o WHERE o.id='{goal}')"
    );
    let why = "another Bot leads that Goal, so this would go over to it unseen; name a Bot for it first with `sei tasks lead`, \
               which shows all that goes along";
    refuse(against(tx, root, &[(&other, why)])?)?;
    attach(tx, root, goal)
}

/// Refuse to move `root` to `goal` out of something that holds for it now and would not there. What that
/// kept back stays so.
pub(super) fn leaves(tx: &Transaction<'_>, root: &str, goal: &str) -> Result<()> {
    // `goal` was read as an id.
    let left = |is: &str| {
        over_is(&format!(
            "{is} AND p.id NOT IN (WITH RECURSIVE over(id) AS (SELECT '{goal}' UNION SELECT x.parent_id FROM work_items x
               JOIN over ON x.id=over.id WHERE x.parent_id IS NOT NULL) SELECT id FROM over)"
        ))
    };
    let stopped = left("(p.estop_at IS NOT NULL OR p.lifecycle='parked')");
    // What is split up has no budget itself, but each of its parts can, and each check of a Goal. What is
    // done goes on by itself only for a pull request that Sei follows.
    let limited = format!(
        "{} AND EXISTS(WITH RECURSIVE tree(id) AS (SELECT w.id WHERE w.budget_json IS NULL UNION SELECT c.id FROM work_items c JOIN tree ON c.parent_id=tree.id OR (c.goal_id=tree.id AND c.execution_mode='wake_bot')
           WHERE c.budget_json IS NULL AND c.plan_status<>'rejected' AND c.lifecycle IN ('open','completing','parked','completed'))
           SELECT 1 FROM tree JOIN work_items c ON c.id=tree.id WHERE (c.lifecycle<>'completed' OR {}) AND NOT {})",
        left("p.budget_json IS NOT NULL"),
        super::pulls::FOLLOWED,
        SPLIT.replace("w.id", "tree.id")
    );
    refuse(against(
        tx,
        root,
        &[
            (
                &stopped,
                "what it is a part of is stopped or set aside, and in the other Goal it would go on; let that go on first",
            ),
            (
                &limited,
                "what it is a part of has a budget, which would hold for it no longer; give it, or each of its parts, one of its own first, with \
                 `sei tasks update --budget-usd`",
            ),
        ],
    )?)?;
    if against(tx, root, &[(&left("p.budget_json IS NOT NULL"), "")])?.is_some() {
        super::pulls::rest(tx, root)?;
    }
    // What was allowed in it was allowed within what was said of that.
    let bounded =
        left("EXISTS(SELECT 1 FROM standing_grants g WHERE g.scope=p.id AND g.project_id IS NULL)");
    let checks = against(tx, root, &[(&bounded, "")])?.is_some();
    // What was allowed for a Goal was allowed for it where it was.
    routes::forget(tx, root, "it is for another Goal now", checks)?;
    let closed = left("p.visibility<>'project_shared'");
    if against(tx, root, &[(&closed, "")])?.is_some() {
        results::set_open(tx, root, false)?;
    }
    Ok(())
}

pub(super) fn open_goal(db: &Connection, goal: &str) -> Result<()> {
    let open = db
        .prepare_cached(&format!(
            "SELECT 1 FROM work_items w WHERE w.id=? AND w.kind='goal' AND w.lifecycle='open' AND NOT {}",
            above_is("p.lifecycle<>'open'")
        ))?
        .exists([goal])?;
    match open {
        true => Ok(()),
        false => Err(StoreError::CannotRun(
            "there is no such open Goal; one that was ended takes nothing new",
        )),
    }
}

/// Why what the Task delivered cannot be accepted now, if so.
pub(super) fn undeliverable(db: &Connection, id: &str) -> Result<Option<&'static str>> {
    let (not_ready, given_up, unmet) = (not_ready("w.id"), given_up("w.id"), unmet("w.id"));
    let groups = groups();
    let child = |is: &str| format!("SELECT 1 FROM work_items c WHERE c.parent_id=w.id AND {is}");
    let why = against(
        db,
        id,
        &[
            (&groups, "a Goal is not closed by one delivery"),
            (
                race::IS.0,
                "this is a race: pick a candidate with `sei tasks pick`, and complete that one",
            ),
            (race::UNPICKED.0, race::UNPICKED.1),
            (
                "w.execution_mode='wake_bot'",
                "this Task only wakes its Bot, so it delivers nothing",
            ),
            (
                "w.lifecycle NOT IN ('open','completing')",
                "the Task is closed",
            ),
            (&not_ready, "the Task is not ready"),
            (RUNNING.0, RUNNING.1),
            (
                &format!(
                    "EXISTS({})",
                    child(
                        "c.lifecycle NOT IN ('completed','archived') AND c.plan_status<>'rejected'"
                    )
                ),
                "a part of this Task is still open",
            ),
            (
                &format!(
                    "{SPLIT} AND NOT EXISTS({})",
                    child("c.lifecycle='completed'")
                ),
                "none of its parts was completed; cancel it instead",
            ),
            (&given_up, GIVEN_UP),
            (&unmet, UNMET),
            (&inputs::wrong("w"), inputs::WRONG),
            (effects::UNSETTLED, effects::UNSETTLED_WHY),
        ],
    )?;
    match why {
        None => review::missing(db, id),
        why => Ok(why),
    }
}

/// The Task has a check, and nothing shows that what there is now passed it.
pub(super) fn unchecked(db: &Connection, id: &str) -> Result<bool> {
    let has = "w.verifier_json->>'$.command' IS NOT NULL";
    if against(db, id, &[(has, "")])?.is_none() {
        return Ok(false);
    }
    let split = against(db, id, &[(SPLIT, "")])?.is_some();
    // Nothing runs the check of one that was split up.
    Ok(split || !evidence::of(db, id)?.is_some_and(|shown| shown.checked()))
}

/// Somebody has seen what the Task delivered, and accepts it. `seen`: they were shown that its
/// check did not pass on this, if so.
fn complete(tx: &Transaction<'_>, id: &str, seen: bool) -> Result<()> {
    refuse(against(
        tx,
        id,
        &[
            (
                "w.kind='goal' AND w.lifecycle='open' AND EXISTS(SELECT 1 FROM work_items c WHERE c.goal_id=w.id AND c.execution_mode='wake_bot' AND c.lifecycle='open')",
                "a check still watches for this Goal; move it to one that goes on with `sei tasks update <check-id> --goal`, or begin \
                 nothing new with `sei tasks end`, which ends it",
            ),
            (
                &format!("w.lifecycle='open' AND EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id AND c.lifecycle='open'
                   AND c.plan_status='ready' AND {})", ONGOING.replace("w.", "c.")),
                "a Goal in it goes on without an end; let that go on by itself with `sei tasks update <goal-id> --no-goal`, or end \
                 it with `sei tasks end`",
            ),
        ],
    )?)?;
    if against(tx, id, &[(&groups(), "")])?.is_some() {
        return review::complete_goal(tx, id, seen);
    }
    refuse(undeliverable(tx, id)?)?;
    if unchecked(tx, id)? {
        if !seen {
            return Err(StoreError::CannotRun(
                "its check did not pass on what there is now; run it again, or accept it all the same with \
                 `sei tasks complete --seen <version>`, which `sei feed list` shows",
            ));
        }
        // It is on record that a person let it pass, and what.
        tx.execute(
            &format!("UPDATE work_items SET work_refs_json=json_set(coalesce(work_refs_json,'{{}}'),'$.unchecked',
               json_object('command',verifier_json->>'$.command','at',{NOW},'run',(SELECT r.id FROM runs r WHERE r.task_id=work_items.id ORDER BY r.admitted_at DESC,r.id DESC LIMIT 1))) WHERE id=?"),
            [id],
        )?;
    }
    if against(tx, id, &[("w.kind='goal' AND w.lifecycle='open'", "")])?.is_some() {
        patrols::end(tx, id)?;
    }
    results::deliver(tx, id)?;
    // That somebody did is what shows that it is good, where nothing else does.
    close(tx, id, "lifecycle='completed',review=1")
}

/// Close the Task if nobody asked to look at it first and all it was for is done.
pub(super) fn settle(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let (may, split, parts): (bool, bool, bool) = tx.query_row(
        &format!(
            // Only a person completes a Goal.
            "SELECT w.kind='task' AND w.review=0 AND NOT {} AND NOT {} AND w.cancel_at IS NULL AND w.held_by_member_id IS NULL AND NOT {}
               AND NOT EXISTS(SELECT 1 FROM gates q WHERE q.status='pending' AND q.work_item_id=w.id),
               {SPLIT},
               -- Nothing holds the parts together against a check of its own.
               w.verifier_json->>'$.command' IS NULL
                 AND NOT EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id AND {})
             FROM work_items w WHERE w.id=?",
            super::schedule::GOES_ON,
            inputs::doubted("w"),
            feed::HELD.0,
            results::rejected("c")
        ),
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // One that was cancelled did not do its part, so somebody has to look at the rest.
    let whole = match split {
        true => parts && review::gaps(tx, id, false)?.is_empty(),
        false => shown(tx, id)? && !review::against(tx, id)?,
    };
    if may && whole && undeliverable(tx, id)?.is_none() {
        results::deliver(tx, id)?;
        close(tx, id, "lifecycle='completed'")?;
    }
    Ok(())
}

/// Whether the last run shows that the Task is done as it reads now. One that began with other text
/// did something else, unless a model that had no part in it held the work against the new text.
fn shown(db: &Connection, id: &str) -> Result<bool> {
    Ok(match evidence::of(db, id)? {
        Some(shown) if shown.checked() => {
            shown.text == evidence::Text::Same || review::done(db, id)?
        }
        _ => false,
    })
}

pub(super) const RUNNING: (&str, &str) = (
    "EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL)",
    "a run of this Task is under way; wait for it, or stop its Session",
);

/// How many Tasks one transaction closes at most, so that other writes get their turn.
const AT_ONCE: usize = 16;

/// Nobody wants it any more, nor what it was split up into. What they did stays. From now on
/// nothing in it starts, and it is closed as soon as all that still runs has ended.
pub(super) fn cancel(tx: &Transaction<'_>, id: &str) -> Result<()> {
    if patrols::cancel(tx, id)? {
        return Ok(());
    }
    refuse(against(
        tx,
        id,
        &[
            (
                "w.kind<>'task' AND w.plan_status<>'draft'",
                "a Goal is not cancelled; `sei tasks end` begins nothing new for it",
            ),
            (&format!("NOT ({UNDONE})"), "the Task is closed"),
        ],
    )?)?;
    tx.execute(
        &format!("UPDATE work_items SET cancel_at=coalesce(cancel_at,{NOW}) WHERE id=?"),
        [id],
    )?;
    handed::cancelled(tx, id)?;
    cancel_some(tx, id)?;
    duties::given_up(tx, id)
}

/// Go on with every cancelled Task that a turn, or this daemon, was in the way of.
pub(super) fn finish_cancelled(tx: &Transaction<'_>) -> Result<()> {
    let rows: Vec<String> = tx
        .prepare_cached(&format!(
            "SELECT w.id FROM work_items w WHERE w.cancel_at IS NOT NULL AND {UNDONE}"
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in rows {
        cancel_some(tx, &id)?;
    }
    Ok(())
}

/// Close the innermost Tasks of what is being cancelled. One whose turn has not ended stays open.
fn cancel_some(tx: &Transaction<'_>, root: &str) -> Result<CancelProgress> {
    const TREE: &str = "WITH RECURSIVE tree(id) AS (
        SELECT id FROM work_items WHERE id=? AND cancel_at IS NOT NULL
        UNION SELECT c.id FROM work_items c JOIN tree ON c.parent_id=tree.id
        UNION SELECT d.work_item_id FROM delegations d JOIN tree ON d.by_work=tree.id)";
    let open = "SELECT r.agent_id FROM runs r WHERE r.task_id=w.id AND r.outcome IS NULL";
    let running =
        "SELECT 1 FROM runs r JOIN run_steps s ON s.run_id=r.id AND s.phase='running' AND s.ended_at IS NULL
         WHERE r.task_id=w.id AND r.outcome IS NULL";
    let inner: Vec<(String, Option<String>)> = tx
        .prepare(&format!(
            "{TREE} SELECT w.id,({open}) FROM tree JOIN work_items w ON w.id=tree.id
             WHERE {UNDONE} AND NOT EXISTS({running}) AND NOT EXISTS(SELECT 1 FROM work_items c
               WHERE c.parent_id=w.id AND c.lifecycle NOT IN ('completed','archived') AND c.plan_status<>'rejected') LIMIT {AT_ONCE}"
        ))?
        .query_map([root], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, agent) in inner {
        // A run that rests, or waits for an answer, has nothing to stop.
        if let Some(agent) = agent {
            steps::drop_step(tx, &agent, true, "its Task was cancelled")?;
        }
        close(
            tx,
            &id,
            "plan_status=CASE plan_status WHEN 'draft' THEN 'rejected' ELSE plan_status END,
             lifecycle=CASE plan_status WHEN 'draft' THEN lifecycle ELSE 'archived' END",
        )?;
    }
    let left = tx.query_row(
        &format!(
            "{TREE} SELECT count(*) FROM tree JOIN work_items w ON w.id=tree.id WHERE {UNDONE}"
        ),
        [root],
        |r| r.get(0),
    )?;
    let running: Vec<(String, String)> = tx
        .prepare(&format!("{TREE} SELECT w.id,({open}) FROM tree JOIN work_items w ON w.id=tree.id WHERE EXISTS({running})"))?
        .query_map([root], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let running: Vec<(String, AgentId)> = (running.into_iter())
        .map(|(id, agent)| Ok((id, agent.parse().map_err(|_| StoreError::Reconcile)?)))
        .collect::<Result<_>>()?;
    for (_, agent) in &running {
        // First, or the next input would start as soon as this turn ends.
        queue::pause(tx, *agent)?;
    }
    Ok(CancelProgress { left, running })
}

pub(super) fn close(tx: &Transaction<'_>, id: &str, how: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE work_items SET {how},next_run_at=NULL,last_progress_at={NOW},updated_at={NOW} WHERE id=?"),
        [id],
    )?;
    duties::closed(tx, id)?;
    super::followup::closed(tx, id)?;
    handed::closed(tx, id)?;
    if how.starts_with("lifecycle='completed'") {
        patrols::fared(tx, id, patrols::Fate::Good)?;
        super::told::done(tx, id)?;
    }
    // What it was a part of may be done with it.
    let (parent, goal): (Option<String>, Option<String>) = tx.query_row(
        "SELECT parent_id,goal_id FROM work_items WHERE id=?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    match (parent, goal) {
        // Only a person completes a Goal.
        (Some(parent), goal) if goal.as_ref() == Some(&parent) => review::over(tx, &parent),
        (Some(parent), _) if !race::closed(tx, &parent, id)? => {
            settle(tx, &parent)?;
            review::over(tx, &parent)
        }
        _ => Ok(()),
    }
}

/// `seen` is the version of the card that this answers, if it answers one.
pub(super) fn change(
    tx: &Transaction<'_>,
    (caller, device): (&str, Option<DeviceId>),
    key: &str,
    id: WorkItemId,
    change: &WorkItemChange,
    seen: Option<&str>,
    lanes: &[Lane],
) -> Result<Vec<MutualWait>> {
    let digest = canonical_content_sha256(&json!({ "id": id, "change": change }))?;
    let (change, agreed) = match change {
        WorkItemChange::Confirmed { seen, change } => (&**change, Some(seen)),
        change => (change, None),
    };
    let method = match change {
        WorkItemChange::Confirmed { .. } => return Err(StoreError::InvalidEvent),
        WorkItemChange::Approve => "work_item.approve",
        WorkItemChange::Complete => "work_item.complete",
        WorkItemChange::Cancel => "work_item.cancel",
        WorkItemChange::Seen => "work_item.seen",
        WorkItemChange::Schedule(_) => "work_item.schedule",
        WorkItemChange::Resume => "work_item.resume",
        WorkItemChange::Look => "work_item.look",
        WorkItemChange::Allow { .. } | WorkItemChange::AllowIn { .. } => "work_item.allow",
        WorkItemChange::End => "work_item.end",
        WorkItemChange::Lead { .. } => "work_item.lead",
        WorkItemChange::Edit(_) => "work_item.edit",
        WorkItemChange::Promote => "work_item.promote",
        WorkItemChange::Alone => "work_item.alone",
        WorkItemChange::Update { .. } => "work_item.update",
    };
    if key.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    if session::prior_receipt(tx, caller, key, method, &digest)?.is_none() {
        if let Some(seen) = agreed {
            moving::agreed(&moving::look(tx, id, change, device, lanes)?, seen)?;
        }
        let id = id.to_string();
        if let Some(seen) = seen {
            super::feed::unchanged(tx, &id, seen)?;
        }
        if let WorkItemChange::Approve
        | WorkItemChange::Cancel
        | WorkItemChange::Edit(_)
        | WorkItemChange::Promote
        | WorkItemChange::Update { .. } = change
        {
            patrols::unpark(tx, &id)?;
        }
        match change {
            // It was taken apart above.
            WorkItemChange::Confirmed { .. } => return Err(StoreError::InvalidEvent),
            WorkItemChange::Approve => {
                if seen.is_none() {
                    let grows = format!("w.plan_status='draft' AND {}", super::channels::FROM);
                    let why = "somebody outside can still add to it, so say which version you read; `sei feed list` shows both";
                    refuse(against(tx, &id, &[(&grows, why)])?)?;
                }
                approve(tx, &id)?;
                handed::approved(tx, &id)?;
                inputs::approved(tx, &id)?;
                patrols::fared(tx, &id, patrols::Fate::Approved)?;
            }
            WorkItemChange::Complete => complete(tx, &id, seen.is_some())?,
            WorkItemChange::Cancel => {
                super::bots::turned_down(tx, &id)?;
                cancel(tx, &id)?;
                let refused = tx
                    .prepare_cached(
                        "SELECT 1 FROM work_items WHERE id=? AND plan_status='rejected'",
                    )?
                    .exists([&id])?;
                if refused {
                    patrols::fared(tx, &id, patrols::Fate::Refused)?;
                }
                duties::changed(tx, &id, "it is cancelled")?;
            }
            WorkItemChange::Schedule(to) => {
                refuse(against(
                    tx,
                    &id,
                    &[(
                        &format!(
                            "NOT ({UNDONE}) AND NOT (w.execution_mode='wake_bot' AND w.lifecycle='open')"
                        ),
                        "the Task is closed",
                    )],
                )?)?;
                super::schedule::set(tx, &id, to.as_ref(), device)?;
                duties::changed(tx, &id, "when it runs")?;
            }
            WorkItemChange::Resume => {
                if !patrols::resume(tx, &id)? {
                    super::schedule::resume(tx, &id, device)?;
                    duties::changed(tx, &id, "when it runs")?;
                }
            }
            WorkItemChange::Look => patrols::look(tx, &id, "the user asked for it")?,
            WorkItemChange::Allow { days } => match against(tx, &id, &[("w.kind='goal'", "")])? {
                Some(_) => routes::allow_in(tx, &id, (*days, None), (&[], &[]), device, lanes)?,
                None => patrols::allow(tx, &id, *days, device, lanes)?,
            },
            WorkItemChange::AllowIn {
                days,
                projects,
                on,
                max_open,
            } => {
                let limits = (Some(*days), *max_open);
                routes::allow_in(tx, &id, limits, (projects, on), device, lanes)?;
            }
            WorkItemChange::End => {
                patrols::end(tx, &id)?;
                duties::changed(tx, &id, "it has ended, so nothing new is begun for it")?;
            }
            WorkItemChange::Edit(new) => super::wording::edit(tx, &id, new)?,
            WorkItemChange::Promote => super::wording::promote(tx, &id)?,
            WorkItemChange::Lead { to, seen, also } => {
                super::lead::hand_over(tx, &id, *to, seen, also)?;
            }
            WorkItemChange::Alone => super::lead::alone(tx, &id)?,
            WorkItemChange::Seen => {
                tx.execute(
                    "UPDATE work_items SET notify_on_done=0 WHERE id=? AND lifecycle='completed'",
                    [&id],
                )?;
                patrols::seen(tx, &id)?;
            }
            WorkItemChange::Update {
                depends_on,
                not_depends_on,
                uses,
                not_uses,
                goal_id,
                max_open,
                max_drafts,
                budget,
                share_results,
            } => {
                refuse(against(tx, &id, &[])?)?;
                // One may take the place of another.
                for on in not_depends_on {
                    tx.execute(
                        "DELETE FROM work_item_edges WHERE task_id=? AND depends_on_id=?",
                        (&id, on.to_string()),
                    )?;
                    handed::dropped(tx, &id, &on.to_string())?;
                }
                for on in depends_on {
                    depend(tx, &id, &on.to_string())?;
                }
                inputs::update(tx, &id, uses, not_uses)?;
                // Moved, it has to have what limits it from now on.
                if let Some(asked) = budget {
                    super::budget::set(tx, &id, asked)?;
                }
                if let Some(goal) = goal_id {
                    link(tx, &id, &goal.to_string())?;
                }
                if max_open.or(*max_drafts).is_some() {
                    open_goal(tx, &id)?;
                    tx.execute(
                        &format!("UPDATE work_items SET max_open=coalesce(?,max_open),max_drafts=coalesce(?,max_drafts),updated_at={NOW} WHERE id=?"),
                        (max_open, max_drafts, &id),
                    )?;
                }
                if let Some(on) = share_results {
                    results::set_open(tx, &id, *on)?;
                }
                let waits = !(depends_on.is_empty() && not_depends_on.is_empty());
                let limits = max_open.is_some() || max_drafts.is_some() || budget.is_some();
                let what = [
                    (waits, "what it waits for"),
                    (goal_id.is_some(), "the Goal it is for"),
                    (limits, "its limits"),
                ];
                let what: Vec<&str> = (what.into_iter())
                    .filter_map(|(is, what)| is.then_some(what))
                    .collect();
                if !what.is_empty() {
                    duties::changed(tx, &id, &what.join(", "))?;
                }
            }
        }
        session::receipt(tx, caller, key, method, &digest, &id)?;
    }
    Ok(Plan::load(tx)?.stuck())
}

fn goals(db: &Connection) -> Result<Vec<GoalView>> {
    let mut stuck = Plan::load(db)?.stuck();
    let rows: Vec<(String, String, String)> = db
        .prepare("SELECT id,title,lifecycle FROM work_items WHERE kind='goal' ORDER BY id DESC")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(id, title, lifecycle)| {
            let (open, max_open) = places(db, &id, false)?;
            let (drafts, max_drafts) = places(db, &id, true)?;
            let (here, rest) = (stuck.drain(..))
                .partition(|wait: &MutualWait| wait.goal_id.as_deref() == Some(id.as_str()));
            stuck = rest;
            let week = "strftime('%Y-%m-%dT%H:%M:%fZ','now','-7 days')";
            let completed = db.query_row(
                &format!("SELECT count(*) FROM work_items WHERE goal_id=? AND lifecycle='completed' AND updated_at>={week}"),
                [&id],
                |r| r.get(0),
            )?;
            let (cost_microusd, without_cost) = db.query_row(
                &format!(
                    "SELECT sum(u.cost_microusd),count(*)>count(u.cost_microusd) FROM usage_attempts u
                     JOIN work_items w ON w.id=u.work_item_id WHERE (w.goal_id=?1 OR w.id=?1) AND u.occurred_at>={week}"
                ),
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let set_aside = db.query_row(
                "SELECT count(*) FROM work_items WHERE goal_id=? AND kind='task' AND plan_status='draft' AND lifecycle='parked'",
                [&id],
                |r| r.get(0),
            )?;
            let ongoing = super::race::load(db, &id)?.ongoing;
            let moved: bool = db.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM work_items w WHERE (w.id=?1 OR w.goal_id=?1) AND (w.updated_at>={week}
                       OR EXISTS(SELECT 1 FROM runs r WHERE r.task_id=w.id AND (r.outcome IS NULL OR r.ended_at>={week}))))"
                ),
                [&id],
                |r| r.get(0),
            )?;
            Ok(GoalView {
                ongoing,
                stands_still: !ongoing && !moved && lifecycle == "open",
                spare_microusd: budget::spare(db, &id)?,
                completed,
                cost_microusd,
                without_cost,
                set_aside,
                id,
                title,
                lifecycle,
                open,
                max_open,
                drafts,
                max_drafts,
                stuck: here,
            })
        })
        .collect()
}

/// Why nothing goes on with an open Task now, if so.
pub(super) fn held_back(db: &Connection, id: &str) -> Result<Option<&'static str>> {
    let check = db
        .prepare_cached("SELECT 1 FROM work_items WHERE id=? AND execution_mode='wake_bot'")?
        .exists([id])?;
    if check {
        let hindered = patrols::hinders(db, id)?;
        return match hindered {
            None => patrols::given_up(db, id),
            why => Ok(why),
        };
    }
    let running = db
        .prepare_cached("SELECT 1 FROM runs WHERE task_id=? AND outcome IS NULL")?
        .exists([id])?;
    let check = if running {
        runs::Check::GoOn
    } else {
        runs::Check::Start
    };
    runs::hinders(db, id, check)
}

impl StorePool {
    pub(super) async fn work_item_changed(
        &self,
        caller: &StoreCaller,
        key: &str,
        id: WorkItemId,
        to: &WorkItemChange,
    ) -> StoreResult<Vec<MutualWait>> {
        let (caller, key, to) = (caller.clone(), key.to_owned(), to.clone());
        let device = self.writer.acting.map(|acting| acting.device);
        let lanes = self.accounts_set().lanes;
        self.queued(move |tx| {
            let caller = session::caller_key(tx, &caller)?;
            change(tx, (&caller, device), &key, id, &to, None, &lanes)
        })
        .await
    }

    pub(super) async fn task_cancelled(&self, id: WorkItemId) -> StoreResult<CancelProgress> {
        self.queued(move |tx| cancel_some(tx, &id.to_string()))
            .await
    }

    pub(super) async fn goal_views(&self) -> StoreResult<Vec<GoalView>> {
        let pool = self.clone();
        let read = move || pool.read(goals);
        blocking::unblock(read).await.map_err(Into::into)
    }
}
