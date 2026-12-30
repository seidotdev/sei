//! Accounts that a model's service does not serve for now. What starts by itself waits for them,
//! and goes on in small groups once the time is over. Whoever starts something by hand always gets
//! a try, which is also how it shows that an account works again.
use super::{Result, StoreError, StorePool, project, project::NOW};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId},
    limit::{Reached, Window},
    store::{
        Account, AccountView, AtLimit, FeedCard, Lane, LimitStore, LimitView, Pick, StoreResult,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

/// Without a time from the service, the first wait and the longest, in seconds.
const FIRST: i64 = 60;
const MOST: i64 = 30 * 60;
/// A time further away than this is no time that somebody meant.
const FAR: i64 = 35 * 24 * 60 * 60;
/// How often a used up account without a time is looked at again. Nothing is sent for that.
const LOOK: i64 = 60 * 60;
/// How long one group goes ahead of the next, which is twice as large, in seconds.
const WAVE: i64 = 60;
const WAVES: i64 = 6;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pool {
    harness: String,
    account: Account,
    /// Who was signed in then, for the harness's own login.
    who: Option<String>,
    /// All of them if there is none.
    model: Option<String>,
    hard: bool,
    until: Option<i64>,
    since: i64,
    /// How often it came back at once.
    strikes: u32,
    /// Since when it is tried again, and by how many.
    from: Option<i64>,
    started: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Said {
    harness: String,
    who: Option<String>,
    windows: Vec<Window>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Limits {
    pools: Vec<Pool>,
    said: Vec<Said>,
    /// By harness, whom to ask first. An empty name is the harness's own login.
    first: BTreeMap<String, String>,
}

impl Pool {
    fn closed(&self, now: i64) -> bool {
        self.until.map_or(self.hard, |until| until > now)
    }

    /// When one more may start by itself, if not now.
    fn waits(&self, now: i64) -> Option<i64> {
        if self.closed(now) {
            return Some(self.until.unwrap_or(now + LOOK));
        }
        let from = self.from?;
        let wave = (now - from).max(0) / WAVE;
        let room = 2_u64 << wave.min(WAVES);
        (wave < WAVES && u64::from(self.started) + 1 >= room).then(|| from + (wave + 1) * WAVE)
    }

    fn over(&self, now: i64) -> bool {
        let old = self.until.is_some_and(|until| now - until > FAR);
        old || (!self.closed(now) && self.from.is_some_and(|from| now - from >= WAVES * WAVE))
    }

    fn is_for(&self, harness: &str, account: &Account, who: &Option<String>) -> bool {
        self.harness == harness
            && self.account == *account
            // Somebody else signed in since.
            && (self.account.is_some() || self.who.is_none() || who.is_none() || self.who == *who)
    }

    fn holds(&self, model: Option<&str>) -> bool {
        self.model.is_none() || self.model.as_deref() == model
    }
}

pub(super) fn now(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT unixepoch('now')", [], |r| r.get(0))?)
}

fn load(db: &Connection) -> Result<Limits> {
    let kept: Option<String> = db
        .query_row(
            "SELECT limits_json FROM space_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(match kept {
        Some(kept) => serde_json::from_str(&kept)?,
        None => Limits::default(),
    })
}

/// Who is signed in to the harness itself, as its last turn said.
fn signed_in(db: &Connection, harness: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT account_ref FROM physical_sessions WHERE provider=? AND lane IS NULL AND account_ref IS NOT NULL
             ORDER BY rowid DESC LIMIT 1",
            [harness],
            |r| r.get(0),
        )
        .optional()?)
}

impl Limits {
    fn store(&mut self, tx: &Transaction<'_>, now: i64) -> Result<()> {
        self.pools.retain(|pool| !pool.over(now));
        tx.execute(
            "UPDATE space_state SET limits_json=? WHERE singleton=1",
            [serde_json::to_string(self)?],
        )?;
        Ok(())
    }

