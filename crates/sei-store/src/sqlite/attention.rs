//! How much a person can look at. What nobody asked for by hand waits while too much waits for
//! them, or while more runs than they allowed for the time that they are away. It decides nothing
//! in their place.
use super::{Result, StoreError, StorePool, budget, estop, feed, project::NOW, schedule, session};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::GateId,
    id::WorkItemId,
    store::{
        Attention, AttentionStore, Compared, FeedCard, Finished, Guess, Guessable, Most, Presence,
        ReturnBrief, StoreResult,
    },
};
use std::collections::HashMap;

/// Below this part of the limit, what waited goes on.
const LOW: u32 = 2;
/// A run that is under way ends in something to look at.
const REVIEW: u32 = sei_types::store::REVIEW_MINUTES;
const BLOCKERS: usize = 5;
const NAMED: usize = 10;
const TITLE: usize = 120;

pub(super) fn now(db: &Connection) -> Result<Attention> {
    let kept: Option<String> = db
        .query_row(
            "SELECT attention_json FROM space_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(match kept {
        Some(kept) => serde_json::from_str(&kept)?,
        None => Attention::default(),
    })
}

/// What was used since `at`, whoever paid for it.
fn spent(db: &Connection, at: &str) -> Result<i64> {
    let sum = "SELECT coalesce(sum(cost_microusd),0) FROM usage_attempts WHERE occurred_at>=?";
    Ok(db.query_row(sum, [at], |r| r.get(0))?)
}

/// Why no turn starts until somebody is back, if so.
pub(super) fn used_up(db: &Connection) -> Result<Option<String>> {
    let now = now(db)?;
    let (Presence::Away, Some(since), Some(most)) = (now.mode, &now.since, now.most_microusd)
    else {
        return Ok(None);
    };
    let spent = spent(db, since)?;
    Ok((spent >= most).then(|| {
        format!(
            "what you allowed for while you are away is used up: about {} of {}. `sei mode active` ends that",
            budget::usd(spent),
            budget::usd(most)
        )
    }))
}

/// Why nothing starts by itself while its owner is away, whatever it is.
fn away(db: &Connection) -> Result<bool> {
    if used_up(db)?.is_some() {
        return Ok(true);
    }
    let now = now(db)?;
    let (Presence::Away, Some(most)) = (now.mode, now.most_workers) else {
        return Ok(false);
    };
    let at_work: u32 = db.query_row(
        "SELECT count(*) FROM agents WHERE status='running' AND kind<>'bot'",
        [],
        |r| r.get(0),
    )?;
    Ok(at_work >= most)
}

/// What waits for a person already, and what is about to, in minutes.
fn load(db: &Connection) -> Result<u32> {
    let cards: u32 = feed::cards(db)?.iter().map(FeedCard::minutes).sum();
    let under_way: u32 = db.query_row(
        &format!("SELECT count(*) FROM runs r JOIN work_items w ON w.id=r.task_id WHERE r.outcome IS NULL AND NOT {}", schedule::GOES_ON),
        [],
        |r| r.get(0),
    )?;
    Ok(cards.saturating_add(under_way.saturating_mul(REVIEW)))
}

/// How many runs of the Tasks of `bot` take up a Worker now. One that rests takes none.
pub(super) fn at_work(bot: &str) -> String {
    format!(
        "SELECT count(*) FROM work_items t JOIN runs r ON r.task_id=t.id WHERE t.owner_agent_id={bot}
         AND r.outcome IS NULL AND NOT EXISTS(SELECT 1 FROM run_steps s WHERE s.run_id=r.id AND s.phase IN ('held','sleeping'))"
    )
}

/// Whether there is room for one more that nobody asked for by hand.
pub(super) struct Room<'a> {
    db: &'a Connection,
    most: Most,
    /// Those let go in this look, by Bot.
    started: HashMap<String, u32>,
    away: bool,
    load: Option<u32>,
    let_go: bool,
}

impl<'a> Room<'a> {
    pub(super) fn new(db: &'a Connection, most: Most) -> Result<Self> {
        let away = away(db)?;
        Ok(Self {
            db,
            most,
            started: HashMap::new(),
            away,
            load: None,
            let_go: false,
        })
    }

    fn bot(&self, task: &str) -> Result<Option<String>> {
        let of = "SELECT owner_agent_id FROM work_items WHERE id=?";
        Ok(self.db.query_row(of, [task], |r| r.get(0))?)
    }

