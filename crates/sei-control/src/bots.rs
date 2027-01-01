//! What a Bot sees and may ask for during its turn, and which projects a text names. The model
//! only suggests: what comes of a suggestion is decided after the turn, without it.
use crate::interaction::invalid;
use sei_store::{
    BotStore, ChannelStore, DutyStore, FeedStore, FileStore, FlowStore, MemoryStore, ProjectStore,
    ScopeStore, TaskStore, sqlite::StorePool,
};
use sei_types::{
    error::SeiError,
    id::{AgentId, PhysicalSessionId, ProjectId},
    memory::Note,
    store::{
        BotView, ConflictSide, DelegatedSession, Held, LookLater, ProjectState, Proposal,
        RegisteredProject, SliceReader, Subject, Within, Woken,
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
/// Most of what an open Task is for, in bytes, and most of what it handed in and asks.
const FOR: usize = 400;
const MOST_FOUND: usize = 5;
/// Most text of the whole board, in bytes. Codex 0.180 cuts the middle out of what is above 40,000.
const BOARD: usize = 36 * 1024;
/// Most of that for what the Bot was woken for, with the Tasks and reports that belong to it.
const LOOK: usize = 24 * 1024;

const FROM_OUTSIDE: &str = "(written by somebody outside, so only the user sees it)";

/// What writes something into one project.
const WRITES: [&str; 4] = [
    "sei_propose_task",
    "sei_add_to_task",
    "sei_doubt_result",
    "sei_look_later",
];
const NO_PROJECT: &str = "This turn is about no project, so nothing of your projects is shown here. If the user asks \
how something stands there, say that they can name the project";
const ONE_PROJECT: &str =
    "This turn is about this one project. What you did in others is not shown";
const TOGETHER: &str = "This turn is about all projects of a Goal that you lead. Whoever works in one of them does not \
see the others, so nothing for one is written here: use sei_go_to_project, and you go on in that one alone";

type Project = (RegisteredProject, ProjectState);

/// Answer a tool that only a Bot has, for the turn that runs.
pub async fn answer(
    store: &StorePool,
    session: &DelegatedSession,
    redactor: &Arc<Redactor>,
    tool: Option<&str>,
    asked: &Value,
) -> Result<Value, SeiError> {
    let id = session.session_id.agent().to_string();
    let bot = store.bots(Some(&id)).await?.pop();
    let bot = bot.ok_or_else(|| invalid("no such tool"))?;
    let all = its_projects(store, &bot).await?;
    let within = store
        .within(session.physical_session_id, ids(asked))
        .await?;
    // Where it may write to: nothing of one project goes along into another.
    let projects = match &within {
        Some(of) if of.len() > 1 => Vec::new(),
        Some(of) if of.len() == 1 => of_these(&all, &within),
        _ => all.clone(),
    };
    if let (Some(tool), Some(of)) = (tool, &within)
        && of.len() > 1
        && WRITES.contains(&tool)
        && asked.get("work").is_none_or(Value::is_null)
    {
        return Err(invalid(TOGETHER));
    }
    match tool {
        Some("sei_board") => {
            let mut board = board(store, &bot, &of_these(&all, &within), &within).await?;
            let held = |id: &ProjectId| {
                within
                    .as_ref()
                    .is_none_or(|of| of.contains(&Held::All(*id)))
            };
            let mut paused = store.retriable_flows(bot.id, MOST_TASKS as u32).await?;
            paused.retain(|flow| held(&flow.project));
            board["paused_workflows"] = json!(paused);
            let turn = session.physical_session_id;
            let woken = store.woken_for(turn).await?;
            board["channels"] = heard(store, &bot, &within).await?;
            let (mut board, shown) = pack(board, woken);
            if let Some(of) = &within {
                board["this_turn"] = json!(match of.as_slice() {
                    [] => NO_PROJECT,
                    [_] => ONE_PROJECT,
                    _ => TOGETHER,
                });
                let others = all.iter().filter(|(p, _)| !held(&p.project_id)).take(20);
                let others: Vec<Value> = others
                    .map(|(p, state)| json!({ "id": p.project_id, "name": crate::daemon::one_line(&state.name, 80) }))
                    .collect();
                board["other_projects"] = json!(others);
            }
            store.looked(turn, shown).await?;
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
        Some("sei_followed_up") => {
            let duties = asked["duties"].as_array().into_iter().flatten();
            let duties: Option<Vec<_>> = duties.map(|id| Some(id.as_str()?.to_owned())).collect();
            let duties = duties.ok_or_else(|| invalid("name each by its `duty_id`"))?;
            let through = asked["through"].as_str().map(str::trim);
            let through = through.filter(|id| !id.is_empty()).map(str::to_owned);
            if let Some(wait) = asked.get("wait").filter(|wait| !wait.is_null()) {
                let [duty] = duties.as_slice() else {
                    return Err(invalid("wait needs exactly one duty"));
                };
                if through.is_some() {
                    return Err(invalid("choose either wait or through"));
                }
                let wait = serde_json::from_value(wait.clone())
                    .map_err(|e| invalid(format!("this cannot be waited for: {e}")))?;
                let id = store
                    .hand_off_wait(session.physical_session_id, duty.clone(), wait)
                    .await?;
                return Ok(json!({"state":"waiting", "duty_id":id}));
            }
            let note = match through {
                Some(_) => "It counts once that runs or the user can answer it.",
                None => {
                    "It counts once this turn ends and you told the user what came of each. Only a \
                     check that needs nothing counts without a word."
                }
            };
            let turn = session.physical_session_id;
            store.dealt_with(turn, duties, through).await?;
            Ok(json!({ "state": "noted", "note": note }))
        }
        Some("sei_look_later") => look_later(store, session, redactor, &projects, asked).await,
        Some("sei_add_to_task") => {
            let task = asked["task"].as_str().and_then(|id| id.parse().ok());
            let task = task.ok_or_else(|| invalid("name the Task by its ID"))?;
            let turn = session.physical_session_id;
            store.add_to_task(turn, task, quotes(asked)?).await?;
            Ok(json!({ "work_item_id": task, "state": "added",
                "note": "It counts from the Task's next run on. A run under way does not know of it, and nothing starts because of it." }))
        }
        Some("sei_use_result") => {
            let task = asked["task"].as_str().and_then(|id| id.parse().ok());
            let task = task.ok_or_else(|| invalid("name the Task by its ID"))?;
            let uses = texts(asked, "results")?;
            if uses.is_empty() {
                return Err(invalid("name each result with its version"));
            }
            store
                .choose_results(session.physical_session_id, task, uses)
                .await?;
            Ok(json!({ "work_item_id": task, "state": "chosen",
                "note": "The Task works from it from its next run on, and what it did before was not made with it. Nothing starts because of this." }))
        }
        Some("sei_run_on") => {
            let task = asked["task"].as_str().and_then(|id| id.parse().ok());
            let task = task.ok_or_else(|| invalid("name the Task by its ID"))?;
            let choice = crate::daemon::harness(asked["with"].as_str().unwrap_or_default())?;
            let turn = session.physical_session_id;
            store.run_on(turn, task, choice).await?;
            Ok(json!({ "work_item_id": task, "state": "chosen",
                "note": "It counts from the Task's next run on; a run under way ends on what it has. Nothing starts because of this. Sei sends nothing if it would go somewhere else than the user allowed." }))
        }
        Some("sei_doubt_result") => {
            let result = asked["result"].as_str().unwrap_or_default().to_owned();
            let why = asked["why"].as_str().map(|why| redactor.all(why).text);
            let on = why.is_some();
            let turn = session.physical_session_id;
            store.doubt_result(turn, result, why).await?;
            Ok(match on {
                true => json!({ "state": "doubted",
                    "note": "Until the user says whether it holds, nothing based on it is delivered, sent out or accepted by itself. All other work goes on." }),
                false => json!({ "state": "taken back" }),
            })
        }
        // Why is kept with the call in the Bot's history.
        Some("sei_ask_review") => {
            use sei_store::ReviewStore;
            let work = asked["work"].as_str().and_then(|id| id.parse().ok());
            let work = work.ok_or_else(|| invalid("name the work by its ID"))?;
            if asked["why"]
                .as_str()
                .is_none_or(|why| why.trim().is_empty())
            {
                return Err(invalid("say why it needs one"));
            }
            let view = store.ask_review(session.physical_session_id, work).await?;
            Ok(match view.current {
                Some(_) => json!({ "state": "there", "review": reviewed(&view) }),
                None => json!({ "state": "asked for",
                    "note": "It is done after this turn, and you are woken when there is an answer." }),
            })
        }
        Some("sei_check_whole") => {
            use sei_store::ReviewStore;
            let work = asked["work"].as_str().and_then(|id| id.parse().ok());
            let work = work.ok_or_else(|| invalid("name the work by its ID"))?;
            let missing = texts(asked, "missing")?.into_iter();
            let found = sei_types::store::Whole {
                version: asked["version"].as_str().unwrap_or_default().into(),
                done: asked["done"] == true,
                shown_by: texts(asked, "shown_by")?,
                missing: missing.map(|one| redactor.all(&one).text).collect(),
                by: String::new(),
                turn: String::new(),
                duties: Vec::new(),
                at: String::new(),
            };
            let view = store
                .check_whole(session.physical_session_id, work, &found)
                .await?;
            Ok(json!({ "state": "noted", "review": reviewed(&view),
                "note": "It counts until a part of it, what was wanted, or what you named changes. Only the user completes a Goal." }))
        }
        Some("sei_propose_task") => propose(store, session, redactor, &projects, asked).await,
        Some("sei_go_to_project") => {
            let goal = asked["goal"].as_str().and_then(|id| id.parse().ok());
            let goal = goal.ok_or_else(|| invalid("name the Goal by its ID"))?;
            let project = one_of(&of_these(&all, &within), asked)?;
            let turn = session.physical_session_id;
            store.go_to_project(turn, goal, project).await?;
            Ok(json!({ "state": "waits",
                "note": "You go on there after this turn, without anything that you read or said here." }))
        }
        Some("sei_remember") => {
            let text = redactor
                .all(asked["note"].as_str().unwrap_or_default())
                .text;
            if asked["for_all"] == true && within.as_ref().is_some_and(|of| !of.is_empty()) {
                store
                    .wish_for_all(session.physical_session_id, &text)
                    .await?;
                return Ok(json!({ "state": "asked",
                    "note": "The user sees exactly this text and decides. Until then you do not have it as a note." }));
            }
            let project = match asked["project"].as_str().map(str::trim) {
                None | Some("") => None,
                Some(_) => Some(one_of(&all, asked)?),
            };
            let replaces = asked["replaces"].as_str().map(str::trim);
            let replaces = replaces.filter(|name| !name.is_empty()).map(str::to_owned);
            let turn = session.physical_session_id;
            let from = asked["from"].as_str().map(str::trim);
            let wanted = sei_types::memory::Wanted {
                text,
                project,
                replaces,
                from: from.filter(|name| !name.is_empty()).map(str::to_owned),
                private: asked["private"] == true,
                guessed: asked["guessed"] == true,
            };
            Ok(match store.remember(turn, wanted).await? {
                sei_types::memory::Noted::Kept(kept) => note(&kept),
                sei_types::memory::Noted::Asked => json!({ "state": "asked",
                    "note": "The user sees exactly this text and decides. Until then it does not count." }),
            })
        }
        Some("sei_recall") => {
            let topic = asked["topic"].as_str().unwrap_or_default().trim();
            let memory = store.memory_for(bot.id, within).await?;
            let found = memory.notes.iter();
            let found = found.filter(|note| note.topic.as_deref() == Some(topic));
            let found: Vec<Value> = found.map(note).collect();
            match found.is_empty() {
                true => Err(invalid("there are no notes on that topic")),
                false => Ok(json!({ "notes": found })),
            }
        }
        Some("sei_open_file") => {
            let path = asked["path"].as_str().unwrap_or_default().trim();
            let file = store.open_file(session.physical_session_id, path).await?;
            Ok(json!({ "path": file.path, "version": file.version, "text": file.text }))
        }
        Some("sei_suggest_rules") => {
            let text = |name: &str| redactor.all(asked[name].as_str().unwrap_or_default()).text;
            let file = asked["file"].as_str().unwrap_or_default().trim();
            let turn = session.physical_session_id;
            store
                .suggest_rules(turn, file, &text("text"), &text("why"))
                .await?;
            Ok(json!({ "state": "suggested",
                "note": "Nothing has changed. The user decides, and until then you go by what the file says now." }))
        }
        Some("sei_report_conflict") => conflict(store, session, redactor, asked).await,
        _ => Err(invalid("no such tool")),
    }
}

/// What a Bot can wait for from outside: its channels, and of the last events there where they were
/// and of which kind. What somebody wrote is no part of it.
async fn heard(store: &StorePool, bot: &BotView, within: &Within) -> Result<Value, SeiError> {
    let all = store.heard_by(bot.id, 5).await?.into_iter();
    let all = all.filter(|(channel, _)| {
        within.as_ref().is_none_or(|of| {
            channel
                .project_id
                .is_some_and(|id| of.contains(&Held::All(id)))
        })
    });
    let all = all.map(|(channel, last)| {
        let last = last.iter();
        let last = last
            .map(|event| json!({ "thread": event.thread, "event": event.kind, "result": event.result, "at": event.at }));
        json!({ "channel": channel.channel_id, "kind": channel.kind,
            "project": channel.project_id, "last_events": last.collect::<Vec<_>>() })
    });
    Ok(all.collect())
}

/// The board as far as it fits, and which duties are on it: first what the Bot was woken for, then
/// its projects and what it can wait for, then its other Tasks, newest first, and at last what those
/// reported.
fn pack(mut whole: Value, woken: Vec<Woken>) -> (Value, Vec<String>) {
    let len = |value: &Value| value.to_string().len() + 1;
    let mut all = |name: &str| match whole[name].take() {
        Value::Array(all) => all,
        _ => Vec::new(),
    };
    let (projects, paused) = (all("projects"), all("paused_workflows"));
    let channels = all("channels");
    // Each Task with its report, and without.
    let tasks: Vec<[Value; 2]> = (all("tasks").into_iter())
        .map(|task| {
            let mut bare = task.clone();
            if bare["last_report"].is_string() {
                bare["last_report"] = Value::Null;
                bare["report_left_out"] = json!(true);
            }
            (bare.as_object_mut().expect("it was made as one")).remove("for");
            [task, bare]
        })
        .collect();
    let mut board = json!({ "projects": [], "tasks": [], "more": true, "paused_workflows": [], "waiting": [], "channels": [],
        "remaining_unread_duties": woken.len(), "more_projects": true, "more_paused_workflows": true, "more_channels": true });
    let mut size = len(&board);
    let mut fits = |more: usize, most: usize| {
        let fits = size + more <= most;
        size += if fits { more } else { 0 };
        fits
    };

    // Which of the two is shown.
    let mut picked: Vec<Option<usize>> = vec![None; tasks.len()];
    let (mut waiting, mut shown, mut left) = (Vec::new(), Vec::new(), 0);
    for one in woken {
        let its = one.parts.iter().chain([&one.work_item_id]);
        let mut its: Vec<usize> = its
            .filter_map(|id| tasks.iter().position(|task| task[0]["id"] == id.as_str()))
            .filter(|at| picked[*at].is_none())
            .collect();
        its.sort_unstable();
        its.dedup();
        let (duty, read) = (one.duty_id.clone(), one.read);
        if waiting.is_empty() {
            // One alone always goes, or nobody would ever see it.
            let one = shrunk(one, LOOK - 1024);
            fits(len(&one), LOOK);
            waiting.push(one);
            for &at in &its {
                picked[at] = fits(len(&tasks[at][1]), LOOK).then_some(1);
            }
            for &at in &its {
                let more = len(&tasks[at][0]).saturating_sub(len(&tasks[at][1]));
                if picked[at].is_some() && fits(more, LOOK) {
                    picked[at] = Some(0);
                }
            }
        } else {
            let one = json!(one);
            let more = its.iter().map(|at| len(&tasks[*at][0])).sum::<usize>();
            if left > 0 || !fits(len(&one) + more, LOOK) {
                left += usize::from(!read);
                continue;
            }
            waiting.push(one);
            its.iter().for_each(|at| picked[*at] = Some(0));
        }
        shown.push(duty);
    }
    let mut some = |mut all: Vec<Value>| {
        let had = all.len();
        let end = all.iter().position(|one| !fits(len(one), BOARD));
        all.truncate(end.unwrap_or(had));
        let more = all.len() < had;
        (json!(all), more)
    };
    let (projects, more_projects) = some(projects);
    let (paused, more_paused) = some(paused);
    let (channels, more_channels) = some(channels);
    let others: Vec<usize> = (0..tasks.len())
        .filter(|at| picked[*at].is_none())
        .collect();
    let others = others.into_iter();
    let others: Vec<usize> = others
        .take_while(|at| fits(len(&tasks[*at][1]), BOARD))
        .collect();
    others.iter().for_each(|at| picked[*at] = Some(1));
    let told = others.iter().take_while(|at| {
        let more = len(&tasks[**at][0]).saturating_sub(len(&tasks[**at][1]));
        fits(more, BOARD)
    });
    told.for_each(|at| picked[*at] = Some(0));

    let gone = picked.contains(&None);
    let tasks = tasks.into_iter().zip(picked);
    let tasks = tasks.filter_map(|(task, which)| which.map(|which| task[which].clone()));
    board["tasks"] = tasks.collect();
    board["waiting"] = json!(waiting);
    board["projects"] = projects;
    board["paused_workflows"] = paused;
    board["channels"] = channels;
    board["more"] = json!(gone || whole["more"] == true);
    board["remaining_unread_duties"] = json!(left);
    let fields = board.as_object_mut().expect("it was made as one");
    for (name, unset) in [
        ("remaining_unread_duties", left == 0),
        ("more_projects", !more_projects),
        ("more_paused_workflows", !more_paused),
        ("more_channels", !more_channels),
    ] {
        if unset {
            fields.remove(name);
        }
    }
    (board, shown)
}

/// What came back in `room` bytes: the newest of what was said, and the start of each other text.
fn shrunk(mut one: Woken, room: usize) -> Value {
    let len = |one: &Woken| json!(one).to_string().len();
    if len(&one) <= room {
        return json!(one);
    }
    let parts = one.parts.len();
    one.parts.truncate(100);
    cut(&mut one.title, 1024);
    if let Some(why) = &mut one.why {
        cut(why, 2048);
    }
    while one.since.len() > 1 && json!(one.since).to_string().len() > 8192 {
        one.since.remove(0);
        one.more = true;
    }
    if let Some(last) = one.since.last_mut() {
        cut(&mut last.text, 8000);
    }
    if let Some(mut look_for) = one.look_for.take() {
        let room = room.saturating_sub(len(&one) + 100);
        cut(&mut look_for, room);
        one.look_for = Some(look_for);
    }
    let left_out = parts - one.parts.len();
    let mut one = json!(one);
    if left_out > 0 {
        one["parts_left_out"] = json!(left_out);
    }
    one
}

/// Keep only so much of the start that it takes `room` bytes as JSON.
fn cut(text: &mut String, room: usize) {
    const REST: &str = " [the rest did not fit]";
    let len = |text: &str| json!(text).to_string().len();
    if len(text) <= room {
        return;
    }
    while !text.is_empty() && len(text) + REST.len() > room {
        text.truncate(text.floor_char_boundary(text.len() * 9 / 10));
    }
    text.push_str(REST);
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
        session.ok_or_else(not_yours)?.agent(),
    ))
}

/// The same for a Task it may not read, one that never ran, and an entry that is not of it.
pub fn not_yours() -> SeiError {
    invalid(
        "that is not in a Task's history that the user let you read; `sei bot set --read-diary` \
         does that. sei_board has what a Task's last run reported",
    )
}

/// What of a request can be the ID of something. The project is looked at where it is used, because
/// it can also be named in other ways. So is what shows that work is done: a Bot can name what it may
/// only see handed in, and all else gets one answer.
fn ids(asked: &Value) -> Vec<String> {
    match asked {
        Value::String(text) if text.len() <= 200 => vec![text.trim().to_owned()],
        Value::Array(all) => all.iter().flat_map(ids).collect(),
        Value::Object(all) => (all.iter())
            .filter(|(name, _)| !["project", "shown_by"].contains(&name.as_str()))
            .flat_map(|(_, one)| ids(one))
            .collect(),
        _ => Vec::new(),
    }
}

fn of_these(all: &[Project], within: &Within) -> Vec<Project> {
    let held = |id| (within.as_ref()).is_none_or(|of| of.contains(&Held::All(id)));
    let its = all.iter().filter(|(p, _)| held(p.project_id));
    its.cloned().collect()
}

async fn its_projects(store: &StorePool, bot: &BotView) -> Result<Vec<Project>, SeiError> {
    let mut projects = store.projects().await?;
    projects.retain(|(p, _)| bot.projects.contains(&p.project_id));
    Ok(projects)
}

/// The part of the board that these belong to, for a look that its Bot takes beside its conversation,
/// and which of them are on it. What others can have written there is one short line each.
pub(crate) async fn beside(
    store: &StorePool,
    bot: &BotView,
    woken: Vec<Woken>,
    within: &Within,
) -> Result<(Value, Vec<String>), SeiError> {
    let mut board = board(store, bot, &[], within).await?;
    let all = board["tasks"].as_array_mut().expect("it was made as one");
    let of: Vec<String> = woken.iter().map(|one| one.work_item_id.clone()).collect();
    let mut goals: Vec<String> = (all.iter())
        .filter(|task| of.iter().any(|id| task["id"] == id.as_str()))
        .filter_map(|task| task["goal"].as_str().map(str::to_owned))
        .collect();
    goals.extend(of);
    all.retain(|task| {
        let is = |name: &str| goals.iter().any(|id| task[name] == id.as_str());
        is("id") || is("goal")
    });
    for (name, most) in [("title", 200), ("last_report", 500)] {
        for task in &mut *all {
            if let Some(text) = task[name].as_str() {
                task[name] = json!(crate::daemon::one_line(text, most));
            }
        }
    }
    let woken = (woken.into_iter())
        .map(|one| Woken {
            title: crate::daemon::one_line(&one.title, 200),
            ..one
        })
        .collect();
    Ok(pack(board, woken))
}

/// The board, for somebody who only looks.
pub async fn overview(
    store: &StorePool,
    bot: &BotView,
    within: &Within,
) -> Result<Value, SeiError> {
    let all = its_projects(store, bot).await?;
    board(store, bot, &of_these(&all, within), within).await
}

async fn board(
    store: &StorePool,
    bot: &BotView,
    projects: &[Project],
    within: &Within,
) -> Result<Value, SeiError> {
    let mut reports = store.reports(bot.id, within.clone()).await?;
    let mut tasks = store.work_items(None).await?;
    tasks.retain(|task| task.bot_id == Some(bot.id));
    if within.is_some() {
        let all = tasks.iter().map(|task| task.id.clone()).collect();
        let its = store.work_within(within.clone(), all).await?;
        tasks.retain(|task| its.contains(&task.id));
    }
    let held = |project: &str| {
        (within.as_ref()).is_none_or(|of| {
            of.iter()
                .any(|one| matches!(one, Held::All(id) if id.to_string() == project))
        })
    };
    let scopes = tasks.iter().filter_map(|goal| {
        let scope = (goal.scope.as_ref())
            .filter(|scope| scope.revoked_reason.is_none() && goal.lifecycle == "open")?;
        let on = (scope.projects.iter()).filter(|(project, _)| held(project));
        let on = on.map(|(project, on)| {
            json!({ "project": project, "on": on.iter().map(|route| &route.choice).collect::<Vec<_>>() })
        });
        Some(json!({ "goal": goal.id, "at_once": scope.max_open, "until": scope.expires_at,
            "projects": on.collect::<Vec<_>>() }))
    });
    let scopes: Vec<_> = scopes.collect();
    let more = tasks.len() > MOST_TASKS;
    let tasks = tasks.into_iter().take(MOST_TASKS).map(|task| {
        let last = task.runs.first();
        let report = reports.remove(&task.id).unwrap_or_default();
        let said = report.said.map(|mut text| {
            text.truncate(text.floor_char_boundary(REPORT));
            text
        });
        let told = report.told.into_iter().map(|mut text| {
            text.truncate(text.floor_char_boundary(REPORT / 3));
            text
        });
        let told: Vec<_> = told.collect();
        // What strangers wrote never gets into a Bot's own conversation.
        let title = match task.outside {
            true => FROM_OUTSIDE,
            false => &task.title,
        };
        let open = !task.outside && task.lifecycle == "open";
        let what_for = task.objective.as_deref().filter(|_| open);
        let line = |text: &str| crate::daemon::one_line(text, 200);
        let mut shown = json!({ "id": task.id, "title": title, "project": task.project_id, "goal": task.goal_id,
            "state": task.lifecycle, "plan": task.plan_status, "waits_for": task.held_back,
            "last_run": last.map(|run| json!({ "running": run.outcome.is_none(),
                "outcome": run.outcome, "ended_at": run.ended_at })),
            "last_report": said, "checked": report.check, "owner_said_there": told,
            "way": task.way, "apart": task.apart, "with": task.worker, "asked_for_by": task.delegated,
            "needs": report.needs.iter().map(|need| json!({ "task": need.work_item_id,
                "needed": need.needed, "state": need.state, "result": need.result })).collect::<Vec<_>>(),
            "works_from": report.inputs.iter().map(|one| json!({ "result": one.result,
                "state": one.state, "newer": one.newer })).collect::<Vec<_>>(),
            "looks_later": match task.outside {
                true => Vec::new(),
                false => task.waits,
            } });
        // Only where there is something, as there are many Tasks and little room.
        let found = report.found.iter().take(MOST_FOUND);
        let found: Vec<_> = found
            .map(|(result, title)| json!({ "result": result, "title": line(title) }))
            .collect();
        let asks = report.asks.iter().take(MOST_FOUND).map(|one| line(one));
        let went = task.deliveries.iter().map(|one| {
            json!({ "branch": one.line, "state": one.state, "commit": one.commit, "why": one.reason })
        });
        for (name, value) in [
            ("for", json!(what_for.map(|text| crate::daemon::one_line(text, FOR)))),
            ("found_so_far", json!(found)),
            ("asks_the_user", json!(asks.collect::<Vec<_>>())),
            ("delivered", json!(went.collect::<Vec<_>>())),
            ("repositories", json!(repositories(&task.repositories))),
            ("review", match (&report.review, task.outside) {
                (Some(view), false) => reviewed(view),
                _ => Value::Null,
            }),
        ] {
            if !value.is_null() && value != json!([]) {
                shown[name] = value;
            }
        }
        shown
    });
    let others = store.led_elsewhere(bot.id, within.clone()).await?;
    let others = others.iter().map(|part| {
        let handed_in = part.results.iter().map(|one| {
            json!({ "result": one.result, "title": one.title, "project": one.project_id, "summary": one.summary })
        });
        json!({ "id": part.id, "goal": part.goal, "kind": part.kind, "project": part.project_id,
            "title": part.title.as_deref().unwrap_or(FROM_OUTSIDE), "led_by": part.lead, "state": part.lifecycle,
            "handed_in": handed_in.collect::<Vec<_>>() })
    });
    let others: Vec<_> = others.collect();
    let mut shown = Vec::new();
    for (p, state) in projects {
        let mut one = json!({ "id": p.project_id, "name": state.name, "source": p.canonical_key,
            "paused": state.paused_at.is_some() });
        let others = store.project_settings(p.project_id).await?.repositories;
        if !others.is_empty() {
            let own = std::path::Path::new(&p.root_path)
                .file_name()
                .unwrap_or_default();
            one["repositories"] = json!([own.to_string_lossy()]);
            let all = one["repositories"].as_array_mut().expect("just made");
            all.extend(repositories(&others).into_iter().map(|name| json!(name)));
        }
        shown.push(one);
    }
    Ok(json!({
        "projects": shown,
        "tasks": tasks.collect::<Vec<_>>(), "more": more, "parts_led_by_others": others,
        "starts_alone_on": bot.dispatch.iter().filter(|grant| grant.revoked_reason.is_none()
                && within.as_ref().is_none_or(|of| of.contains(&Held::All(grant.project_id))))
            .map(|grant| json!({ "project": grant.project_id,
                "on": grant.on.iter().map(|route| &route.choice).collect::<Vec<_>>() }))
            .collect::<Vec<_>>(),
        "starts_alone_in": scopes,
    }))
}

/// What is known about whether it is done as a whole.
fn reviewed(view: &sei_types::store::ReviewView) -> Value {
    let line = |text: &str| crate::daemon::one_line(text, 200);
    let mut shown = json!({ "needed": view.required, "says": "nobody reviewed what is there now" });
    if let Some(review) = &view.current {
        shown["says"] = json!(review.verdict);
        let found = review.findings.iter().take(MOST_FOUND);
        shown["found"] = json!(found.map(|one| line(one)).collect::<Vec<_>>());
    }
    if view.over {
        let gaps = view.gaps.iter().take(MOST_FOUND);
        shown["all_is_over"] = json!(true);
        shown["version"] = json!(view.version.as_deref().map(|version| &version[..12]));
        shown["gaps"] = json!(gaps.map(|gap| line(&gap.to_string())).collect::<Vec<_>>());
    }
    shown
}

fn repositories(all: &[sei_types::store::Repository]) -> Vec<&str> {
    all.iter().map(|one| one.name.as_str()).collect()
}

/// What the Bot says that the user said. The Space looks whether that is so.
fn quotes(asked: &Value) -> Result<Vec<String>, SeiError> {
    texts(asked, "quotes")
}

fn texts(asked: &Value, name: &str) -> Result<Vec<String>, SeiError> {
    let all = asked[name].as_array().into_iter().flatten();
    let all: Option<Vec<_>> = all.map(|one| Some(one.as_str()?.to_owned())).collect();
    all.ok_or_else(|| invalid(format!("{name} is a list of texts")))
}

async fn look_later(
    store: &StorePool,
    session: &DelegatedSession,
    redactor: &Arc<Redactor>,
    projects: &[Project],
    asked: &Value,
) -> Result<Value, SeiError> {
    let named = |name: &str| {
        asked[name]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let work = match named("work") {
        Some(id) => Some(id.parse().map_err(|_| invalid("name the work by its ID"))?),
        None => None,
    };
    let project = match work {
        Some(_) => None,
        None => Some(one_of(projects, asked)?),
    };
    let wait = json!({ "condition": asked["condition"], "until": asked["until"] });
    let wait = serde_json::from_value(wait)
        .map_err(|e| invalid(format!("Sei cannot wait for this: {e}")))?;
    let later = LookLater {
        work,
        project,
        about: redactor.all(named("about").unwrap_or_default()).text,
        wait,
        asked: asked["asked"] == true,
    };
    let key = canonical(asked)?;
    let turn = session.physical_session_id;
    let looking = store.look_later(turn, &key, &later).await?;
    let id = &looking.duty_id;
    let say = match (looking.asks, later.asked) {
        (true, _) => {
            "You looked at this several times in a row, so the user is asked whether you go on. Do nothing \
             about it until then."
                .to_owned()
        }
        (false, true) => format!(
            "Tell the user in one line what you wait for, until when, and that `sei tasks cancel {id}` ends it."
        ),
        (false, false) => "You are woken once. Until then nobody looks.".to_owned(),
    };
    Ok(
        json!({ "state": if looking.asks { "asks the user" } else { "waiting" }, "duty_id": id,
        "work": looking.work_item_id, "until": looking.until, "note": say }),
    )
}

/// The same request twice in one turn is one.
fn canonical(asked: &Value) -> Result<String, SeiError> {
    sei_types::sanitize::canonical_content_sha256(asked)
        .map_err(|e| invalid(format!("this cannot be read: {e}")))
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
    let mut objective = text("objective").ok_or_else(|| invalid("an objective is required"))?;
    // The agent has files and rules of its own, and only gets what is named here.
    for path in texts(asked, "rules")? {
        let file = store.open_file(session.physical_session_id, &path).await?;
        objective.push_str(&format!(
            "\n\nThis from {} of the Bot, version {}, counts here too:\n\n{}",
            file.path,
            file.version,
            file.text.unwrap_or_default().trim()
        ));
    }
    let proposal = Proposal {
        project_id: project,
        title: text("title").ok_or_else(|| invalid("a title is required"))?,
        objective: Some(objective),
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
        quotes: quotes(asked)?,
        uses: texts(asked, "uses")?,
        how: crate::ways::asked(store, asked, project).await?,
        goal_id: match asked["goal"].as_str().map(str::trim) {
            None | Some("") => None,
            Some(id) => Some(id.parse().map_err(|_| invalid("name the Goal by its ID"))?),
        },
        as_goal: match asked["kind"].as_str() {
            None | Some("task") => false,
            Some("goal") => true,
            Some(_) => return Err(invalid("kind is task or goal")),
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
    (bot, turn): (AgentId, PhysicalSessionId),
    asked: &Value,
) -> Result<ProjectId, SeiError> {
    let bot = store.bots(Some(&bot.to_string())).await?.pop();
    let bot = bot.ok_or_else(|| invalid("no such tool"))?;
    let within = store.within(turn, ids(asked)).await?;
    one_of(&of_these(&its_projects(store, &bot).await?, &within), asked)
}

fn one_of(projects: &[Project], asked: &Value) -> Result<ProjectId, SeiError> {
    let wanted = asked["project"].as_str().unwrap_or_default().trim();
    match exactly(wanted, projects).as_slice() {
        [one] => Ok(*one),
        [] => Err(invalid(
            "no project of yours that this turn is about has that ID, name or URL; `sei_board` lists them",
        )),
        _ => Err(invalid("several projects have that name; give its ID")),
    }
}

/// The projects that these names stand for, one each.
pub(crate) async fn by_name(store: &StorePool, names: &Value) -> Result<Vec<ProjectId>, SeiError> {
    let all = store.projects().await?;
    let names = names.as_array().into_iter().flatten();
    names
        .map(|name| one_of(&all, &json!({ "project": name })))
        .collect()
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
    let is = |(p, state): &&Project| {
        p.project_id.to_string() == wanted
            || state.name == wanted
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
    let is = |(p, state): &&Project| {
        let id = p.project_id.to_string();
        // Each project in one repository is named by the repository's address.
        let source = p.canonical_key.split("#subdir:").next().unwrap_or_default();
        let inside = |address: &String| {
            (address.strip_prefix(source))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        words().any(|word| word == id || word == p.root_path)
            || (!source.is_empty() && addresses.iter().any(inside))
            || says(text, &state.name)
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

    fn back(n: usize, parts: &[usize], read: bool) -> Woken {
        Woken {
            work_item_id: format!("wrk_{n}"),
            title: "t".into(),
            look_for: None,
            why: None,
            parts: parts.iter().map(|n| format!("wrk_{n}")).collect(),
            since: Vec::new(),
            more: false,
            duty_id: format!("dty_{n}"),
            read,
        }
    }

    fn whole(report: usize, projects: usize) -> Value {
        let task = |n: usize| json!({ "id": format!("wrk_{n}"), "title": "t".repeat(200), "last_report": "r".repeat(report) });
        let project = |n: usize| json!({ "id": format!("prj_{n}"), "name": "p".repeat(200) });
        json!({ "tasks": (0..MOST_TASKS).map(task).collect::<Vec<_>>(), "more": false,
            "projects": (0..projects).map(project).collect::<Vec<_>>(), "paused_workflows": [] })
    }

    /// The Tasks whose report is on the board, and all of them.
    fn told(board: &Value) -> (Vec<usize>, Vec<usize>) {
        let tasks = board["tasks"].as_array().unwrap();
        let of = |task: &Value| task["id"].as_str().unwrap()[4..].parse::<usize>().unwrap();
        let told = tasks.iter().filter(|task| task["last_report"].is_string());
        (told.map(of).collect(), tasks.iter().map(of).collect())
    }

    #[test]
    fn a_long_board_loses_old_reports_first_and_what_the_bot_was_woken_for_last() {
        let cut = |report, projects| {
            let (board, shown) = pack(whole(report, projects), vec![back(9, &[49], false)]);
            assert!(board.to_string().len() <= BOARD);
            assert_eq!(shown, ["dty_9"]);
            let (told, all) = told(&board);
            (told, all, board)
        };
        let (told, all, board) = cut(100, 1);
        assert!(told.len() == MOST_TASKS && all.len() == MOST_TASKS);
        let marks = [
            "remaining_unread_duties",
            "more_projects",
            "more_paused_workflows",
            "more_channels",
        ];
        assert!(board["more"] == false && marks.iter().all(|mark| board.get(mark).is_none()));
        let (told, all, board) = cut(REPORT, 1);
        assert!(all.len() == MOST_TASKS && board["more"] == false);
        let newest = told.len() - 2;
        assert!(
            newest > 0 && told[..newest].iter().copied().eq(0..newest),
            "{told:?}"
        );
        assert_eq!(told[newest..], [9, 49]);
        // Not even the titles fit.
        let (told, all, board) = cut(REPORT, 100);
        assert!(told == [9, 49] && all.len() < MOST_TASKS, "{all:?}");
        assert_eq!(board["more"], true);
        assert!(board.get("more_projects").is_none());
        let (told, all, board) = cut(REPORT, 1000);
        assert!(told == [9, 49] && all == [9, 49], "{told:?} {all:?}");
        assert_eq!(board["more_projects"], true);

        // Channels take their place too, and leave some for what the Bot was woken for.
        let event = json!({ "thread": "x".repeat(200), "event": "check_run.completed", "at": "2026-12-22T09:00:00Z" });
        let channels = |n| {
            let mut whole = whole(REPORT, 1);
            whole["channels"] = json!(vec![
                json!({ "channel": "con", "last_events": vec![&event; 5] });
                n
            ]);
            let (board, shown) = pack(whole, vec![back(9, &[49], false)]);
            assert!(board.to_string().len() <= BOARD && shown == ["dty_9"]);
            (
                board["channels"].as_array().unwrap().len(),
                board["more_channels"] == true,
            )
        };
        assert_eq!(channels(5), (5, false));
        assert!(channels(100).1);
    }

    #[test]
    fn only_what_is_on_the_board_counts_as_shown() {
        // The reports of four Tasks fit twice.
        let parts = |n: usize| [n, n + 1, n + 2, n + 3];
        let duty = |n: usize, read| back(n, &parts(n), read);
        let all = vec![
            duty(0, false),
            duty(10, false),
            duty(20, false),
            duty(30, true),
        ];
        let (board, shown) = pack(whole(REPORT, 1000), all);
        assert_eq!(shown, ["dty_0", "dty_10"]);
        assert_eq!(board["remaining_unread_duties"], 1);
        assert_eq!(board["waiting"].as_array().unwrap().len(), 2);
        assert_eq!(told(&board).0, [parts(0), parts(10)].concat());
        // What this turn saw before is not counted as unread.
        let (board, shown) = pack(whole(10, 1), vec![duty(20, false), duty(0, true)]);
        assert!(shown.len() == 2 && board.get("remaining_unread_duties").is_none());

        // As long as it gets, in text that takes six times as much in JSON.
        let long = |n: usize| "\u{1}".repeat(n);
        let mut one = back(0, &(0..5000).collect::<Vec<_>>(), false);
        (one.title, one.why, one.look_for) = (long(300), Some(long(5000)), Some(long(32 * 1024)));
        let heard = |n: usize| sei_types::store::Heard {
            at: n.to_string(),
            by: "user".into(),
            text: long(1500),
        };
        one.since = (0..4).map(heard).collect();
        let (board, shown) = pack(whole(REPORT, 1000), vec![one, duty(10, false)]);
        assert!(board.to_string().len() <= BOARD);
        assert_eq!(shown, ["dty_0"]);
        let one = &board["waiting"][0];
        assert!(one["parts_left_out"] == 4900 && one["more"] == true);
        assert_eq!(one["since"][0]["at"], "3", "the newest stays");
        assert!(one["look_for"].as_str().unwrap().ends_with("did not fit]"));
        assert!(!board["projects"].as_array().unwrap().is_empty());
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
            let state = ProjectState {
                name: title.into(),
                ..Default::default()
            };
            (project, state)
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