    fn of<'a>(
        &'a mut self,
        harness: &'a str,
        account: &'a Account,
        who: &'a Option<String>,
        model: Option<&'a str>,
    ) -> impl Iterator<Item = &'a mut Pool> {
        (self.pools.iter_mut())
            .filter(move |pool| pool.is_for(harness, account, who) && pool.holds(model))
    }

    /// Returns when it is worth to go on.
    fn reach(
        &mut self,
        (harness, account, who): (&str, &Account, &Option<String>),
        model: Option<&str>,
        reached: Reached,
        now: i64,
    ) -> Option<i64> {
        let model = model.filter(|_| !reached.whole).map(str::to_owned);
        let at = (self.pools.iter())
            .position(|p| p.is_for(harness, account, who) && p.model == model)
            .unwrap_or_else(|| {
                self.pools.push(Pool {
                    harness: harness.into(),
                    account: account.clone(),
                    who: who.clone(),
                    model,
                    hard: false,
                    // Over long ago.
                    until: Some(0),
                    since: 0,
                    strikes: 0,
                    from: None,
                    started: 0,
                });
                self.pools.len() - 1
            });
        let pool = &mut self.pools[at];
        let said = (reached.until.filter(|until| *until > now)).map(|until| until.min(now + FAR));
        if pool.closed(now) {
            // Several at once hear the same. Only a later time says more.
            pool.hard |= reached.hard;
            pool.until = pool
                .until
                .max(said)
                .filter(|_| said.is_some() || !reached.hard);
            return pool.until;
        }
        let again = pool.until.is_some_and(|until| now - until < 2 * MOST);
        pool.strikes = if again { pool.strikes + 1 } else { 0 };
        let guess = now + (FIRST << pool.strikes.min(8)).min(MOST);
        pool.until = said.or((!reached.hard).then_some(guess));
        (pool.hard, pool.since, pool.from, pool.started) = (reached.hard, now, None, 0);
        pool.who = who.clone();
        pool.until
    }
}

/// The accounts a turn in this project can use for the harness, in the order they are asked.
fn accounts(
    db: &Connection,
    lanes: &[Lane],
    limits: &Limits,
    project: Option<&str>,
    harness: &str,
) -> Result<Vec<Account>> {
    let grants = match project {
        Some(project) => project::outbound(db, project)?,
        None => Vec::new(),
    };
    // Each request is checked for the model it names.
    let granted = |lane: &&Lane| {
        let of = format!("llm:{}:", lane.name);
        lane.harness == harness && grants.iter().any(|grant| grant.as_str().starts_with(&of))
    };
    let all: Vec<&Lane> = lanes.iter().filter(granted).collect();
    let (spare, usual): (Vec<&Lane>, Vec<&Lane>) = all.into_iter().partition(|lane| lane.fallback);
    let mut found: Vec<Account> = match usual.first() {
        // What was written for one address is not sent to another one.
        Some(first) => (usual.iter().chain(&spare))
            .filter(|lane| lane.url == first.url)
            .map(|lane| Some(lane.name.clone()))
            .collect(),
        None => std::iter::once(None)
            .chain(spare.iter().map(|lane| Some(lane.name.clone())))
            .collect(),
    };
    if let Some(first) = limits.first.get(harness) {
        let first = Some(first.clone()).filter(|name| !name.is_empty());
        if let Some(at) = found.iter().position(|account| *account == first) {
            found.rotate_left(at);
        }
    }
    Ok(found)
}

/// Whether something that nobody started by hand has to wait for an account, and until when. If
/// not, it is counted as started. `keeps` percent of the allowance are left for whoever is there.
pub(super) fn waits(
    tx: &Transaction<'_>,
    lanes: &[Lane],
    project: Option<&str>,
    harness: &str,
    model: Option<&str>,
    keeps: Option<u8>,
) -> Result<Option<i64>> {
    let mut limits = load(tx)?;
    if limits.pools.is_empty() && (keeps.is_none() || limits.said.is_empty()) {
        return Ok(None);
    }
    let (now, who) = (now(tx)?, signed_in(tx, harness)?);
    let mut first: Option<i64> = None;
    for account in accounts(tx, lanes, &limits, project, harness)? {
        let waits = (limits.of(harness, &account, &who, model))
            .filter_map(|pool| pool.waits(now))
            .max();
        let low = (limits.said.iter())
            .filter(|said| account.is_none() && said.harness == harness && said.who == who)
            .flat_map(|said| &said.windows)
            .filter(|window| {
                window.until > now
                    && keeps.is_some_and(|keeps| window.used_percent + u32::from(keeps) > 100)
                    && (window.model.as_ref())
                        .is_none_or(|of| model.is_some_and(|model| model.contains(of.as_str())))
            })
            .map(|window| window.until)
            .max();
        if let Some(until) = waits.max(low) {
            first = Some(first.map_or(until, |first| first.min(until)));
            continue;
        }
        let mut counts = false;
        for pool in limits.of(harness, &account, &who, model) {
            pool.from.get_or_insert(now);
            pool.started += 1;
            counts = true;
        }
        if counts {
            limits.store(tx, now)?;
        }
        return Ok(None);
    }
    Ok(first)
}

