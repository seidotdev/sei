//! One Task given to several at the same time. All of them begin at one commit. What each left is
//! judged by the check as it was then, in a checkout that none of them ever saw, and a person says
//! with which one to go on.
use super::*;
use crate::checkpoint::{LINES, kept};
use crate::interaction::invalid;
use sei_store::{ProjectStore, RaceStore, StopStore, TaskStore};
use sei_types::{
    id::WorkItemId,
    store::{Choice, DelegatedSession, Judged, RaceNeeds, RaceStart, RaceView, Trial},
};
use sei_worker::{
    checkpoint as snapshots,
    delivery::{Lines, commit_at},
    verify::{self, Check, Status, freeze},
};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// How long the check may take each time.
const TIME_LIMIT: Duration = Duration::from_secs(600);

pub(super) async fn disk<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, SeiError> {
    let done = tokio::task::spawn_blocking(f).await.map_err(internal)?;
    done.map_err(|e| error(ErrorCode::Conflict, &e.to_string()))
}

/// Harnesses, each with the model it is to use if one is named: `codex` or `claude:opus`.
pub(crate) fn candidates(named: &Value) -> Result<Vec<Choice>, SeiError> {
    let wrong = || invalid("name two or three harnesses, such as `codex` and `claude:opus`");
    let named: Vec<String> = serde_json::from_value(named.clone()).map_err(|_| wrong())?;
    if !(2..=3).contains(&named.len()) {
        return Err(wrong());
    }
    named.iter().map(|named| harness(named)).collect()
}

pub(crate) fn harness(named: &str) -> Result<Choice, SeiError> {
    let (provider, name) = match named.trim().split_once(':') {
        Some((provider, name)) => (provider, Some(name)),
        None => (named.trim(), None),
    };
    if provider.is_empty() {
        return Err(invalid("name a harness, such as `codex` or `claude:opus`"));
    }
    Ok(Choice {
        provider: provider.into(),
        model: model(&json!({ "model": name }))?,
        effort: None,
    })
}

fn task(params: &Value) -> Result<WorkItemId, SeiError> {
    let id = params["work_item_id"]
        .as_str()
        .and_then(|id| id.parse().ok());
    id.ok_or_else(|| invalid("a full Task ID is required"))
}

pub(super) async fn start(
    shared: &Arc<Shared>,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("a race needs an idempotency key"))?;
    let named = candidates(&params["with"])?;
    let view = begin(shared, task(params)?, named, params, &key).await?;
    Ok(json!(view))
}

/// Nothing begins that could look like it was found independently and was not.
fn not_alone(e: SeiError) -> SeiError {
    let message = format!(
        "{}. Without a sandbox each candidate could see what the others do; `--no-sandbox` starts \
         them all the same, in ordinary checkouts, and the race then says so",
        e.message.trim_end_matches('.')
    );
    SeiError { message, ..e }
}

