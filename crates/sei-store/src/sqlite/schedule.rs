//! When a Task runs by itself. A Task has one next time; those that passed without a run are merged
//! into one note, so nothing is made up for twice however long the machine slept.
use super::{Result, StoreError, graph, project::NOW};
use croner::{
    Cron,
    parser::{CronParser, Seconds, Year},
};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::store::{DueRun, Missed, Schedule, ScheduleView, Timing};
use serde::{Deserialize, Serialize};

/// A run that is later than this is not made up for.
const LATE: SignedDuration = SignedDuration::from_mins(10);
/// The shortest time between two runs, in seconds. A crontab has the same.
const SHORTEST: u32 = 60;
const LONGEST: u32 = 366 * 24 * 60 * 60;
/// How many missed times are counted one by one.
const COUNTED: u32 = 1000;

/// As `trigger_config_json` keeps it.
#[derive(Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    schedule: Schedule,
    /// When it was set, which is what an interval counts from.
    from: String,
    #[serde(default)]
    missed: Option<Missed>,
}

fn stamp(at: Timestamp) -> String {
    at.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn time(text: &str) -> Result<Timestamp> {
    text.parse().map_err(|_| StoreError::Reconcile)
}

const NO_ZONE: StoreError =
    StoreError::CannotRun("there is no such time zone; use a name such as Europe/Paris");

fn cron(expr: &str) -> Result<Cron> {
    let parser = (CronParser::builder().seconds(Seconds::Disallowed))
        .year(Year::Disallowed)
        .build();
    parser.parse(expr).map_err(|_| {
        StoreError::CannotRun(
            "that is no cron expression; it has five fields, such as `0 9 * * 1-5`",
        )
    })
}

impl Kept {
    /// The first time after `now`, if there is one.
    fn after(&self, now: Timestamp) -> Result<Option<Timestamp>> {
        Ok(match &self.schedule.when {
            Timing::Cron { expr, zone } => {
                let cron = cron(expr)?;
                let next = cron.find_next_occurrence(&now.in_tz(zone).map_err(|_| NO_ZONE)?, false);
                next.ok().map(|at| at.timestamp())
            }
            Timing::Every { seconds } => {
                let (from, step) = (time(&self.from)?, i64::from(*seconds));
                let gone = now.duration_since(from).as_secs().div_euclid(step);
                Some(from + SignedDuration::from_secs((gone + 1) * step))
            }
            Timing::Once { at } => Some(time(at)?).filter(|at| *at > now),
        })
    }

    /// The last time until `now`.
    fn until(&self, now: Timestamp) -> Result<Option<Timestamp>> {
        Ok(match &self.schedule.when {
            Timing::Cron { expr, zone } => {
                let cron = cron(expr)?;
                let last =
                    cron.find_previous_occurrence(&now.in_tz(zone).map_err(|_| NO_ZONE)?, true);
                last.ok().map(|at| at.timestamp())
            }
            Timing::Every { seconds } => {
                (self.after(now)?).map(|next| next - SignedDuration::from_secs(i64::from(*seconds)))
            }
            Timing::Once { at } => Some(time(at)?).filter(|at| *at <= now),
        })
    }

    fn miss(&mut self, count: u32, first: &str, last: &str, why: &str) {
        if count == 0 {
            return;
        }
        let before = self.missed.take();
        self.missed = Some(Missed {
            count: count.saturating_add(before.as_ref().map_or(0, |m| m.count)),
            first: before.map_or_else(|| first.to_owned(), |m| m.first),
            last: last.to_owned(),
            why: why.to_owned(),
        });
    }

    fn store(&self, tx: &Transaction<'_>, task: &str, next: Option<Timestamp>) -> Result<()> {
        tx.execute(
            &format!("UPDATE work_items SET trigger_config_json=?,next_run_at=?,updated_at={NOW} WHERE id=?"),
            (serde_json::to_string(self)?, next.map(stamp), task),
        )?;
        Ok(())
    }
}

pub(super) fn set(tx: &Transaction<'_>, task: &str, to: Option<&Schedule>) -> Result<()> {
    let Some(schedule) = to else {
        tx.execute(
            &format!("UPDATE work_items SET trigger_kind='none',trigger_config_json=NULL,next_run_at=NULL,updated_at={NOW} WHERE id=?"),
            [task],
        )?;
        return graph::settle(tx, task);
    };
    let (whole, kind): (bool, String) = tx.query_row(
        "SELECT parent_id IS NULL AND NOT EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=w.id),kind FROM work_items w WHERE id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (kind, repeats) = match (&schedule.when, kind.as_str()) {
        (_, "goal") => {
            return Err(StoreError::CannotRun(
                "a Goal does not run itself; give one of its Tasks a schedule",
            ));
        }
        (Timing::Cron { .. }, _) => ("cron", true),
        (Timing::Every { seconds }, _) => {
            if !(SHORTEST..=LONGEST).contains(seconds) {
                return Err(StoreError::CannotRun(
                    "the time between two runs is one minute at least, and a year at most",
                ));
            }
            ("interval", true)
        }
        (Timing::Once { .. }, _) => ("once", false),
    };
    if repeats && !whole {
        return Err(StoreError::CannotRun(
            "a Task that repeats is never finished, so it is not a part of another one and has no parts",
        ));
    }
    let now = Timestamp::now();
    let kept = Kept {
        schedule: schedule.clone(),
        from: stamp(now),
        missed: None,
    };
    let next = (kept.after(now)?).ok_or(StoreError::CannotRun("that time is already over"))?;
    kept.store(tx, task, Some(next))?;
    tx.execute(
        "UPDATE work_items SET trigger_kind=? WHERE id=?",
        (kind, task),
    )?;
    Ok(())
}

type Row = (String, String, String, bool);

fn due(tx: &Transaction<'_>) -> Result<Vec<DueRun>> {
    let rows: Vec<Row> = tx
        .prepare_cached(&format!(
            "SELECT id,next_run_at,trigger_config_json,bound_agent_id IS NOT NULL FROM work_items
             WHERE lifecycle='open' AND next_run_at<={NOW} ORDER BY next_run_at,id"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let now = Timestamp::now();
    let mut all = Vec::new();
    for (task, first, kept, bound) in rows {
        let mut kept: Kept = serde_json::from_str(&kept)?;
        let from = time(&first)?;
        let last = match kept.until(now) {
            // Its time zone is not known here, as after a move. That stops no other Task.
            Err(StoreError::CannotRun(why)) => {
                kept.miss(1, &first, &first, why);
                kept.store(tx, &task, None)?;
                continue;
            }
            last => last?.unwrap_or(from).max(from),
        };
        let on_time = now.duration_since(last) <= LATE;
        // One of them runs if it still can. The others were merged into it.
        let (mut count, mut at, mut before) = (0, from, from);
        while count < COUNTED && (at < last || (at == last && !on_time)) {
            count += 1;
            before = at;
            match kept.after(at)? {
                Some(next) => at = next,
                None => break,
            }
        }
        let missed = if on_time { stamp(before) } else { stamp(last) };
        kept.miss(
            count,
            &first,
            &missed,
            "Sei did not run at that time, or the machine slept",
        );
        if !on_time {
            kept.store(tx, &task, kept.after(now)?)?;
            continue;
        }
        if count > 0 {
            kept.store(tx, &task, Some(last))?;
        }
        let mut run = kept.schedule.run;
        if bound {
            // It goes on where it is, also if somebody moved it to another harness since.
            run = serde_json::json!({ "pass_env": run["pass_env"] });
        }
        all.push(DueRun {
            task_id: task.parse().map_err(|_| StoreError::Reconcile)?,
            at: stamp(last),
            run,
        });
    }
    Ok(all)
}

fn kept(tx: &Transaction<'_>, task: &str, at: &str) -> Result<Option<Kept>> {
    let kept: Option<String> = tx
        .query_row(
            "SELECT trigger_config_json FROM work_items WHERE id=? AND next_run_at=? AND lifecycle='open'",
            (task, at),
            |r| r.get(0),
        )
        .optional()?;
    Ok(kept.map(|kept| serde_json::from_str(&kept)).transpose()?)
}

fn skip(tx: &Transaction<'_>, due: &DueRun, why: &str) -> Result<()> {
    let task = due.task_id.to_string();
    // It was changed meanwhile, or this was said before.
    let Some(mut kept) = kept(tx, &task, &due.at)? else {
        return Ok(());
    };
    kept.miss(1, &due.at, &due.at, why);
    let next = kept.after(Timestamp::now().max(time(&due.at)?))?;
    kept.store(tx, &task, next)
}

/// A run for the time `at` is admitted: that time is over from here on. Returns what it makes up
/// for.
pub(super) fn went(tx: &Transaction<'_>, task: &str, at: &str) -> Result<Option<Missed>> {
    let mut kept = kept(tx, task, at)?.ok_or(StoreError::CannotRun("that time is over"))?;
    let missed = kept.missed.take();
    let next = kept.after(Timestamp::now().max(time(at)?))?;
    kept.store(tx, task, next)?;
    Ok(missed)
}

/// When the next one is due.
pub(super) fn next(db: &Connection) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT min(next_run_at) FROM work_items WHERE lifecycle='open' AND next_run_at IS NOT NULL",
        [],
        |r| r.get(0),
    )?)
}

pub(super) fn view(kept: Option<String>, next: Option<String>) -> Option<ScheduleView> {
    let kept: Kept = serde_json::from_str(&kept?).ok()?;
    Some(ScheduleView {
        schedule: kept.schedule,
        next_run_at: next,
        missed: kept.missed,
    })
}

impl super::StorePool {
    pub(super) async fn schedules_due(&self) -> sei_types::store::StoreResult<Vec<DueRun>> {
        self.queued(due).await
    }

    pub(super) async fn schedule_skipped(
        &self,
        due: &DueRun,
        why: &str,
    ) -> sei_types::store::StoreResult<()> {
        let (due, why) = (due.clone(), why.to_owned());
        self.queued(move |tx| skip(tx, &due, &why)).await
    }
}