fn named(account: &Account) -> String {
    match account {
        Some(name) => format!("the credential {name}"),
        None => "the harness's own login".into(),
    }
}

struct Turn {
    agent: String,
    project: Option<String>,
    harness: String,
    model: Option<String>,
    lane: Account,
    who: Option<String>,
    since: i64,
}

impl Turn {
    fn note(&self, tx: &Transaction<'_>, note: &str) -> Result<()> {
        let agent = self.agent.parse().map_err(|_| StoreError::Reconcile)?;
        super::purge::leave_trace(tx, &agent, note)
    }
}

fn turn(db: &Connection, turn: PhysicalSessionId) -> Result<Turn> {
    Ok(db.query_row(
        "SELECT k.project_id,p.provider,p.model,p.lane,p.account_ref,unixepoch(p.created_at),p.agent_id
         FROM physical_sessions p JOIN agents a ON a.id=p.agent_id LEFT JOIN workspaces k ON k.id=a.workspace_id WHERE p.id=?",
        [turn.to_string()],
        |r| {
            Ok(Turn {
                agent: r.get(6)?,
                project: r.get(0)?,
                harness: r.get(1)?,
                model: r.get(2)?,
                lane: r.get(3)?,
                who: r.get(4)?,
                since: r.get(5)?,
            })
        },
    )?)
}

/// A project, a harness and a model.
type RunsOn = (Option<String>, String, Option<String>);

/// What the next step of a Session would run on.
pub(super) fn next_of(db: &Connection, agent: &str) -> Result<Option<RunsOn>> {
    Ok(db
        .query_row(
            "SELECT k.project_id,p.provider,p.model FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
             LEFT JOIN workspaces k ON k.id=a.workspace_id WHERE a.id=?",
            [agent],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

/// Who pays first for work in this project, if that is not the harness's own login.
pub(super) fn first<'a>(
    db: &Connection,
    lanes: &'a [Lane],
    project: &str,
    harness: &str,
) -> Result<Option<&'a Lane>> {
    let all = accounts(db, lanes, &load(db)?, Some(project), harness)?;
    let name = all.into_iter().next().flatten();
    Ok(name.and_then(|name| lanes.iter().find(|lane| lane.name == name)))
}

fn pick(tx: &Transaction<'_>, lanes: &[Lane], id: PhysicalSessionId) -> Result<Pick> {
    let (limits, of) = (load(tx)?, turn(tx, id)?);
    let project = of.project.as_deref();
    let all = accounts(tx, lanes, &limits, project, &of.harness)?;
    let now = now(tx)?;
    let who = signed_in(tx, &of.harness)?;
    let closed = |account: &Account| {
        (limits.pools.iter()).any(|pool| {
            pool.is_for(&of.harness, account, &who)
                && pool.holds(of.model.as_deref())
                && pool.closed(now)
        })
    };
    let open = all.iter().position(|account| !closed(account));
    let account = all.get(open.unwrap_or_default()).cloned().flatten();
    tx.execute(
        "UPDATE physical_sessions SET lane=? WHERE id=?",
        (&account, id.to_string()),
    )?;
    let before: Option<(String, Account)> = tx
        .query_row(
            "SELECT old.provider,old.lane FROM physical_sessions p JOIN physical_sessions old
               ON old.agent_id=p.agent_id AND old.ordinal<p.ordinal WHERE p.id=? ORDER BY old.ordinal DESC LIMIT 1",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((_, before)) = before.filter(|(harness, before)| {
        *harness == of.harness && *before != account && all.contains(before)
    }) {
        let why = if closed(&before) {
            ", which is at its limit"
        } else {
            ""
        };
        let (now, before) = (named(&account), named(&before));
        let note = format!("From this turn on {now} pays. Before it was {before}{why}.");
        of.note(tx, &note)?;
    }
    Ok(Pick {
        open: open.is_some(),
        account,
    })
}

