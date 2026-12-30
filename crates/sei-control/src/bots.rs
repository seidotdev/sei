//! What a Bot sees and may ask for during its turn, and which projects a text names. The model
//! only suggests: what comes of a suggestion is decided after the turn, without it.
use crate::interaction::invalid;
use sei_store::{
    BotStore, DutyStore, FeedStore, FlowStore, MemoryStore, ProjectStore, TaskStore,
    sqlite::StorePool,
};
use sei_types::{
    error::SeiError,
    id::{AgentId, PhysicalSessionId, ProjectId},
    memory::Note,
    store::{
        BotView, ConflictSide, DelegatedSession, Proposal, RegisteredProject, SliceReader, Subject,
        Woken,
    },
};
use sei_worker::stream::Redactor;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Most Tasks one look at the board shows, newest first, and most paused work of plugins, the
/// oldest first.
const MOST_TASKS: usize = 50;
/// Most text of a run's report on the board, in bytes.
const REPORT: usize = 2000;
/// Most text of the whole board, in bytes. Codex 0.180 cuts the middle out of what is above 40,000.
const BOARD: usize = 36 * 1024;

const FROM_OUTSIDE: &str = "(written by somebody outside, so only the user sees it)";

type Project = (RegisteredProject, String);

/// Answer a tool that only a Bot has, for the turn that runs.
pub async fn answer(
    store: &StorePool,
    session: &DelegatedSession,
    redactor: &Arc<Redactor>,
    tool: Option<&str>,
    asked: &Value,
) -> Result<Value, SeiError> {
    let id = session.session_id.to_string();
    let bot = store.bots(Some(&id)).await?.pop();
    let bot = bot.ok_or_else(|| invalid("no such tool"))?;
    let projects = its_projects(store, &bot).await?;
    match tool {
        Some("sei_board") => {
            let mut board = board(store, &bot, &projects).await?;
            let paused = store.retriable_flows(bot.id, MOST_TASKS as u32).await?;
            board["paused_workflows"] = json!(paused);
            let tasks = board["tasks"].as_array().into_iter().flatten();
            let reports = tasks.filter_map(|task| {
                let size = task["last_report"].to_string().len();
                Some((task["id"].as_str()?.to_owned(), size))
            });
            let turn = session.physical_session_id;
            let (woken, left) = store.woken_for(turn, reports.collect()).await?;
            board["waiting"] = json!(woken);
            if left > 0 {
                board["remaining_unread_duties"] = json!(left);
            }
            shorten(&mut board, &woken);
            // A report is the text of its project, which a note of the Bot could carry elsewhere.
            let tasks = board["tasks"].as_array().into_iter().flatten();
            let read = tasks.filter(|task| !task["last_report"].is_null());
            let read = read.filter_map(|task| task["id"].as_str()?.parse().ok());
            store.read_tasks(turn, read.collect()).await?;
            Ok(board)
        }
        // The answer is kept with the call in the Bot's history, which is the record of it.
        Some("sei_retry_workflow") => {
            let flow = asked["flow"].as_str().and_then(|id| id.parse().ok());
            let flow = flow.ok_or_else(|| {
                invalid("name the work by its ID in `paused_workflows` of sei_board")
            })?;
            let turn = session.physical_session_id;
            let came = store.retry_flow(turn, flow).await?;
            let mut told = json!({ "flow_id": came.flow_id, "grant_id": came.grant_id });
            match came.refused {
                Some(why) => {
                    told["state"] = json!("refused");
                    told["why"] = json!(why);
                }
                None => {
                    told["state"] = json!("accepted");
                    told["note"] = json!(
                        "Its step is tried once, after this turn, so nobody knows yet how it ends. \
                         If it fails, the user decides."
                    );
                }
            }
            Ok(told)
        }
        Some("sei_continue_task") => {
            let task = asked["task"].as_str().and_then(|id| id.parse().ok());
            let task = task.ok_or_else(|| invalid("name the Task by its ID"))?;
            store.goes_on(session.physical_session_id, task).await?;
            Ok(
                json!({ "work_item_id": task, "state": "goes on after this turn",
                "note": "Sei checks everything again then, and tells you if it could not start." }),
            )
        }
        Some("sei_propose_task") => propose(store, session, redactor, &projects, asked).await,
        Some("sei_remember") => {
            let project = match asked["project"].as_str().map(str::trim) {
                None | Some("") => None,
                Some(_) => Some(one_of(&projects, asked)?),
            };
            let text = redactor
                .all(asked["note"].as_str().unwrap_or_default())
                .text;
            let replaces = asked["replaces"].as_str().map(str::trim);
            let replaces = replaces.filter(|name| !name.is_empty()).map(str::to_owned);
            let turn = session.physical_session_id;
            Ok(note(&store.remember(turn, &text, project, replaces).await?))
        }
        Some("sei_recall") => {
            let topic = asked["topic"].as_str().unwrap_or_default().trim();
            let memory = store.memory_for(bot.id).await?;
            let found = memory.notes.iter();
            let found = found.filter(|note| note.topic.as_deref() == Some(topic));
            let found: Vec<Value> = found.map(note).collect();
            match found.is_empty() {
                true => Err(invalid("there are no notes on that topic")),
                false => Ok(json!({ "notes": found })),
            }
        }
        Some("sei_report_conflict") => conflict(store, session, redactor, asked).await,
        _ => Err(invalid("no such tool")),
    }
}

