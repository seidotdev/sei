//! Delivering what a completed Task left: it is put together with what is on its branch, checked
//! as it will be there, and only then is Sei's own line of that branch moved. The user's branch
//! follows when they say so.
use super::*;
use crate::checkpoint::{LINES, kept};
use crate::interaction::invalid;
use sei_plugin::hook::Act;
use sei_store::{DeliveryStore, ProjectStore, TaskStore, sqlite::StorePool};
use sei_types::{
    id::WorkItemId,
    store::{Deliverable, DeliveryIntent, DeliveryView, EffectFact, Passed},
};
use sei_worker::{
    checkout::Member,
    checkpoint::Change,
    delivery::{self, Lines, Together},
    verify::{Status, Verification, freeze, here},
};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// The branch may move while the work is checked. After so many rounds somebody else has to stop.
const ROUNDS: usize = 3;
/// How long a check may take.
const TIME_LIMIT: Duration = Duration::from_secs(600);
/// Why the check of a Task ran again for its delivery, or did not.
const SAME_FILES: &str = "exactly these files passed it before";
const CHECK_CHANGED: &str = "it is not the one that the Task passed";
const ELSEWHERE: &str = "what it passed in is not what is here, or nobody kept that";
const RELEASED: &str = "you said that what it passed in counts";
const MORE_THERE: &str = "the branch has other changes as well";
/// Files of a clash that are named.
const NAMED: usize = 10;

fn conflict(message: impl AsRef<str>) -> SeiError {
    error(ErrorCode::Conflict, message.as_ref())
}

async fn git<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, SeiError> {
    let done = tokio::task::spawn_blocking(f).await.map_err(internal)?;
    done.map_err(|e| match e.kind() {
        io::ErrorKind::InvalidInput => invalid(e.to_string()),
        _ => conflict(e.to_string()),
    })
}