/// Let what rests look again: something works that did not before.
fn wake(tx: &Transaction<'_>, harness: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE run_steps SET next_wake_at={NOW} WHERE phase='sleeping' AND ended_at IS NULL AND next_wake_at>{NOW}
               AND agent_id IN (SELECT a.id FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id WHERE p.provider=?)"
        ),
        [harness],
    )?;
    Ok(())
}

fn reopen(limits: &mut Limits, now: i64, which: impl Fn(&Pool) -> bool) -> bool {
    let mut any = false;
    for pool in limits
        .pools
        .iter_mut()
        .filter(|p| p.closed(now) && which(p))
    {
        (pool.hard, pool.until, pool.from, pool.started) = (false, Some(now), None, 0);
        any = true;
    }
    any
}

fn said(
    tx: &Transaction<'_>,
    lanes: &[Lane],
    (id, picked): (PhysicalSessionId, Option<Account>),
    reached: Option<Reached>,
    windows: &[Window],
    worked: bool,
) -> Result<AtLimit> {
    let (mut limits, of) = (load(tx)?, turn(tx, id)?);
    if let Some(picked) = picked.filter(|picked| *picked != of.lane) {
        let (before, now) = (named(&picked), named(&of.lane));
        of.note(
            tx,
            &format!("Limit reached during the turn: {now} went on in place of {before}."),
        )?;
    }
    let nothing = reached.is_none() && windows.is_empty();
    if nothing && (!worked || limits.pools.is_empty()) {
        return Ok(AtLimit::default());
    }
    let (now, model) = (now(tx)?, of.model.as_deref());
    if of.lane.is_none() && !windows.is_empty() {
        let kept = limits
            .said
            .iter()
            .position(|said| said.harness == of.harness);
        let new = Said {
            harness: of.harness.clone(),
            who: of.who.clone(),
            windows: windows.to_vec(),
        };
        match kept {
            Some(at) => limits.said[at] = new,
            None => limits.said.push(new),
        }
    }
    let mut told = AtLimit::default();
    if let Some(reached) = reached {
        let who = (of.harness.as_str(), &of.lane, &of.who);
        told.until = limits.reach(who, model, reached, now);
        let project = of.project.as_deref();
        let all = accounts(tx, lanes, &limits, project, &of.harness)?;
        told.other = all.iter().any(|account| {
            !(limits.of(&of.harness, account, &of.who, model)).any(|pool| pool.closed(now))
        });
    } else if worked {
        // One that began before the limit was reached says nothing about it.
        let works = |pool: &Pool| {
            pool.is_for(&of.harness, &of.lane, &of.who)
                && pool.holds(model)
                && pool.since < of.since
        };
        if reopen(&mut limits, now, works) {
            wake(tx, &of.harness)?;
        }
    }
    limits.store(tx, now)?;
    Ok(told)
}

fn used(
    tx: &Transaction<'_>,
    session: AgentId,
    (credential, model): (&str, &str),
    refused: Option<Reached>,
) -> Result<()> {
    let id: String = tx.query_row(
        "SELECT active_physical_session_id FROM agents WHERE id=?",
        [session.to_string()],
        |r| r.get(0),
    )?;
    let of = turn(tx, id.parse().map_err(|_| StoreError::Reconcile)?)?;
    let account = Some(credential.to_owned());
    match refused {
        Some(reached) => {
            let (mut limits, now) = (load(tx)?, now(tx)?);
            let who = (of.harness.as_str(), &account, &None);
            limits.reach(who, Some(model), reached, now);
            limits.store(tx, now)
        }
        None => {
            tx.execute(
                "UPDATE physical_sessions SET lane=? WHERE id=?",
                (credential, &id),
            )?;
            Ok(())
        }
    }
}