/// Make the board fit: first the oldest reports go, then the oldest Tasks. What the Bot was woken for
/// goes last.
fn shorten(board: &mut Value, woken: &[Woken]) {
    let mut over = board.to_string().len().saturating_sub(BOARD);
    let Some(tasks) = board["tasks"].as_array_mut() else {
        return;
    };
    let its = |task: &Value| {
        let is = |id: &String| task["id"] == **id;
        (woken.iter()).any(|w| is(&w.work_item_id) || w.parts.iter().any(is))
    };
    let without_report = |tasks: &mut Vec<Value>, of_woken: bool, over: &mut usize| {
        for task in tasks.iter_mut().rev() {
            if *over > 0 && its(task) == of_woken && task["last_report"].is_string() {
                let had = task.to_string().len();
                task["last_report"] = Value::Null;
                task["report_left_out"] = json!(true);
                *over = over.saturating_sub(had.saturating_sub(task.to_string().len()));
            }
        }
    };
    without_report(tasks, false, &mut over);
    let mut gone = false;
    for at in (0..tasks.len()).rev() {
        if over > 0 && !its(&tasks[at]) {
            over = over.saturating_sub(tasks.remove(at).to_string().len());
            gone = true;
        }
    }
    without_report(tasks, true, &mut over);
    if gone {
        board["more"] = json!(true);
    }
}

/// A note as a model sees it.
pub fn note(note: &Note) -> Value {
    let mut shown = json!({ "name": note.name(), "note": note.text });
    if let Some(project) = note.project_id {
        shown["only_for_project"] = json!(project);
    }
    shown
}

/// Who reads, and whose history, when a Bot asks about a Task. The read itself decides if it may.
pub async fn about(
    store: &StorePool,
    turn: PhysicalSessionId,
    task: &Value,
) -> Result<(SliceReader, AgentId), SeiError> {
    let task = task.as_str().and_then(|id| id.parse().ok());
    let task = task.ok_or_else(|| invalid("name the Task by its ID"))?;
    let found = store.work_items(Some(task)).await?.pop();
    let session = found.and_then(|task| task.session_id);
    store.read_tasks(turn, vec![task]).await?;
    Ok((
        SliceReader::Task { turn, task },
        session.ok_or_else(not_yours)?,
    ))
}

/// The same for a Task it may not read, one that never ran, and an entry that is not of it.
pub fn not_yours() -> SeiError {
    invalid(
        "that is not in a Task's history that the user let you read; `sei bot set --read-diary` \
         does that. sei_board has what a Task's last run reported",
    )
}

async fn its_projects(store: &StorePool, bot: &BotView) -> Result<Vec<Project>, SeiError> {
    let mut projects = store.projects().await?;
    projects.retain(|(p, _)| bot.projects.contains(&p.project_id));
    Ok(projects)
}

/// The board, for somebody who only looks.
pub async fn overview(store: &StorePool, bot: &BotView) -> Result<Value, SeiError> {
    board(store, bot, &its_projects(store, bot).await?).await
}