    /// Whether the Bot in charge has as much under way as one Bot may, so that others get a turn.
    pub(super) fn is_full(&self, task: &str) -> Result<bool> {
        let Some(bot) = self.bot(task)? else {
            return Ok(false);
        };
        let now: u32 = self.db.query_row(&at_work("?"), [&bot], |r| r.get(0))?;
        let started = self.started.get(&bot).copied().unwrap_or(0);
        Ok(now + started >= self.most.per_bot)
    }

    pub(super) fn starts(&mut self, task: &str) -> Result<()> {
        if let Some(bot) = self.bot(task)? {
            *self.started.entry(bot).or_default() += 1;
        }
        Ok(())
    }

    /// `asks` when its result waits for a person. `waited` says that it was held back before, and
    /// whether that was long ago.
    pub(super) fn holds_back(
        &mut self,
        task: &str,
        asks: bool,
        waited: Option<bool>,
    ) -> Result<bool> {
        if self.away {
            return Ok(true);
        }
        let helps = || -> Result<bool> {
            let others = format!("SELECT {} FROM work_items w WHERE w.id=?", feed::HOLDS_UP);
            Ok(self.db.query_row(&others, [task], |r| r.get(0))?)
        };
        if !asks || waited == Some(true) || helps()? {
            return Ok(false);
        }
        let load = match self.load {
            Some(load) => load,
            None => *self.load.insert(load(self.db)?),
        };
        // Those that waited go on one after the other, and only once there is some room again.
        let held = match waited {
            None => load >= self.most.minutes,
            Some(_) => self.let_go || load >= self.most.minutes / LOW,
        };
        self.let_go |= waited.is_some() && !held;
        Ok(held)
    }
}