/// Which of the repositories that a Task worked in is meant.
enum Which<'a> {
    /// The only one.
    Only,
    Named(&'a str),
    At(&'a str),
}

/// A branch of another repository than the project's own is written `<its name>:<branch>`. No
/// branch has a colon.
fn split(line: &str) -> (Option<&str>, &str) {
    match line.split_once(':') {
        Some((name, branch)) => (Some(name), branch),
        None => (None, line),
    }
}

/// A Task's finished work in one repository, as a commit that stays.
struct Work {
    lines: Arc<Lines>,
    of: Deliverable,
    /// The repository, and what it is called if it is not the project's own.
    repo: String,
    name: Option<String>,
    /// Its files are all that the check of the Task looks at.
    whole: bool,
    commit: String,
    /// `<task>/<snapshot>`.
    key: String,
    /// What the snapshot itself is, which is what was checked.
    tree: String,
}

impl Work {
    async fn of(shared: &Shared, task: WorkItemId, which: Which<'_>) -> Result<Self, SeiError> {
        let of = shared.store.deliverable(task).await?;
        Self::kept(shared, task, of, which).await
    }

    async fn kept(
        shared: &Shared,
        task: WorkItemId,
        of: Deliverable,
        which: Which<'_>,
    ) -> Result<Self, SeiError> {
        let copies: Vec<Member> = match &of.repositories {
            Some(all) => serde_json::from_value(all.clone()).map_err(internal)?,
            None => vec![Member {
                name: String::new(),
                repo_path: of.project.1.clone(),
                worktree_path: of.checkout.clone(),
                branch: String::new(),
            }],
        };
        let own = |one: &Member| one.repo_path == of.project.1;
        let names = || {
            let names: Vec<_> = copies.iter().map(|one| one.name.as_str()).collect();
            names.join(", ")
        };
        let found = match which {
            Which::Only if copies.len() > 1 => {
                return Err(invalid(format!(
                    "this Task worked in several repositories, and each is delivered by itself; name \
                     one with `--repo`: {}",
                    names()
                )));
            }
            Which::Only => copies.first(),
            Which::At(path) => copies.iter().find(|one| one.repo_path == path),
            Which::Named(name) => copies.iter().find(|one| {
                one.name == name || (of.repositories.is_none() && called(&one.repo_path) == name)
            }),
        };
        let one = found.ok_or_else(|| match which {
            Which::Named(name) => invalid(format!("this Task did not work in {name}")),
            _ => invalid("that Task did not work in this repository"),
        })?;
        let (repo, checkout) = (one.repo_path.clone(), one.worktree_path.clone());
        let name = (!own(one)).then(|| one.name.clone());
        let at = PathBuf::from(&checkout);
        let snapshot = (shared.checkpoints)
            .commit_at(of.snapshot, at.clone())
            .await?;
        let key = format!("{task}/{}", of.snapshot);
        let dir = kept(&shared.path, (of.project.0, &of.project.1), &repo);
        let (project, whole) = (PathBuf::from(&repo), checkout == of.checkout);
        let (as_key, title) = (key.clone(), of.title.clone());
        let (lines, commit, tree) = git(move || {
            let lines = Lines::open(dir)?;
            let commit = lines.keep(&at, &project, (&as_key, &snapshot), &title)?;
            let tree = lines.tree(&commit)?;
            Ok((Arc::new(lines), commit, tree))
        })
        .await?;
        Ok(Self {
            lines,
            of,
            repo,
            name,
            whole,
            commit,
            key,
            tree,
        })
    }

    fn project(&self) -> PathBuf {
        self.repo.clone().into()
    }

    /// Whatever a sandbox was made for holds for the code that comes out of it as well.
    fn sandboxed(&self) -> bool {
        sei_types::sandbox::place(Path::new(&self.of.checkout)).is_some()
    }
}

/// The last part of a path, which a repository goes by.
fn called(path: &str) -> String {
    let name = Path::new(path).file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// What another Task may start from in the repository at `repo` although it is not delivered yet.
/// Returns the commit, and whether it may only be used in a sandbox.
pub(super) async fn early(
    shared: &Shared,
    upstream: WorkItemId,
    project: ProjectId,
    repo: &str,
) -> Result<(String, bool), SeiError> {
    let _used = LINES.read().await;
    let work = Work::of(shared, upstream, Which::At(repo)).await?;
    if work.of.project.0 != project {
        return Err(invalid("that Task is of another project"));
    }
    let (lines, at, key) = (work.lines.clone(), work.project(), work.key.clone());
    let commit = git(move || lines.show_work(&at, &key)).await?;
    Ok((commit, work.sandboxed()))
}

/// The commit of what the files of a Task in the repository at `repo` were at the end of a turn,
/// finished or not.
pub(super) async fn as_left(
    shared: &Shared,
    task: WorkItemId,
    of: Deliverable,
    repo: &str,
) -> Result<String, SeiError> {
    let _used = LINES.read().await;
    let work = Work::kept(shared, task, of, Which::At(repo)).await?;
    let (lines, at, key) = (work.lines.clone(), work.project(), work.key.clone());
    git(move || lines.show_work(&at, &key)).await
}

fn told(view: &DeliveryView, output: Option<String>, files: Vec<Change>) -> Value {
    let mut told = json!(view);
    told["output"] = json!(output.filter(|output| !output.is_empty()));
    told["files"] = json!(files);
    told
}

/// `store` is the one of whoever asks: it refuses if they may not do so any more.
pub(super) async fn deliver(
    shared: &Arc<Shared>,
    store: &StorePool,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    deliver_as(shared, store, params, key, None).await
}

/// What the user lets count, by the card where they said so.
struct Release {
    passed: Passed,
    card: (String, String),
}

/// The user looked at this version of the card of a delivery, whose check failed here, and says that it is
/// enough that exactly this passed it somewhere else. What changed since is checked all the same.
pub(super) async fn release(
    shared: &Arc<Shared>,
    store: &StorePool,
    (id, version): (&str, &str),
    key: String,
) -> Result<Value, SeiError> {
    let of = shared.store.delivery(id).await?;
    let of = of.filter(|of| of.state == "failed");
    let closed = || conflict("this is not open any more");
    let of = of.ok_or_else(closed)?;
    let params = json!({ "work_item_id": of.task_id, "to": of.line });
    let release = Release {
        passed: of.elsewhere.ok_or_else(closed)?,
        card: (id.to_owned(), version.to_owned()),
    };
    deliver_as(shared, store, &params, Some(key), Some(release)).await
}

async fn deliver_as(
    shared: &Arc<Shared>,
    store: &StorePool,
    params: &Value,
    key: Option<String>,
    release: Option<Release>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("a delivery needs an idempotency key"))?;
    let id = params["work_item_id"]
        .as_str()
        .and_then(|id| id.parse().ok());
    let task: WorkItemId = id.ok_or_else(|| invalid("a full Task ID is required"))?;
    let digest = Sha256::digest(key.as_bytes());
    let digest: String = digest[..13].iter().map(|b| format!("{b:02x}")).collect();
    let operation = format!("dlv_{digest}");
    let (named, asked) = match params["to"].as_str().map(split) {
        Some((named, branch)) => (named, Some(branch.to_owned())),
        None => (None, None),
    };
    let which = match (params["repository"].as_str(), named) {
        (Some(one), Some(other)) if one != other => {
            return Err(invalid("name the repository once"));
        }
        (Some(name), _) | (None, Some(name)) => Which::Named(name),
        (None, None) => Which::Only,
    };
    let work = {
        let _used = LINES.read().await;
        Work::of(shared, task, which).await?
    };
    let project = work.project();
    let branch = match asked.filter(|branch| !branch.is_empty()) {
        Some(branch) => branch,
        None => git(move || delivery::branch(&project))
            .await?
            .ok_or_else(|| invalid("the project's folder is on no branch; name one with `--to`"))?,
    };
    let line = match &work.name {
        Some(name) => format!("{name}:{branch}"),
        None => branch,
    };
    if let Some(before) = shared.store.delivery(&operation).await? {
        return match before.task_id == task.to_string() && before.line == line {
            true => Ok(told(&before, None, Vec::new())),
            false => Err(conflict("this key was used for another delivery")),
        };
    }
    for _ in 0..ROUNDS {
        if let Some(done) = round((shared, store), &work, task, &line, &operation, &release).await?
        {
            return Ok(done);
        }
    }
    Err(conflict(format!(
        "{line} moved each time while the work was checked; try again later"
    )))
}

/// `None` if the branch moved meanwhile, so that what was checked is not what would be there.
async fn round(
    (shared, store): (&Arc<Shared>, &StorePool),
    work: &Work,
    task: WorkItemId,
    line: &str,
    operation: &str,
    release: &Option<Release>,
) -> Result<Option<Value>, SeiError> {
    let place = |lines: &Lines, project: &Path, line: &str| {
        io::Result::Ok((lines.at(line)?, lines.base(project, line)?))
    };
    let (lines, project) = (work.lines.clone(), work.project());
    let branch = split(line).1;
    let (to, commit, title, of) = (
        branch.to_owned(),
        work.commit.clone(),
        work.of.title.clone(),
        task.to_string(),
    );
    // The snapshot is in it, so that this goes as well once that is erased.
    let name = format!("{operation}/{}", work.of.snapshot);
    let used = LINES.read().await;
    let (old, base, others, joined, held) = git(move || {
        let (old, base) = place(&lines, &project, &to)?;
        let others = lines.others(&base, &commit, &of)?;
        let joined = lines.join(&project, &base, &commit, &title)?;
        let held = match &joined {
            Together::Commit(new) => Some(lines.hold(new, &name)?),
            Together::Clash(_) => None,
        };
        Ok((old, base, others, joined, held))
    })
    .await?;
    drop(used);
    let _held = held;
    if let Some(other) = others.first() {
        return Err(conflict(format!(
            "it is built on the work of {other}, which was not delivered to {line}; deliver that \
             first"
        )));
    }
    let mut intent = DeliveryIntent {
        operation_id: operation.to_owned(),
        task_id: task,
        line: line.to_owned(),
        repository: work.name.is_some().then(|| work.repo.clone()),
        old: old.clone(),
        new: None,
        snapshot: work.of.snapshot,
        unchecked: false,
        passed: None,
        released: false,
        by_card: release.as_ref().map(|release| release.card.clone()),
    };
    let new = match joined {
        Together::Commit(new) if new == base => {
            return Ok(Some(
                json!({ "task_id": task, "line": line, "state": "there",
                "commit": base }),
            ));
        }
        Together::Commit(new) => new,
        Together::Clash(files) => {
            let named = files
                .iter()
                .take(NAMED)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let more = match files.len() > NAMED {
                true => " and others",
                false => "",
            };
            let why = format!("it changes the same places as what is on {line}: {named}{more}");
            return failed(shared, &intent, &why, None).await.map(Some);
        }
    };
    intent.new = Some(new.clone());
    let (lines, at) = (work.lines.clone(), new.clone());
    let same = git(move || lines.tree(&at)).await? == work.tree;
    let passed = &work.of.passed;
    let there = passed.as_ref().and_then(|p| p.environment.as_ref());
    let as_here = there.is_some() && git(|| Ok(here())).await?.as_ref() == there;
    let agreed = (release.as_ref())
        .is_some_and(|release| there.is_some() && passed.as_ref() == Some(&release.passed));
    let (again, first) = match (same, work.of.checked) {
        (true, true) if passed.is_none() || as_here => (None, String::new()),
        (true, true) if agreed => {
            intent.released = true;
            (None, String::new())
        }
        (true, true) => (
            Some(ELSEWHERE),
            there.map_or(
                "nobody kept where its check passed, and here".into(),
                |there| format!("its check passed on {there}, and here"),
            ),
        ),
        (true, false) => (
            Some(CHECK_CHANGED),
            "the Task has another check since it ran, and".to_owned(),
        ),
        (false, _) => (
            Some(MORE_THERE),
            format!("together with what is on {line},"),
        ),
    };
    intent.unchecked = again.is_none();
    if intent.unchecked || again == Some(ELSEWHERE) {
        intent.passed = passed.clone();
    }
    if again.is_some() {
        let Some(command) = work.of.check.clone() else {
            let why = format!(
                "{line} changed since, and the Task has no check that could show that both work \
                 together"
            );
            return failed(shared, &intent, &why, None).await.map(Some);
        };
        if !work.whole {
            let why = format!(
                "{first} its check needs the other repositories of this Task as well, so it cannot \
                 run again for this one; have the Task run again from what is there now"
            );
            return failed(shared, &intent, &why, None).await.map(Some);
        }
        let checked = check(shared, work, task, new.clone(), command).await?;
        if checked.status == Status::Cancelled {
            return Err(estop::ended(shared));
        }
        if checked.status != Status::Passed {
            let why = format!("{first} {}", checked.reason);
            let output = Some(checked.output);
            return failed(shared, &intent, &why, output).await.map(Some);
        }
    }
    let (lines, from, at) = (work.lines.clone(), base.clone(), new.clone());
    let files = git(move || lines.files(&from, &at)).await?;
    let what = json!({ "task_id": task, "title": work.of.title, "to": line, "from": base,
        "commit": new, "files": files });
    let id = work.of.project.0;
    let agreed = match guards::cleared(shared, id, Act::Deliver, operation, &what).await {
        Ok(agreed) => agreed,
        Err(why) => return failed(shared, &intent, &why, None).await.map(Some),
    };
    let (lines, project, to) = (work.lines.clone(), work.project(), branch.to_owned());
    let used = LINES.read().await;
    if git(move || place(&lines, &project, &to)).await? != (old.clone(), base.clone()) {
        return Ok(None);
    }
    drop(used);
    store.begin_delivery(&intent).await?;
    drop(agreed);
    let (lines, to, at) = (work.lines.clone(), branch.to_owned(), new.clone());
    let fact = git(move || {
        let moved = lines.advance(&to, old.as_deref(), &at);
        Ok(match moved {
            Ok(()) => EffectFact::Arrived(at),
            Err(e) => match seen(&lines, &to, old.as_deref(), &at) {
                EffectFact::NeverArrived(_) => EffectFact::NeverArrived(e.to_string()),
                fact => fact,
            },
        })
    })
    .await?;
    let view = shared.store.delivery_is(operation, fact).await?;
    guards::observed(shared, id, Act::Deliver, operation, &what, &view.state).await;
    let (lines, project, to) = (work.lines.clone(), work.project(), branch.to_owned());
    // It is delivered already; to see it is another matter.
    let _ = git(move || lines.show_line(&project, &to)).await;
    let mut told = told(&view, None, files);
    if work.of.check.is_some() {
        let before = if intent.released {
            RELEASED
        } else {
            SAME_FILES
        };
        told["check"] = json!({ "again": again.is_some(), "why": again.unwrap_or(before) });
    }
    Ok(Some(told))
}

async fn failed(
    shared: &Shared,
    intent: &DeliveryIntent,
    why: &str,
    output: Option<String>,
) -> Result<Value, SeiError> {
    shared.store.delivery_failed(intent, why).await?;
    let view = shared.store.delivery(&intent.operation_id).await?;
    let view = view.ok_or_else(|| conflict("the delivery is gone"))?;
    Ok(told(&view, output, Vec::new()))
}

/// Run the Task's check on `commit`, in a checkout of its own of the kind that the work was done
/// in. It gets none of the project's variables, as after a run.
async fn check(
    shared: &Shared,
    work: &Work,
    task: WorkItemId,
    commit: String,
    command: String,
) -> Result<Verification, SeiError> {
    let (_, redactor) = approved_env(shared, work.of.project.0, &Value::Null).await?;
    let (lines, project, at) = (work.lines.clone(), work.project(), commit.clone());
    let lent = git(move || lines.lend(&project, &at)).await?;
    let trial = shared
        .workspaces
        .trial(
            work.of.project.0,
            work.repo.clone(),
            work.sandboxed(),
            commit,
        )
        .await;
    let trial = match trial {
        Ok(trial) => trial,
        Err(e) => return Ok(Verification::not_run(Status::Unverified, e.message)),
    };
    let root = trial.root.clone();
    let frozen = tokio::task::spawn_blocking(move || freeze(&command, TIME_LIMIT, &root)).await;
    let checked = match frozen.map_err(internal).and_then(|f| f.map_err(internal)) {
        Ok(frozen) => {
            let mut env = sei_worker::process::base_env();
            env.push(("SEI_CLI_RUN".into(), "delivery".into()));
            estop::check(shared, task, &frozen, &trial.root, &env, &redactor).await
        }
        Err(e) => Verification::not_run(Status::Unverified, e.message),
    };
    shared.workspaces.end_trial(&trial).await;
    drop(tokio::task::spawn_blocking(move || drop(lent)).await);
    Ok(checked)
}

/// What the line itself says about a move from `old` to `new` that nobody saw the end of.
fn seen(lines: &Lines, line: &str, old: Option<&str>, new: &str) -> EffectFact {
    match lines.at(line) {
        Ok(at) if at.as_deref() == Some(new) => EffectFact::Arrived(new.into()),
        Ok(at) if at.as_deref() == old && !lines.busy(line) => {
            EffectFact::NeverArrived("Sei ended before it was delivered; deliver it again".into())
        }
        Ok(at) => EffectFact::Unknown(format!(
            "the line is at {} now",
            at.as_deref().unwrap_or("nothing")
        )),
        Err(e) => EffectFact::Unknown(e.to_string()),
    }
}

/// Where the line of a delivery is.
async fn lines_of(
    shared: &Shared,
    project: ProjectId,
    of: &DeliveryView,
) -> Result<PathBuf, SeiError> {
    let root = shared.store.project(project).await?.root_path;
    let repo = of.repository.as_deref().unwrap_or(&root);
    Ok(kept(&shared.path, (project, &root), repo))
}

/// Before anything new is delivered: settle what an earlier daemon left. Nothing is moved.
pub(super) async fn recover(shared: &Shared) -> Result<(), SeiError> {
    for (project, left) in shared.store.deliveries_left().await? {
        let dir = lines_of(shared, project, &left).await?;
        let (line, old, new) = (left.line, left.old, left.commit.unwrap_or_default());
        let fact = git(move || {
            let lines = Lines::open(dir)?;
            Ok(seen(&lines, split(&line).1, old.as_deref(), &new))
        });
        let fact = fact
            .await
            .unwrap_or_else(|e| EffectFact::Unknown(e.message));
        shared.store.delivery_is(&left.operation_id, fact).await?;
    }
    shared.workspaces.end_trials().await
}

/// The user has seen that a delivery did not come to its end. The next one goes on from where the
/// line is, whatever wrote it.
pub(super) async fn over(shared: &Shared, id: &str, version: &str) -> Result<(), SeiError> {
    let of = shared.store.delivery(id).await?;
    shared.store.delivery_seen(id, version).await?;
    let Some(of) = of.filter(|of| of.state == "unknown") else {
        return Ok(());
    };
    let task: WorkItemId = of.task_id.parse().map_err(internal)?;
    let of_task = shared.store.work_items(Some(task)).await?;
    let project = of_task.first().and_then(|task| task.project_id);
    let project = project.ok_or_else(|| invalid("no such Task"))?;
    let dir = lines_of(shared, project, &of).await?;
    git(move || Lines::open(dir)?.unlock(split(&of.line).1)).await
}

/// Without a commit, what is on the line and not on the user's branch. With the one that they
/// looked at, bring their branch there.
pub(super) async fn apply(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let id = project_id(params)?;
    let own = shared.store.project(id).await?.root_path;
    let (named, asked) = match params["line"].as_str().map(split) {
        Some((named, branch)) => (named, Some(branch.to_owned())),
        None => (None, None),
    };
    let named = params["repository"].as_str().or(named);
    let others = shared.store.project_settings(id).await?.repositories;
    let repo = match named {
        Some(name) => {
            let other = others.into_iter().find(|one| one.name == name);
            let other = other.map(|one| one.path);
            other
                .or_else(|| (called(&own) == name).then(|| own.clone()))
                .ok_or_else(|| invalid(format!("the project has no repository {name}")))?
        }
        None => own.clone(),
    };
    let prefix = named.filter(|_| repo != own).map(str::to_owned);
    let root = PathBuf::from(&repo);
    let (dir, at) = (kept(&shared.path, (id, &own), &repo), root.clone());
    let line = git(move || {
        let line = match asked {
            Some(line) => line,
            None => delivery::branch(&at)?.unwrap_or_default(),
        };
        Lines::open(dir)?.show_line(&at, &line)?;
        Ok(line)
    })
    .await?;
    if let Some(commit) = params["commit"].as_str().map(str::to_owned) {
        // No Session may be at work in that folder, nor begin to.
        let _only = match shared.store.checkout_at(&repo).await? {
            Some(checkout) => Some(shared.checkpoints.only(checkout)?),
            None => None,
        };
        let (at, line) = (root.clone(), line.clone());
        git(move || delivery::apply(&at, &line, &commit)).await?;
    }
    let to = line.clone();
    let waiting = git(move || delivery::waiting(&root, &to)).await?;
    let mut told = json!(waiting);
    told["line"] = match prefix {
        Some(name) => json!(format!("{name}:{line}")),
        None => json!(line),
    };
    Ok(told)
}