async fn board(store: &StorePool, bot: &BotView, projects: &[Project]) -> Result<Value, SeiError> {
    let mut reports = store.reports(bot.id).await?;
    let mut tasks = store.work_items(None).await?;
    tasks.retain(|task| task.bot_id == Some(bot.id));
    let more = tasks.len() > MOST_TASKS;
    let tasks = tasks.into_iter().take(MOST_TASKS).map(|task| {
        let last = task.runs.first();
        let report = reports.remove(&task.id).unwrap_or_default();
        let said = report.said.map(|mut text| {
            text.truncate(text.floor_char_boundary(REPORT));
            text
        });
        // What strangers wrote never gets into a Bot's own conversation.
        let title = match task.outside {
            true => FROM_OUTSIDE,
            false => &task.title,
        };
        json!({ "id": task.id, "title": title, "project": task.project_id, "goal": task.goal_id,
            "state": task.lifecycle, "plan": task.plan_status, "waits_for": task.held_back,
            "last_run": last.map(|run| json!({ "running": run.outcome.is_none(),
                "outcome": run.outcome, "ended_at": run.ended_at })),
            "last_report": said, "checked": report.check })
    });
    Ok(json!({
        "projects": projects.iter().map(|(p, title)| json!({ "id": p.project_id, "name": title,
            "source": p.canonical_key })).collect::<Vec<_>>(),
        "tasks": tasks.collect::<Vec<_>>(), "more": more,
    }))
}

async fn propose(
    store: &StorePool,
    session: &DelegatedSession,
    redactor: &Arc<Redactor>,
    projects: &[Project],
    asked: &Value,
) -> Result<Value, SeiError> {
    // Stored as a prompt is: without the secrets known here.
    let text = |name: &str| {
        let clean = |text: &str| redactor.all(text).text.trim().to_owned();
        let text = asked[name].as_str().map(clean);
        text.filter(|text| !text.is_empty())
    };
    let project = one_of(projects, asked)?;
    let proposal = Proposal {
        project_id: project,
        title: text("title").ok_or_else(|| invalid("a title is required"))?,
        objective: Some(text("objective").ok_or_else(|| invalid("an objective is required"))?),
        done_when: text("done_when"),
        check: match asked["check"].as_str().map(str::trim) {
            None | Some("") => None,
            Some(id) => Some(
                id.parse()
                    .map_err(|_| invalid("check is the ID in `waiting`"))?,
            ),
        },
        subject: match (text("object"), text("version"), text("action")) {
            (Some(object), Some(version), Some(action)) => Some(Subject {
                object,
                version,
                action,
            }),
            _ => None,
        },
        race: match &asked["race"] {
            Value::Null => Vec::new(),
            race => crate::daemon::candidates(race)?,
        },
        budget: match (&asked["max_usd"], &asked["max_tokens"]) {
            (Value::Null, Value::Null) => None,
            (usd, tokens) => serde_json::from_value(
                json!({ "maxUsdPerTaskEstimated": usd, "maxTokensPerTask": tokens }),
            )
            .map_err(|_| invalid("max_usd and max_tokens are numbers above zero"))?,
        },
    };
    // The same suggestion twice in one turn is one: a harness may ask again after a lost answer.
    let same = serde_json::to_vec(&proposal).map_err(|e| invalid(e.to_string()))?;
    let key = data_encoding::HEXLOWER.encode(&Sha256::digest(same));
    let turn = session.physical_session_id;
    let id = store.propose(turn, &key, &proposal).await?;
    Ok(json!({ "work_item_id": id, "state": "suggested",
        "note": "Nothing has started. Sei decides after this turn, or the user does." }))
}

/// The one project of its own that a Bot names.
pub async fn project_of(
    store: &StorePool,
    bot: AgentId,
    asked: &Value,
) -> Result<ProjectId, SeiError> {
    let bot = store.bots(Some(&bot.to_string())).await?.pop();
    let bot = bot.ok_or_else(|| invalid("no such tool"))?;
    one_of(&its_projects(store, &bot).await?, asked)
}

fn one_of(projects: &[Project], asked: &Value) -> Result<ProjectId, SeiError> {
    let wanted = asked["project"].as_str().unwrap_or_default().trim();
    match exactly(wanted, projects).as_slice() {
        [one] => Ok(*one),
        [] => Err(invalid(
            "no project of yours has that ID, name or URL; `sei_board` lists them",
        )),
        _ => Err(invalid("several projects have that name; give its ID")),
    }
}