/// One for each account that cannot go on, however many runs met that.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let limits = load(db)?;
    if limits.pools.is_empty() {
        return Ok(Vec::new());
    }
    let now = now(db)?;
    let mut cards = Vec::new();
    for pool in limits.pools.iter().filter(|pool| pool.closed(now)) {
        let who = signed_in(db, &pool.harness)?;
        if !pool.is_for(&pool.harness, &pool.account, &who) {
            continue;
        }
        let account = match &pool.account {
            Some(name) => format!("the credential {name}"),
            None => format!("the login of {}", pool.harness),
        };
        let of = (pool.model.as_ref()).map_or(String::new(), |model| format!(" for {model}"));
        let created_at = db.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ',?,'unixepoch')",
            [pool.since],
            |r| r.get(0),
        )?;
        cards.push(FeedCard {
            card_id: format!(
                "limit:{}:{}:{}",
                pool.harness,
                pool.account.as_deref().unwrap_or_default(),
                pool.model.as_deref().unwrap_or_default()
            ),
            kind: "limit".into(),
            version: String::new(),
            // Nobody else can end that.
            needs_you: pool.until.is_none(),
            title: match pool.until {
                Some(_) => format!("{account} is at its limit{of}"),
                None => format!(
                    "{account} is used up{of}; when it is not, `sei account reopen` says so"
                ),
            },
            project_id: None,
            work_item_id: None,
            session_id: None,
            lead: None,
            options: Vec::new(),
            details: json!({ "harness": pool.harness, "account": pool.account, "model": pool.model,
                "until": pool.until }),
            blocks: waiting(db, &pool.harness, &pool.account)?,
            created_at,
        });
    }
    Ok(cards)
}

/// How many runs rest that this account paid for.
fn waiting(db: &Connection, harness: &str, account: &Account) -> Result<i64> {
    Ok(db.query_row(
        &format!(
            "SELECT count(*) FROM run_steps s JOIN agents a ON a.id=s.agent_id JOIN physical_sessions p ON p.id=a.active_physical_session_id
             WHERE s.phase='sleeping' AND s.ended_at IS NULL AND s.next_wake_at>{NOW} AND p.provider=? AND p.lane IS ?"
        ),
        (harness, account),
        |r| r.get(0),
    )?)
}