fn short(text: String) -> String {
    match text.char_indices().nth(TITLE) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// What happened since they left, as long as one screen whatever happened.
fn brief(db: &Connection, since: &str, problems: &[super::Problem]) -> Result<ReturnBrief> {
    let mut cards = feed::storage(problems)?;
    cards.extend(feed::cards(db)?);
    cards.retain(|card| card.needs_you);
    let decisions = cards.len();
    let blockers = (cards.into_iter().take(BLOCKERS))
        .map(|card| (card.card_id, short(card.title)))
        .collect();
    let of = "FROM work_items w WHERE w.kind='task' AND w.lifecycle IN ('completed','archived') AND w.updated_at>=?";
    let names = db
        .prepare(&format!(
            "SELECT w.title {of} ORDER BY w.updated_at DESC LIMIT {NAMED}"
        ))?
        .query_map([since], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let count = |sql: &str| db.query_row(sql, [since], |r| r.get::<_, i64>(0));
    Ok(ReturnBrief {
        since: since.to_owned(),
        stopped: db.query_row(&format!("SELECT {}", estop::SPACE), [], |r| r.get(0))?,
        decisions: decisions as u64,
        blockers,
        finished: Finished {
            tasks: count(&format!("SELECT count(*) {of}"))?,
            names: names.into_iter().map(short).collect(),
            failed_runs: count(
                "SELECT count(*) FROM runs WHERE outcome IN ('failed','faulted') AND ended_at>=?",
            )?,
            delivered: count(&format!(
                "SELECT count(*) FROM effect_receipts WHERE action='{}' AND state='sent' AND updated_at>=?",
                super::deliveries::ACTION
            ))?,
        },
        spent_microusd: spent(db, since)?,
        without_cost: count(
            "SELECT count(*) FROM usage_attempts WHERE cost_microusd IS NULL AND occurred_at>=?",
        )? > 0,
    })
}

fn set(
    tx: &Transaction<'_>,
    to: &Attention,
    problems: &[super::Problem],
) -> Result<Option<ReturnBrief>> {
    let before = now(tx)?;
    let left = before.since.filter(|_| before.mode == Presence::Away);
    let brief = match &left {
        Some(since) => Some(brief(tx, since, problems)?),
        None => None,
    };
    let mut to = to.clone();
    // Asked again, it goes on from when it began.
    to.since = match (to.mode, left) {
        (Presence::Away, Some(since)) => Some(since),
        _ => Some(tx.query_row(&format!("SELECT {NOW}"), [], |r| r.get(0))?),
    };
    if to.mode != Presence::Away && (to.most_microusd.is_some() || to.most_workers.is_some()) {
        return Err(StoreError::CannotRun(
            "limits are for the time that you are away",
        ));
    }
    tx.execute(
        &format!("UPDATE space_state SET attention_json=?,updated_at={NOW} WHERE singleton=1"),
        [serde_json::to_string(&to)?],
    )?;
    Ok(brief)
}

/// Only what stays on this machine. A question about something that cannot be taken back has no
/// `run_id`.
fn to_guess(db: &Connection) -> Result<Vec<Guessable>> {
    let mut query = db.prepare(
        "SELECT q.id,q.agent_id,q.work_item_id,w.title,q.payload_json->'$.requests' FROM gates q
         JOIN work_items w ON w.id=q.work_item_id WHERE q.status='pending' AND q.kind='approval'
           AND q.payload_json->>'$.run_id' IS NOT NULL AND q.payload_json->'$.guess' IS NULL
         ORDER BY q.created_at LIMIT 5",
    )?;
    let rows = query.query_map([], |r| {
        let text = |at| r.get::<_, String>(at);
        Ok((text(0)?, text(1)?, text(2)?, text(3)?, text(4)?))
    })?;
    rows.map(|row| {
        let (gate, session, task_id, task, requests) = row?;
        let bad = |_| StoreError::Reconcile;
        Ok(Guessable {
            gate_id: gate.parse().map_err(bad)?,
            session_id: session::of(&session)?,
            task_id: task_id.parse().map_err(|_| StoreError::Reconcile)?,
            task,
            requests: serde_json::from_str(&requests)?,
        })
    })
    .collect()
}

fn guesses(db: &Connection) -> Result<Vec<Compared>> {
    let mut query = db.prepare(
        "SELECT id,status='approved',payload_json->'$.guess' FROM gates WHERE status IN ('approved','denied')
           AND payload_json->'$.guess' IS NOT NULL ORDER BY resolved_at DESC LIMIT 1000",
    )?;
    let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?;
    rows.map(|row| {
        let (gate_id, approved, guess) = row?;
        let guess = serde_json::from_str(&guess)?;
        Ok(Compared {
            gate_id,
            approved,
            guess,
        })
    })
    .collect()
}

impl AttentionStore for StorePool {
    async fn attention(&self) -> StoreResult<(Attention, Option<ReturnBrief>)> {
        let pool = self.clone();
        let problems = self.problems();
        let read = move |db: &Connection| {
            let now = now(db)?;
            let since = now.since.as_deref().filter(|_| now.mode == Presence::Away);
            let brief = since.map(|since| brief(db, since, &problems)).transpose()?;
            Ok((now, brief))
        };
        (blocking::unblock(move || pool.read(read)).await).map_err(Into::into)
    }

    async fn presence(&self) -> StoreResult<Presence> {
        let pool = self.clone();
        (blocking::unblock(move || pool.read(|db| Ok(now(db)?.mode))).await).map_err(Into::into)
    }

    async fn set_attention(&self, to: &Attention) -> StoreResult<Option<ReturnBrief>> {
        let (to, problems) = (to.clone(), self.problems());
        self.queued(move |tx| set(tx, &to, &problems)).await
    }

    async fn has_room(
        &self,
        task: WorkItemId,
        most: Most,
        run: &serde_json::Value,
    ) -> StoreResult<bool> {
        let (run, accounts) = (run.clone(), self.accounts_set());
        self.queued(move |tx| {
            let id = task.to_string();
            let project: Option<String> =
                tx.query_row("SELECT project_id FROM work_items WHERE id=?", [&id], |r| {
                    r.get(0)
                })?;
            let mut room = Room::new(tx, most)?;
            if !room.is_full(&id)?
                && !room.holds_back(&id, true, None)?
                && !schedule::no_account(tx, &accounts, None, project.as_deref(), &run)?
            {
                return Ok(true);
            }
            schedule::wait(tx, &id, &run)?;
            Ok(false)
        })
        .await
    }

    async fn not_begun(&self, task: WorkItemId, why: &str) -> StoreResult<()> {
        let why = why.to_owned();
        self.queued(move |tx| schedule::failed(tx, &task.to_string(), &why))
            .await
    }

    async fn to_guess(&self) -> StoreResult<Vec<Guessable>> {
        let pool = self.clone();
        (blocking::unblock(move || pool.read(to_guess)).await).map_err(Into::into)
    }

    async fn guessed(&self, gate: GateId, guess: &Guess) -> StoreResult<()> {
        let guess = serde_json::to_string(guess).map_err(StoreError::from)?;
        self.queued(move |tx| {
            // Decided meanwhile, it still counts.
            tx.execute(
                "UPDATE gates SET payload_json=json_set(payload_json,'$.guess',json(?)) WHERE id=?",
                (guess, gate.to_string()),
            )?;
            Ok(())
        })
        .await
    }

    async fn guesses(&self) -> StoreResult<Vec<Compared>> {
        let pool = self.clone();
        (blocking::unblock(move || pool.read(guesses)).await).map_err(Into::into)
    }
}