/// Two Goals want what does not go together. The user decides which one counts.
async fn conflict(
    store: &StorePool,
    session: &DelegatedSession,
    redactor: &Arc<Redactor>,
    asked: &Value,
) -> Result<Value, SeiError> {
    let side = |name: &str| {
        let side = &asked[name];
        let id = |id: &Value| id.as_str().and_then(|id| id.parse().ok());
        let tasks = side["tasks"].as_array().into_iter().flatten().map(id);
        let demand = redactor.all(side["demand"].as_str().unwrap_or_default());
        Some(ConflictSide {
            goal_id: id(&side["goal"])?,
            tasks: tasks.collect::<Option<_>>()?,
            demand: demand.text,
        })
    };
    let ids = || invalid("name each Goal and its Tasks by their IDs; `sei_board` lists them");
    let sides = [
        side("first").ok_or_else(ids)?,
        side("second").ok_or_else(ids)?,
    ];
    let same = serde_json::to_vec(&sides).map_err(|e| invalid(e.to_string()))?;
    let key = data_encoding::HEXLOWER.encode(&Sha256::digest(same));
    let turn = session.physical_session_id;
    let id = store.report_conflict(turn, &key, &sides).await?;
    Ok(json!({ "gate_id": id, "state": "asked",
        "note": "The Tasks you named wait until the user decides. All other work goes on." }))
}

/// The projects with exactly this ID, name or address.
fn exactly(wanted: &str, projects: &[Project]) -> Vec<ProjectId> {
    let address = crate::project::normalize_remote(wanted);
    let is = |(p, title): &&Project| {
        p.project_id.to_string() == wanted
            || title == wanted
            || p.root_path == wanted
            || p.canonical_key == wanted
            || (!address.is_empty() && p.canonical_key == address)
    };
    projects
        .iter()
        .filter(is)
        .map(|(p, _)| p.project_id)
        .collect()
}