/// All accounts there are, those of nobody's project included.
fn views(db: &Connection, lanes: &[Lane]) -> Result<Vec<AccountView>> {
    let (limits, now) = (load(db)?, now(db)?);
    let mut harnesses: Vec<String> = db
        .prepare("SELECT DISTINCT provider FROM usage_attempts")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    harnesses.extend(lanes.iter().map(|lane| lane.harness.clone()));
    harnesses.extend(limits.pools.iter().map(|pool| pool.harness.clone()));
    harnesses.sort();
    harnesses.dedup();
    let mut views = Vec::new();
    for harness in harnesses {
        let who = signed_in(db, &harness)?;
        let own = std::iter::once((None, false));
        let keys = lanes.iter().filter(|lane| lane.harness == harness);
        for (account, fallback) in own.chain(keys.map(|l| (Some(l.name.clone()), l.fallback))) {
            let its = |pool: &&Pool| pool.is_for(&harness, &account, &who) && pool.closed(now);
            let (cost_microusd, without_cost) = db.query_row(
                "SELECT sum(u.cost_microusd),count(*)>count(u.cost_microusd) FROM usage_attempts u JOIN physical_sessions p ON p.id=u.attempt_id
                 WHERE u.occurred_at>=strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 day') AND p.provider=? AND p.lane IS ?",
                (&harness, &account),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let first = limits.first.get(&harness);
            views.push(AccountView {
                fallback,
                first: first.is_some_and(|name| name == account.as_deref().unwrap_or_default()),
                limits: (limits.pools.iter().filter(its))
                    .map(|pool| LimitView {
                        model: pool.model.clone(),
                        hard: pool.hard,
                        until: pool.until,
                    })
                    .collect(),
                windows: (limits.said.iter())
                    .filter(|said| account.is_none() && said.harness == harness && said.who == who)
                    .flat_map(|said| said.windows.iter().filter(|w| w.until > now).cloned())
                    .collect(),
                waiting: waiting(db, &harness, &account)?,
                cost_microusd,
                without_cost,
                harness: harness.clone(),
                account,
            });
        }
    }
    Ok(views)
}

fn rotate(tx: &Transaction<'_>, lanes: &[Lane], harness: &str) -> Result<Account> {
    let mut limits = load(tx)?;
    let its = lanes.iter().filter(|lane| lane.harness == harness);
    let (spare, usual): (Vec<&Lane>, Vec<&Lane>) = its.partition(|lane| lane.fallback);
    // Its own login is one of them only where nothing but a fallback stands in for it.
    let own = usual.is_empty().then_some("");
    let keys = usual.iter().chain(&spare).map(|lane| lane.name.as_str());
    let names: Vec<&str> = own.into_iter().chain(keys).collect();
    if names.len() < 2 {
        return Err(StoreError::CannotRun(
            "config.toml has no other account for this harness",
        ));
    }
    let now_first = limits.first.get(harness).map(String::as_str);
    let at = names.iter().position(|name| Some(*name) == now_first);
    let next = names[(at.unwrap_or_default() + 1) % names.len()].to_owned();
    limits.first.insert(harness.into(), next.clone());
    let now = now(tx)?;
    limits.store(tx, now)?;
    Ok(Some(next).filter(|name| !name.is_empty()))
}

impl LimitStore for StorePool {
    async fn pick_account(&self, turn: PhysicalSessionId) -> StoreResult<Pick> {
        let lanes = self.accounts_set().lanes;
        self.queued(move |tx| pick(tx, &lanes, turn)).await
    }

    async fn at_limit(&self, harness: &str, model: &str) -> StoreResult<Vec<Account>> {
        let (pool, harness, model) = (self.clone(), harness.to_owned(), model.to_owned());
        let read = move |db: &Connection| {
            let (limits, now) = (load(db)?, now(db)?);
            let who = signed_in(db, &harness)?;
            let closed = |pool: &&Pool| {
                let its = pool.is_for(&harness, &pool.account, &who);
                its && pool.holds(Some(&model)) && pool.closed(now)
            };
            Ok((limits.pools.iter().filter(closed))
                .map(|pool| pool.account.clone())
                .collect())
        };
        (blocking::unblock(move || pool.read(read)).await).map_err(Into::into)
    }

    async fn account_used(
        &self,
        session: AgentId,
        credential: &str,
        model: &str,
        refused: Option<Reached>,
    ) -> StoreResult<()> {
        let (credential, model) = (credential.to_owned(), model.to_owned());
        self.queued(move |tx| used(tx, session, (&credential, &model), refused))
            .await
    }

    async fn account_said(
        &self,
        turn: PhysicalSessionId,
        picked: Option<Account>,
        reached: Option<Reached>,
        windows: &[Window],
        worked: bool,
    ) -> StoreResult<AtLimit> {
        let (lanes, windows) = (self.accounts_set().lanes, windows.to_vec());
        self.queued(move |tx| said(tx, &lanes, (turn, picked), reached, &windows, worked))
            .await
    }

    async fn accounts(&self) -> StoreResult<Vec<AccountView>> {
        let (pool, lanes) = (self.clone(), self.accounts_set().lanes);
        (blocking::unblock(move || pool.read(|db| views(db, &lanes))).await).map_err(Into::into)
    }

    async fn rotate_account(&self, harness: &str) -> StoreResult<Account> {
        let (lanes, harness) = (self.accounts_set().lanes, harness.to_owned());
        self.queued(move |tx| rotate(tx, &lanes, &harness)).await
    }

    async fn reopen_account(&self, harness: &str, account: Account) -> StoreResult<bool> {
        let harness = harness.to_owned();
        self.queued(move |tx| {
            let (mut limits, now) = (load(tx)?, now(tx)?);
            let its = |pool: &Pool| pool.harness == harness && pool.account == account;
            let any = reopen(&mut limits, now, its);
            if any {
                wake(tx, &harness)?;
                limits.store(tx, now)?;
            }
            Ok(any)
        })
        .await
    }
}