/// Give the Task to all of them. What keeps one from starting does not keep the others.
pub(super) async fn begin(
    shared: &Arc<Shared>,
    id: WorkItemId,
    candidates: Vec<Choice>,
    params: &Value,
    key: &str,
) -> Result<RaceView, SeiError> {
    let of = shared.store.work_items(Some(id)).await?.pop();
    let of = of.ok_or_else(|| invalid("no such Task"))?;
    let project = of
        .project_id
        .ok_or_else(|| invalid("a Goal cannot be a race; one of its Tasks can"))?;
    let repairs = match &params["repair_attempts"] {
        Value::Null => u64::from(of.verify.is_some()),
        n => (n.as_u64().filter(|n| *n <= 1))
            .ok_or_else(|| invalid("in a race each candidate gets one repair at most"))?,
    };
    let included: Vec<String> = match &params["include"] {
        Value::Null => Vec::new(),
        list => serde_json::from_value(list.clone()).map_err(|_| invalid("include lists files"))?,
    };
    let (_, redactor) = approved_env(shared, project, params).await?;
    let own = shared.store.project(project).await?.root_path;
    let root = PathBuf::from(&own);
    let from = params["from"].as_str().unwrap_or("HEAD").to_owned();
    // Said again after a lost answer, it is still the same start.
    let name = Sha256::digest(key.as_bytes());
    let name: String = name[..13].iter().map(|b| format!("{b:02x}")).collect();
    let (at, take) = (root.clone(), included.clone());
    let (commit, left_out) = disk(move || {
        let commit = commit_at(&at, &format!("refs/sei/starts/{name}"))?;
        let mut left = snapshots::uncommitted(&at)?;
        let within = |path: &String| {
            (take.iter()).any(|t| {
                let t = t.trim_start_matches("./").trim_end_matches('/');
                t == "." || path == t || path.strip_prefix(t).is_some_and(|p| p.starts_with('/'))
            })
        };
        let taken: Vec<String> = left.extract_if(.., |path| within(path)).collect();
        if taken.is_empty() && !take.is_empty() && commit.is_none() {
            return Err(io::Error::other(
                "nothing there was changed, so there is nothing to include",
            ));
        }
        let commit = match commit {
            Some(commit) => commit,
            None => {
                let from = commit_at(&at, &from)?
                    .ok_or_else(|| io::Error::other(format!("there is no commit {from}")))?;
                match taken.is_empty() {
                    true => from,
                    false => snapshots::with_paths(&at, &from, &taken, &name)?,
                }
            }
        };
        Ok((commit, left))
    })
    .await?;
    // Ordinary checkouts share one Git repository, in which each could see what the others do.
    let sandbox = params["sandbox"] != false || of.outside;
    if sandbox && of.verify.is_none() {
        let trial = (shared.workspaces).trial(project, own.clone(), true, commit.clone());
        let trial = trial.await.map_err(not_alone)?;
        shared.workspaces.end_trial(&trial).await;
    }
    let check = match (of.verify.as_ref()).and_then(|check| check["command"].as_str()) {
        Some(command) => {
            // Frozen in a checkout of the start itself, not in the user's folder as it is now.
            let trial = (shared.workspaces)
                .trial(project, own.clone(), sandbox, commit.clone())
                .await
                .map_err(|e| if sandbox { not_alone(e) } else { e })?;
            let (command, root) = (command.to_owned(), trial.root.clone());
            let frozen = disk(move || freeze(&command, TIME_LIMIT, &root)).await;
            shared.workspaces.end_trial(&trial).await;
            Some(serde_json::to_value(frozen?).map_err(internal)?)
        }
        None => None,
    };
    let start = RaceStart {
        start: commit,
        left_out,
        included,
        fails_now: params["fails_now"] == true,
        auto_pick: params["auto_pick"] == true,
        sandbox,
        repairs,
        check,
        candidates,
    };
    let tasks = shared.store.begin_race(key, id, &start).await?;
    drop(redactor);
    for (task, choice) in tasks.iter().zip(&start.candidates) {
        let asked = json!({ "work_item_id": task, "harness": choice.provider, "model": choice.model,
            "effort": choice.effort, "pass_env": params["pass_env"], "background": true });
        match tasks::accept_run(shared, &asked, Some(format!("{key}/{task}")), false).await {
            Ok((_, launch)) => bots::go(shared, launch),
            Err(e) => shared.store.not_started(*task, &e.message).await?,
        }
    }
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    view(shared, id).await
}

async fn view(shared: &Shared, id: WorkItemId) -> Result<RaceView, SeiError> {
    let race = shared.store.race(id).await?;
    race.ok_or_else(|| invalid("this Task is no race"))
}

pub(super) async fn get(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    Ok(json!(view(shared, task(params)?).await?))
}

pub(super) async fn auto_pick(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let on = params["on"].as_bool();
    let on = on.ok_or_else(|| invalid("on is true or false"))?;
    let id = task(params)?;
    shared.store.race_auto_pick(id, on).await?;
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    get(shared, params).await
}

/// A person, or their device, goes on with one of them. `store` checks what the device may do.
pub(super) async fn pick(
    shared: &Arc<Shared>,
    store: &StorePool,
    (by, key): (&str, &str),
    candidate: WorkItemId,
    seen: &str,
    stop_others: bool,
) -> Result<Value, SeiError> {
    let stop = (store.race_pick(by, key, candidate, seen, stop_others)).await?;
    // Nobody waits for that. What did not stop by then is still shown, and still counts.
    for other in stop {
        shared.update(|life| life.turns += 1);
        let own = shared.clone();
        shared.turns.lock().unwrap().spawn(async move {
            match tasks::stop(&own, other).await {
                Ok(left) if left.is_empty() => {}
                Ok(_) => crate::log!("sei: {other} was not seen to stop"),
                Err(e) => crate::log!("sei: {other} was not stopped: {}", e.message),
            }
            own.update(|life| life.turns -= 1);
        });
    }
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    let task = shared.store.work_items(Some(candidate)).await?.pop();
    let race = task.and_then(|task| task.parent_id?.parse().ok());
    let race = race.ok_or_else(|| invalid("no such Task"))?;
    Ok(json!(view(shared, race).await?))
}

pub(super) async fn picked(
    shared: &Arc<Shared>,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("a choice needs an idempotency key"))?;
    let seen = params["version"].as_str().unwrap_or_default();
    let stop = params["stop_others"] == true;
    pick(
        shared,
        &shared.store,
        ("host", &key),
        task(params)?,
        seen,
        stop,
    )
    .await
}