/// The projects that a person's own words name: by ID, folder, address or name, or by the
/// address of something in it, such as a pull request.
pub fn named(text: &str, projects: &[Project]) -> Vec<ProjectId> {
    let words = || {
        let around = |c: char| c.is_whitespace() || "<>()[]{}\"'`,;，。；（）「」《》".contains(c);
        text.split(around)
            .map(|word| word.trim_end_matches(['.', ':', '!', '?']))
            .filter(|word| !word.is_empty())
    };
    let addresses: Vec<String> = words()
        .filter(|word| word.contains('/'))
        .map(crate::project::normalize_remote)
        .collect();
    let is = |(p, title): &&Project| {
        let id = p.project_id.to_string();
        // Each project in one repository is named by the repository's address.
        let source = p.canonical_key.split("#subdir:").next().unwrap_or_default();
        let inside = |address: &String| {
            (address.strip_prefix(source))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        words().any(|word| word == id || word == p.root_path)
            || (!source.is_empty() && addresses.iter().any(inside))
            || says(text, title)
    };
    projects
        .iter()
        .filter(is)
        .map(|(p, _)| p.project_id)
        .collect()
}

/// Whether the text has this name as a word of its own, not as a part of a longer one or of a
/// path. Text without spaces between words, such as Chinese, may stand right beside it.
fn says(text: &str, name: &str) -> bool {
    let (text, name) = (text.to_lowercase(), name.trim().to_lowercase());
    if name.is_empty() {
        return false;
    }
    let joins = |c: char| c.is_ascii_alphanumeric() || "_-/@".contains(c);
    text.match_indices(&name).any(|(at, _)| {
        let mut after = text[at + name.len()..].chars();
        let before = text[..at].chars().next_back();
        let next = after.next();
        // `site.com` is not `site`, but `site.` ends a sentence.
        let dotted = |c: Option<char>, then: Option<char>| {
            c == Some('.') && then.is_some_and(|c| c.is_ascii_alphanumeric())
        };
        !before.is_some_and(|c| joins(c) || c == '.')
            && !next.is_some_and(joins)
            && !dotted(next, after.next())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_board_loses_old_reports_first_and_what_the_bot_was_woken_for_last() {
        let task = |n: usize, report: usize| json!({ "id": format!("wrk_{n}"), "title": "t".repeat(200), "last_report": "r".repeat(report) });
        let woken = [Woken {
            work_item_id: "wrk_9".into(),
            title: "t".into(),
            look_for: None,
            why: None,
            parts: vec!["wrk_49".into()],
            since: Vec::new(),
            more: false,
        }];
        let cut = |report: usize, note: usize| {
            let tasks: Vec<_> = (0..MOST_TASKS).map(|n| task(n, report)).collect();
            let mut board = json!({ "tasks": tasks, "more": false, "projects": "p".repeat(note) });
            shorten(&mut board, &woken);
            assert!(board.to_string().len() <= BOARD);
            let tasks = board["tasks"].as_array().unwrap().clone();
            let of = |task: &Value| task["id"].as_str().unwrap()[4..].parse::<usize>().unwrap();
            let told = tasks.iter().filter(|task| task["last_report"].is_string());
            let told: Vec<_> = told.map(of).collect();
            (
                told,
                tasks.iter().map(of).collect::<Vec<_>>(),
                board["more"] == true,
            )
        };
        let (told, all, more) = cut(100, 0);
        assert!(told.len() == MOST_TASKS && all.len() == MOST_TASKS && !more);
        let (told, all, more) = cut(REPORT, 0);
        assert!(all.len() == MOST_TASKS && !more);
        let newest = told.len() - 2;
        assert!(
            newest > 0 && told[..newest].iter().copied().eq(0..newest),
            "{told:?}"
        );
        assert_eq!(told[newest..], [9, 49]);
        // Not even the titles fit.
        let (told, all, more) = cut(REPORT, 28 * 1024);
        assert!(
            more && told == [9, 49] && all.len() < MOST_TASKS,
            "{told:?} {all:?}"
        );
        let (told, all, _) = cut(REPORT, 33 * 1024);
        assert!(told.len() < 2 && all == [9, 49], "{told:?} {all:?}");
    }

    #[test]
    fn bot_project_matching_normalizes_repo_url_and_confirms_on_ambiguity() {
        let project = |key: &str, root: &str, title: &str| {
            let project = RegisteredProject {
                project_id: format!("prj_{}", ulid::Ulid::generate()).parse().unwrap(),
                coordinator_id: format!("agt_{}", ulid::Ulid::generate()).parse().unwrap(),
                coordinator_slug: "x".into(),
                canonical_key: key.into(),
                root_path: root.into(),
            };
            (project, title.to_owned())
        };
        let all = [
            project("github.com/acme/site", "/src/site", "site"),
            project("github.com/acme/site-api", "/src/api", "site-api"),
            project(
                "github.com/acme/mono#subdir:web",
                "/src/mono/web",
                "web shop",
            ),
            project("github.com/acme/mono#subdir:app", "/src/mono/app", "mobile"),
        ];
        let id = |n: usize| all[n].0.project_id;
        for (text, expected) in [
            ("Fix the footer in site.", vec![0]),
            ("SITE: fix the footer", vec![0]),
            ("把 site里的页脚修好", vec![0]),
            ("Fix https://github.com/acme/site/pull/7", vec![0]),
            ("Fix git@github.com:Acme/site.git, please", vec![0]),
            ("Fix the footer in site-api", vec![1]),
            ("Look at /src/api", vec![1]),
            ("Move it from site to site-api", vec![0, 1]),
            ("Fix the web shop", vec![2]),
            // The repository holds two projects, so it does not say which.
            ("Fix https://github.com/acme/mono", vec![2, 3]),
            ("Fix the footer", vec![]),
            ("Fix my-site, website and site.com", vec![]),
            ("Fix https://github.com/other/site", vec![]),
            ("Fix https://github.com/acme/sites", vec![]),
        ] {
            let expected: Vec<_> = expected.into_iter().map(id).collect();
            assert_eq!(named(text, &all), expected, "{text}");
        }
        assert_eq!(named(&format!("Fix {}", id(1)), &all), [id(1)]);
        // What a model gives has to be all of it.
        assert_eq!(exactly("ssh://git@github.com/acme/site.git", &all), [id(0)]);
        assert_eq!(exactly("site", &all), [id(0)]);
        assert!(exactly("the site", &all).is_empty() && exactly("", &all).is_empty());
    }
}