pub(super) async fn unpick(
    shared: &Arc<Shared>,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("a choice needs an idempotency key"))?;
    shared
        .store
        .race_unpick("host", &key, task(params)?)
        .await?;
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    get(shared, params).await
}

/// Whether the candidate gets another turn for the check that just failed. Nobody repairs what
/// was broken before anybody began, unless that is what the race is about.
pub(super) async fn may_repair(
    shared: &Shared,
    session: &DelegatedSession,
) -> Result<bool, SeiError> {
    let Some((task, seat)) = shared.store.seat_of(session.session_id.agent()).await? else {
        return Ok(true);
    };
    if seat.repairs == 0 {
        return Ok(false);
    }
    let race = view(shared, seat.race).await?;
    if !race.fails_now {
        let only = shared.one_race(seat.race);
        let _only = only.lock().await;
        at_start(shared, seat.race).await?;
        let race = view(shared, seat.race).await?;
        if race.baseline.is_none_or(|start| start.status != "passed") {
            return Ok(false);
        }
    }
    shared.store.race_repair(task).await
}

/// Find out once how the check ends at the start. One at a time looks at a race.
async fn at_start(shared: &Shared, race: WorkItemId) -> Result<(), SeiError> {
    let of = view(shared, race).await?;
    let (None, Some(check)) = (&of.baseline, frozen(shared, race).await?) else {
        return Ok(());
    };
    let found = match judge(shared, &of, &of.start, &check, None).await {
        Ok(judged) => judged.trials.into_iter().next(),
        Err(e) => Some(not_run(&e.message)),
    };
    match found.filter(|found| found.status != "cancelled") {
        Some(found) => shared.store.race_start_is(race, &found).await,
        None => Err(super::estop::ended(shared)),
    }
}

async fn frozen(shared: &Shared, race: WorkItemId) -> Result<Option<Check>, SeiError> {
    let check = shared.store.race_check(race).await?;
    check
        .map(serde_json::from_value)
        .transpose()
        .map_err(internal)
}

fn not_run(why: &str) -> Trial {
    Trial {
        status: "unverified".into(),
        reason: why.to_owned(),
        ..Trial::default()
    }
}

/// Run the check on `commit` in a new checkout, with the check's own files as they were at the
/// start and without tests that were added since. Those are run after it, for what they say.
async fn judge(
    shared: &Shared,
    race: &RaceView,
    commit: &str,
    check: &Check,
    mut judged: Option<Judged>,
) -> Result<Judged, SeiError> {
    let id: WorkItemId = race.task_id.parse().map_err(internal)?;
    let project = race.project_id.ok_or_else(|| invalid("no such Task"))?;
    let (_, redactor) = approved_env(shared, project, &Value::Null).await?;
    let trial = (shared.workspaces)
        .trial(
            project,
            race.root_path.clone(),
            race.sandbox,
            commit.to_owned(),
        )
        .await?;
    let done = async {
        let (root, project, start, pins) = (
            trial.root.clone(),
            PathBuf::from(&race.root_path),
            race.start.clone(),
            check.clone(),
        );
        let (changed, added) = disk(move || {
            let changed = verify::changed_pins(&pins, &root);
            let added = verify::added_tests(&pins, &root)?;
            snapshots::put_back(&project, &start, &[&changed[..], &added].concat(), &root)?;
            Ok((changed, added))
        })
        .await?;
        let mut judged = judged.take().unwrap_or_default();
        let ran = try_out(shared, id, &trial.root, check, &redactor).await?;
        let status = |ran: &verify::Verification| {
            json!(ran.status)
                .as_str()
                .unwrap_or("unverified")
                .to_owned()
        };
        if !added.is_empty() && ran.status != Status::Cancelled {
            let (root, at, paths) = (trial.root.clone(), commit.to_owned(), added.clone());
            disk(move || snapshots::put_back(&root, &at, &paths, &root)).await?;
            let with = try_out(shared, id, &trial.root, check, &redactor).await?;
            judged.with_added = Some(status(&with));
        }
        (judged.changed, judged.added) = (changed, added);
        judged.trials = vec![Trial {
            status: status(&ran),
            reason: ran.reason,
            output: ran.output,
            duration_ms: ran.duration_ms,
        }];
        Ok(judged)
    };
    let done = done.await;
    shared.workspaces.end_trial(&trial).await;
    done
}

async fn try_out(
    shared: &Shared,
    race: WorkItemId,
    root: &Path,
    check: &Check,
    redactor: &Arc<sei_worker::stream::Redactor>,
) -> Result<verify::Verification, SeiError> {
    // What one candidate's check leaves behind there must not help or hinder the next.
    let own = std::env::temp_dir().join(format!("sei-race-{}", ulid::Ulid::generate()));
    std::fs::create_dir(&own).map_err(internal)?;
    let mut env = sei_worker::process::base_env();
    env.retain(|(name, _)| name != "TMPDIR");
    env.push(("TMPDIR".into(), own.clone().into()));
    env.push(("SEI_CLI_RUN".into(), "race".into()));
    let ran = super::estop::check(shared, race, check, root, &env, redactor).await;
    let _ = std::fs::remove_dir_all(&own);
    Ok(ran)
}

/// Judge what this candidate left.
async fn candidate(
    shared: &Shared,
    race: &RaceView,
    task: WorkItemId,
    snapshot: sei_types::id::CheckpointId,
    checkout: String,
) -> Result<(), SeiError> {
    let check = frozen(shared, race.task_id.parse().map_err(internal)?).await?;
    let check = check.ok_or_else(|| invalid("this race has no check"))?;
    let project = race.project_id.ok_or_else(|| invalid("no such Task"))?;
    let (commit, _) = shared.checkpoints.commit_of(snapshot).await?;
    let dir = kept(&shared.path, (project, &race.root_path), &race.root_path);
    let (at, root, title, start) = (
        PathBuf::from(checkout),
        PathBuf::from(&race.root_path),
        race.title.clone(),
        race.start.clone(),
    );
    let name = format!("{task}/{snapshot}");
    let used = LINES.read().await;
    let (lent, commit, judged) = disk(move || {
        let lines = Lines::open(dir)?;
        let commit = lines.keep(&at, &root, (&name, &commit), &title)?;
        let lent = lines.lend(&root, &commit)?;
        let changes = snapshots::changes(&root, &start, &commit)?;
        let judged = Judged {
            tree: lines.tree(&commit)?,
            files: changes.len(),
            insertions: changes.iter().filter_map(|c| c.insertions).sum(),
            deletions: changes.iter().filter_map(|c| c.deletions).sum(),
            ..Judged::default()
        };
        Ok((lent, commit, judged))
    })
    .await?;
    drop(used);
    let done = judge(shared, race, &commit, &check, Some(judged.clone())).await;
    drop(tokio::task::spawn_blocking(move || drop(lent)).await);
    let judged = done.unwrap_or_else(|e| Judged {
        trials: vec![not_run(&e.message)],
        ..judged
    });
    let mut all = (judged.trials.iter()).map(|trial| trial.status.as_str());
    match all.any(|of| of == "cancelled") || judged.with_added.as_deref() == Some("cancelled") {
        // The next daemon does it, or this one once the stop is released.
        true => Err(moved_on()),
        false => shared.store.race_judged(task, snapshot, &judged).await,
    }
}

/// Find out what is still missing about each race, one thing after the other: two checks of one
/// race at once could be in each other's way.
pub(super) async fn look(shared: &Arc<Shared>) -> Result<(), SeiError> {
    for race in shared.store.races_due().await? {
        let own = format!("race/{race}");
        if !shared.looks.lock().unwrap().insert(own.clone()) {
            continue;
        }
        shared.update(|life| life.turns += 1);
        let shared = shared.clone();
        let turns = shared.clone();
        turns.turns.lock().unwrap().spawn(async move {
            let done = find_out(&shared, race).await;
            if let Err(e) = done
                && e.code != ErrorCode::DaemonShuttingDown
            {
                crate::log!("sei: the race {race} was not looked at: {}", e.message);
            }
            shared.looks.lock().unwrap().remove(&own);
            shared.update(|life| (life.turns, life.resting) = (life.turns - 1, true));
            // One of them may wait for a review now.
            shared.alarm.notify_one();
        });
    }
    Ok(())
}

async fn find_out(shared: &Shared, race: WorkItemId) -> Result<(), SeiError> {
    let only = shared.one_race(race);
    let _only = only.lock().await;
    while let Some(needs) = shared.store.race_needs(race).await? {
        // It is due again once the stop is released.
        if *shared.closing.borrow() || shared.store.work_stopped(race).await? {
            return Ok(());
        }
        match needs {
            RaceNeeds::Start => at_start(shared, race).await?,
            RaceNeeds::Candidate {
                task,
                snapshot,
                checkout,
            } => {
                let of = view(shared, race).await?;
                if let Err(e) = candidate(shared, &of, task, snapshot, checkout).await {
                    if e.code == ErrorCode::DaemonShuttingDown {
                        return Err(e);
                    }
                    let judged = Judged {
                        trials: vec![not_run(&e.message)],
                        ..Judged::default()
                    };
                    shared.store.race_judged(task, snapshot, &judged).await?;
                }
            }
        }
    }
    shared.store.race_settle(race).await
}
