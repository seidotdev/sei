//! `sei bot`: specialists that answer, and suggest work that Sessions then carry out.
use crate::{aside, attended, by_a_person, call, fail, line, new_key, next_line, waited};
use serde_json::{Value, json};
use std::path::Path;

/// What a message to a specialist is about. It never mixes up what it knows of two projects.
#[derive(clap::Args)]
pub struct About {
    /// The one project that this is about, by its ID, name or Git URL. Without this and the next two it
    /// is the one that you name in the message, or else what you last talked about.
    #[arg(long)]
    project: Option<String>,
    /// All projects of this Goal together, if the Bot leads it and works in each of them.
    #[arg(long, value_name = "GOAL", conflicts_with = "project")]
    goal: Option<String>,
    /// No project.
    #[arg(long, conflicts_with_all = ["project", "goal"])]
    no_project: bool,
}

impl About {
    fn asked(self) -> Value {
        match (self.project, self.goal, self.no_project) {
            (Some(project), _, _) => json!({ "project": project }),
            (_, Some(goal), _) => json!({ "goal": goal }),
            (_, _, true) => json!("nothing"),
            _ => Value::Null,
        }
    }
}

#[derive(clap::Subcommand)]
pub enum Bot {
    /// Create a Bot. It has no files and no shell: it answers, and suggests Tasks.
    Create {
        /// What you call it by, such as `reviewer`.
        slug: String,
        /// What it answers and does. It turns down everything else.
        #[arg(long, value_name = "TEXT")]
        specialty: String,
        /// The full IDs of the only projects it may suggest work in. Without any it only answers.
        #[arg(long, value_name = "PROJECT", value_delimiter = ',')]
        projects: Vec<String>,
        #[arg(long)]
        title: Option<String>,
        /// codex or claude. The work it starts runs on the same.
        #[arg(long)]
        harness: Option<String>,
        #[arg(long, requires = "harness")]
        model: Option<String>,
        /// How much its model is to think, as in `sei exec`.
        #[arg(long, requires = "harness")]
        effort: Option<String>,
    },
    /// Every Bot, with where it may work.
    List {
        #[arg(long)]
        json: bool,
    },
    /// One Bot, with what it may start by itself and what waits for you.
    Status {
        bot: String,
        #[arg(long)]
        json: bool,
    },
    /// Say something to a Bot, and wait for its answer.
    ///
    /// What it suggests waits for you, except one single Task that you just asked for at a
    /// terminal in a project that you named, and what `sei bot policy` lets it start.
    Send {
        bot: String,
        #[arg(required_unless_present_any = ["ephemeral", "btw"])]
        message: Option<String>,
        /// Ask it something that is not kept: not in its conversation, and nowhere else in Sei.
        /// It answers from its Tasks and what it knows, and can do nothing. Without a message
        /// you can ask one question after the other.
        #[arg(long, conflicts_with = "btw")]
        ephemeral: bool,
        /// The same, about its conversation so far.
        #[arg(long)]
        btw: bool,
        /// A text or an image that goes with it. `evt_…#1` is the second one of an earlier message.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["ephemeral", "btw"])]
        attach: Vec<String>,
        /// Send along what is filled in in its open panels, which `sei bot panels` shows. An agent
        /// elsewhere may want that with every message.
        #[arg(long, conflicts_with_all = ["ephemeral", "btw"])]
        with_panels: bool,
        #[command(flatten)]
        about: About,
    },
    /// Show the open panels of an agent elsewhere, or do something about one of them.
    Panels {
        bot: String,
        /// Show all that is in this one, with what was filled in and not sent yet.
        #[arg(long, value_name = "PANEL", group = "one")]
        show: Option<String>,
        /// Let all that is filled in in this one go to the agent with every message, as it wants.
        #[arg(long, value_name = "PANEL", group = "one")]
        allow: Option<String>,
        /// Do not let it any more.
        #[arg(long, value_name = "PANEL", group = "one")]
        disallow: Option<String>,
        /// Take out of this one what was filled in and not sent yet, on all devices.
        #[arg(long, value_name = "PANEL", group = "one")]
        clear: Option<String>,
        /// Close this one.
        #[arg(long, value_name = "PANEL", group = "one")]
        close: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Change what a Bot runs on, or where it may work. Either ends what it may start by itself
    /// there.
    Set {
        bot: String,
        /// What it answers and does from now on.
        #[arg(long, value_name = "TEXT")]
        specialty: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long, requires = "harness")]
        model: Option<String>,
        /// How much its model is to think, as in `sei exec`.
        #[arg(long, requires = "harness")]
        effort: Option<String>,
        /// Projects it may work in from now on.
        #[arg(long, value_name = "PROJECT", value_delimiter = ',')]
        bind: Vec<String>,
        /// Projects it may no longer work in. What runs there goes on.
        #[arg(long, value_name = "PROJECT", value_delimiter = ',')]
        unbind: Vec<String>,
        /// Projects where it may from now on read what was handed in for a Goal that it leads, and
        /// nothing else.
        #[arg(long, value_name = "PROJECT", value_delimiter = ',')]
        reads: Vec<String>,
        #[arg(long, value_name = "PROJECT", value_delimiter = ',')]
        no_reads: Vec<String>,
        /// Tasks in its charge whose history it may read from now on: messages, and what was
        /// run and what came of it. Without this it knows only a run's last words.
        #[arg(long, value_name = "TASK", value_delimiter = ',')]
        read_diary: Vec<String>,
        #[arg(long, value_name = "TASK", value_delimiter = ',')]
        no_read_diary: Vec<String>,
    },
    /// What it keeps between conversations.
    Memory {
        #[command(subcommand)]
        action: crate::memory::Memory,
    },
    /// The Markdown files that say how it works: AGENTS.md, SOUL.md and others.
    Files {
        #[command(subcommand)]
        action: crate::files::Files,
    },
    /// Stop a Bot and all that runs for it. Nothing new starts for it until you resume it.
    Pause { bot: String },
    /// Let a paused Bot, and what waits for it, go on.
    Resume { bot: String },
    /// Start a Bot's conversation over, when it is stuck or holds on to something wrong. Its history,
    /// notes and Tasks stay, and what runs for it goes on. It is told what is open, but not what
    /// was said before. What waits in its line is held until you let it go on.
    Reset {
        bot: String,
        /// Why, for its history. The Bot does not see it.
        #[arg(long, value_name = "TEXT")]
        reason: String,
    },
    /// What a Bot suggested and nobody has answered yet.
    Proposals {
        #[command(subcommand)]
        action: Proposals,
    },
    /// What a Bot may start without asking.
    Policy {
        #[command(subcommand)]
        action: Policy,
    },
}

#[derive(clap::Subcommand)]
pub enum Proposals {
    List {
        bot: String,
    },
    /// Start it, in a sandbox of its own.
    Approve {
        bot: String,
        task: String,
    },
    /// Turn it down. The Bot may not start the same work by itself later.
    Withdraw {
        bot: String,
        task: String,
    },
}

#[derive(clap::Subcommand)]
pub enum Policy {
    Get {
        bot: String,
    },
    /// Let a permission that an emergency stop suspended hold again.
    Restore {
        bot: String,
        permission: String,
    },
    /// Let Sei start this Bot over once it saw two turns in a row fail and end its conversation,
    /// or no longer. Its model then has nothing of the conversation; what was only said there may
    /// have to be said again. Its history, notes and Tasks stay, and your messages wait for you.
    Restart {
        bot: String,
        /// How long this holds, on the model that the Bot has now.
        #[arg(long, value_name = "N", default_value_t = 30)]
        days: u32,
        /// Ask first again.
        #[arg(long, conflicts_with = "days")]
        withdraw: bool,
    },
    /// Let it do things by itself in one project, or have it ask again. Each permission is given
    /// by itself, and holds for what the Bot runs on now unless `--on` names something else.
    Set {
        bot: String,
        #[arg(long)]
        project: String,
        /// Start single Tasks without asking.
        #[arg(
            long,
            conflicts_with = "propose_first",
            required_unless_present_any = ["propose_first", "allow_plugin_retry", "allow_delegation", "not_on"]
        )]
        allow_dispatch: bool,
        /// Have paused work of a plugin tried again without asking, each once.
        #[arg(long, conflicts_with = "propose_first")]
        allow_plugin_retry: bool,
        /// Let the Sessions that work for it have others look into something while they wait. Those
        /// others may not do the same again without asking.
        #[arg(long, conflicts_with = "propose_first", requires = "budget_usd")]
        allow_delegation: bool,
        /// With `--allow-delegation`: they may also run things, in a sandbox.
        #[arg(long, requires = "allow_delegation")]
        with_commands: bool,
        /// What each of these may use, in US dollars as estimated. It counts for the Task that asked
        /// as well.
        #[arg(long, value_name = "USD", requires = "allow_delegation")]
        budget_usd: Option<f64>,
        /// What the work may run on, such as `codex` or `claude:opus`. Give it several times for
        /// several. Each holds only for the address, the account and the rules it has now.
        #[arg(long, value_name = "HARNESS[:MODEL]", conflicts_with = "propose_first")]
        on: Vec<String>,
        /// Start nothing on this any more. What else was allowed stays.
        #[arg(
            long,
            value_name = "HARNESS[:MODEL]",
            conflicts_with_all = ["propose_first", "allow_dispatch", "allow_plugin_retry", "allow_delegation"]
        )]
        not_on: Option<String>,
        /// Withdraw all permissions for this project.
        #[arg(long)]
        propose_first: bool,
        /// How many may be open there at once, with `--allow-dispatch` or `--allow-delegation`.
        #[arg(long, value_name = "N", default_value_t = 1)]
        max_open: u32,
        /// How long this holds.
        #[arg(long, value_name = "N", default_value_t = 30)]
        days: u32,
    },
}

type Done = Result<(), (u8, String)>;

fn text<'a>(from: &'a Value, key: &str) -> &'a str {
    from[key].as_str().unwrap_or_default()
}

/// All that a permission is for, and where each of them sends what it is told.
pub(super) fn runs_on(grant: &Value) -> String {
    let route = |route: &Value| {
        let model = route["model"].as_str().unwrap_or("default");
        let (to, said) = (&route["to"], |key: &str| route["to"][key].as_str());
        let mut told = format!(
            "{}/{model} at {}",
            text(route, "provider"),
            text(to, "endpoint")
        );
        for (what, said) in [("in", said("region")), ("kept", said("retention"))] {
            if let Some(said) = said {
                told.push_str(&format!(", {what} {said}"));
            }
        }
        line(&told)
    };
    let all: Vec<_> = all(&grant["on"]).map(route).collect();
    match all.is_empty() {
        true => line(text(grant, "model")),
        false => all.join("; "),
    }
}

fn all(from: &Value) -> impl Iterator<Item = &Value> {
    from.as_array().into_iter().flatten()
}

pub async fn find(home: &Path, bot: &str) -> Result<Value, (u8, String)> {
    let name = bot.trim_start_matches('@');
    let mut found = (call(home, "bot.list", json!({ "bot": name }), None).await).map_err(fail)?;
    match found.get_mut(0).map(Value::take) {
        Some(bot) => Ok(bot),
        None => Err((
            2,
            format!("there is no Bot {}; see `sei bot list`", line(bot)),
        )),
    }
}

/// `sei project add --goal`: the project's coordinator hears at once what is to be reached.
pub async fn kickoff(home: &Path, path: &Path, goal: String, mut choice: Value) -> Done {
    by_a_person().map_err(fail)?;
    if choice["harness"].is_null() {
        let sei = find(home, "@sei").await?["choice"].take();
        if sei.is_null() {
            let why = "nothing was added, because nobody said what the coordinator runs on; name it with `--harness`";
            return Err((2, why.into()));
        }
        choice =
            json!({ "harness": sei["provider"], "model": sei["model"], "effort": sei["effort"] });
    }
    let path = std::path::absolute(path).map_err(|e| (2, e.to_string()))?;
    let params = json!({ "path": path });
    let made = call(home, "project.register", params, Some(new_key())).await;
    let made = made.map_err(fail)?;
    println!("added {}", text(&made, "project_id"));
    let lead = find(home, text(&made, "coordinator_slug")).await?;
    choice["change"] = json!("choose");
    change(home, text(&lead, "id"), choice).await?;
    send(home, &lead, goal, &[], false, Value::Null).await
}

/// `sei exec --ephemeral`: the Bot named, the project's own, or the one of the Space.
pub async fn ask(
    home: &Path,
    agent: Option<String>,
    project: Option<String>,
    question: String,
) -> Done {
    let bot = match project {
        None => find(home, agent.as_deref().unwrap_or("@sei")).await?,
        Some(project) => {
            let bots = (call(home, "bot.list", json!({}), None).await).map_err(fail)?;
            let its = |bot: &&Value| {
                bot["role"] == "project_coordinator" && all(&bot["projects"]).any(|p| *p == project)
            };
            let found = all(&bots).find(its).cloned();
            found.ok_or_else(|| (2, "there is no such project; use its full ID".to_owned()))?
        }
    };
    aside::ask(
        home,
        text(&bot, "id"),
        "ephemeral",
        Some(question),
        (None, None),
        Value::Null,
    )
    .await
}

async fn change(home: &Path, bot: &str, params: Value) -> Result<Value, (u8, String)> {
    let mut params = params;
    params["bot"] = find(home, bot).await?["id"].take();
    let done = call(home, "bot.change", params, Some(new_key())).await;
    done.map_err(fail)
}

pub async fn run(home: &Path, action: Bot) -> Done {
    match action {
        Bot::Create {
            slug,
            specialty,
            projects,
            title,
            harness,
            model,
            effort,
        } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "slug": slug.trim_start_matches('@'), "specialty": specialty,
                "projects": projects, "title": title, "harness": harness, "model": model,
                "effort": effort });
            let bot = call(home, "bot.create", params, Some(new_key())).await;
            show(&bot.map_err(fail)?);
        }
        Bot::List { json } => {
            let bots = (call(home, "bot.list", json!({}), None).await).map_err(fail)?;
            if json {
                println!("{bots}");
                return Ok(());
            }
            for bot in all(&bots) {
                println!(
                    "{}  {:<8}  @{}  {}",
                    text(bot, "id"),
                    state(bot),
                    text(bot, "slug"),
                    line(text(bot, "title"))
                );
            }
        }
        Bot::Status { bot, json } => {
            let bot = find(home, &bot).await?;
            if json {
                println!("{bot}");
                return Ok(());
            }
            show(&bot);
            proposals(home, &bot).await?;
        }
        Bot::Send {
            bot,
            message,
            ephemeral,
            btw,
            attach,
            with_panels,
            about,
        } => {
            let bot = find(home, &bot).await?;
            let about = about.asked();
            let mode = match (ephemeral, btw) {
                (true, _) => "ephemeral",
                (_, true) => "btw",
                _ => {
                    let message = message.unwrap_or_default();
                    return send(home, &bot, message, &attach, with_panels, about).await;
                }
            };
            let id = text(&bot, "id");
            return aside::ask(home, id, mode, message, (None, None), about).await;
        }
        Bot::Panels {
            bot,
            show,
            allow,
            disallow,
            clear,
            close,
            json,
        } => {
            let bot = find(home, &bot).await?;
            let target = text(&bot, "id");
            let ask = async |method: &str, params: Value| {
                call(home, method, params, None).await.map_err(fail)
            };
            if let Some(panel) = show {
                println!(
                    "{:#}",
                    ask("panel.draft", json!({ "panel_id": panel })).await?
                );
                return Ok(());
            }
            let found = ask("panel.list", json!({ "target": target })).await?;
            let panels = found["panels"].as_array().map_or(&[][..], Vec::as_slice);
            if let Some(panel) = allow {
                by_a_person().map_err(fail)?;
                let one = panels.iter().find(|one| one["panel_id"] == *panel);
                let to = one.map_or(&Value::Null, |one| &one["wants"]["to"]);
                let params =
                    json!({ "target": target, "panel_id": panel, "allow": true, "to": to });
                let done = ask("panel.allow", params).await?;
                println!("all that is filled in there goes to {}", text(&done, "to"));
            } else if let Some(panel) = disallow {
                by_a_person().map_err(fail)?;
                let params = json!({ "target": target, "panel_id": panel, "allow": false });
                ask("panel.allow", params).await?;
                println!("nothing goes from there any more");
            } else if let Some(panel) = clear {
                by_a_person().map_err(fail)?;
                ask("panel.clear", json!({ "panel_id": panel })).await?;
                println!("cleared");
            } else if let Some(panel) = close {
                by_a_person().map_err(fail)?;
                ask("panel.close", json!({ "panel_id": panel })).await?;
                println!("closed");
            } else if json {
                println!("{found}");
            } else {
                for one in panels {
                    let filled = match one["filled_in"] == true {
                        true => "  something is filled in",
                        false => "",
                    };
                    println!("{}{filled}", text(one, "panel_id"));
                    println!("  {}", line(text(one, "summary")));
                    if let Some(to) = one["wants"]["to"].as_str() {
                        println!(
                            "  {}",
                            match one["wants"]["allowed"] == true {
                                true => format!("all that is filled in goes to {to}"),
                                false => format!(
                                    "no message goes out until you --allow that all that is \
                                     filled in goes to {to}, or --close it"
                                ),
                            }
                        );
                    }
                }
            }
        }
        Bot::Set {
            bot,
            specialty,
            harness,
            model,
            effort,
            bind,
            unbind,
            reads,
            no_reads,
            read_diary,
            no_read_diary,
        } => {
            by_a_person().map_err(fail)?;
            let lists = [
                &bind,
                &unbind,
                &reads,
                &no_reads,
                &read_diary,
                &no_read_diary,
            ];
            let nothing = harness.is_none() && specialty.is_none();
            if nothing && lists.iter().all(|list| list.is_empty()) {
                return Err((
                    2,
                    "say what to change: --specialty, --harness, --bind, --unbind, --reads, --no-reads, --read-diary or --no-read-diary"
                        .into(),
                ));
            }
            if let Some(specialty) = specialty {
                crate::memory::specialty(home, &bot, specialty).await?;
            }
            for (tasks, allow) in [(read_diary, true), (no_read_diary, false)] {
                for task in tasks {
                    let params = json!({ "change": "read_task", "task_id": task, "allow": allow });
                    change(home, &bot, params).await?;
                }
            }
            if !(bind.is_empty() && unbind.is_empty()) {
                let params = json!({ "change": "projects", "bind": bind, "unbind": unbind });
                change(home, &bot, params).await?;
            }
            if !(reads.is_empty() && no_reads.is_empty()) {
                let params = json!({ "change": "evidence", "add": reads, "remove": no_reads });
                change(home, &bot, params).await?;
            }
            if harness.is_some() {
                let params = json!({ "change": "choose", "harness": harness, "model": model,
                    "effort": effort });
                change(home, &bot, params).await?;
            }
            show(&find(home, &bot).await?);
        }
        Bot::Reset { bot, reason } => {
            by_a_person().map_err(fail)?;
            let bot = find(home, &bot).await?;
            let params = json!({ "bot": bot["id"], "reason": reason,
                "previous_seq": bot["context_reset_seq"] });
            let done = call(home, "bot.reset_context", params, Some(new_key())).await;
            done.map_err(fail)?;
            let slug = text(&bot, "slug");
            println!("@{slug} starts over with your next message");
            println!("what waited is held; `sei session queue list @{slug}` shows it");
        }
        Bot::Pause { bot } => {
            let done = change(home, &bot, json!({ "change": "pause" })).await?;
            println!("paused @{}", text(&done, "slug"));
            for session in all(&done["stopped"]) {
                println!("stopped {}", session.as_str().unwrap_or_default());
            }
            let left: Vec<&str> = all(&done["unconfirmed"])
                .filter_map(Value::as_str)
                .collect();
            if !left.is_empty() {
                let left = left.join(", ");
                return Err((
                    1,
                    format!(
                        "not seen to stop in time: {left}. Nothing new starts; pause again to go on"
                    ),
                ));
            }
        }
        Bot::Resume { bot } => {
            by_a_person().map_err(fail)?;
            let done = change(home, &bot, json!({ "change": "resume" })).await?;
            println!("@{} goes on", text(&done, "slug"));
        }
        Bot::Files { action } => return crate::files::run(home, action).await,
        Bot::Memory { action } => return crate::memory::run(home, action).await,
        Bot::Proposals { action } => return answer(home, action).await,
        Bot::Policy { action } => match action {
            Policy::Get { bot } => dispatch(&find(home, &bot).await?),
            Policy::Restore { bot, permission } => {
                by_a_person().map_err(fail)?;
                let params = json!({ "change": "restore", "grant_id": permission });
                dispatch(&change(home, &bot, params).await?);
            }
            Policy::Restart {
                bot,
                days,
                withdraw,
            } => {
                by_a_person().map_err(fail)?;
                let days = (!withdraw).then_some(days);
                let params = json!({ "change": "restart", "days": days });
                dispatch(&change(home, &bot, params).await?);
            }
            Policy::Set {
                bot,
                project,
                allow_dispatch,
                allow_plugin_retry,
                allow_delegation,
                with_commands,
                budget_usd,
                on,
                not_on,
                propose_first,
                max_open,
                days,
            } => {
                by_a_person().map_err(fail)?;
                if !on.is_empty() && !allow_dispatch && !allow_delegation {
                    let why = "--on goes with --allow-dispatch or --allow-delegation";
                    return Err((2, why.into()));
                }
                if let Some(not_on) = not_on {
                    let params =
                        json!({ "change": "not_on", "project_id": project, "on": [not_on] });
                    dispatch(&change(home, &bot, params).await?);
                    return Ok(());
                }
                if propose_first {
                    let before = find(home, &bot).await?;
                    let params = json!({ "change": "propose_first", "project_id": project });
                    dispatch(&change(home, &bot, params).await?);
                    let mut none = true;
                    for (kind, what) in [
                        ("dispatch", "starting Tasks"),
                        ("plugin_retry", "having paused work tried again"),
                        ("delegation", "having others do something for its Tasks"),
                    ] {
                        let held = all(&before[kind]).filter(|grant| {
                            grant["project_id"] == project.as_str()
                                && (grant["revoked_reason"].is_null()
                                    || grant["revoked_reason"] == "suspended")
                        });
                        for grant in held {
                            println!("withdrawn: {what}, {}", line(text(grant, "id")));
                            none = false;
                        }
                    }
                    if none {
                        println!("nothing was withdrawn: it had no permission there");
                    }
                    return Ok(());
                }
                if allow_dispatch {
                    let params = json!({ "change": "allow_dispatch", "project_id": project,
                        "max_open": max_open, "days": days, "on": on });
                    let done = change(home, &bot, params).await?;
                    if !allow_plugin_retry && !allow_delegation {
                        dispatch(&done);
                    }
                }
                if allow_delegation {
                    let params = json!({ "change": "allow_delegation", "project_id": project,
                        "max_open": max_open, "days": days, "runs": with_commands, "on": on,
                        "budget": { "maxUsdPerTaskEstimated": budget_usd } });
                    let done = change(home, &bot, params).await?;
                    if !allow_plugin_retry {
                        dispatch(&done);
                    }
                }
                if allow_plugin_retry {
                    let params = json!({ "change": "allow_plugin_retry", "project_id": project,
                        "days": days });
                    dispatch(&change(home, &bot, params).await?);
                }
            }
        },
    }
    Ok(())
}

async fn answer(home: &Path, action: Proposals) -> Done {
    let (bot, task, method) = match &action {
        Proposals::List { bot } => return proposals(home, &find(home, bot).await?).await,
        Proposals::Approve { bot, task } => (bot, task, "work_item.approve"),
        Proposals::Withdraw { bot, task } => (bot, task, "work_item.cancel"),
    };
    by_a_person().map_err(fail)?;
    let bot = find(home, bot).await?;
    if !all(&bot["proposals"]).any(|id| id == task.as_str()) {
        let why = "that is not one of its suggestions that wait; see `sei bot proposals list`";
        return Err((2, why.into()));
    }
    let done = call(
        home,
        method,
        json!({ "work_item_id": task }),
        Some(new_key()),
    )
    .await;
    let done = done.map_err(fail)?;
    match (method, done["run"]["not_started"].as_str()) {
        ("work_item.cancel", _) => println!("withdrawn {task}"),
        (_, Some(why)) => {
            let next = format!("start it with `sei tasks run {task}`");
            return Err((
                1,
                format!("approved, but not started: {}; {next}", line(why)),
            ));
        }
        _ => println!("started {task}; stop it with `sei tasks cancel {task}`"),
    }
    Ok(())
}

async fn send(
    home: &Path,
    bot: &Value,
    message: String,
    attach: &[String],
    with_panels: bool,
    about: Value,
) -> Done {
    let before = open_tasks(home, bot).await?;
    let mut params = json!({ "target": bot["id"], "content": message, "interactive": attended(), "about": about,
        "attach": crate::attach::hand_over(home, attach).await? });
    if with_panels {
        params["panels"] = json!(true);
    }
    let sent = (call(home, "agent.send", params, Some(new_key())).await).map_err(fail)?;
    if sent["redacted"] == true {
        eprintln!("a secret was removed from this message; the Bot gets it without");
    }
    // With one project there is nothing to mix up.
    if let Some(its) = sent["projects"].as_array()
        && all(&bot["projects"]).nth(1).is_some()
    {
        let known = (call(home, "project.list", json!({}), None).await).map_err(fail)?;
        let names: Vec<&str> = (known.as_array().into_iter().flatten())
            .filter(|project| its.contains(&project["project_id"]))
            .map(|project| text(project, "name"))
            .collect();
        match names.is_empty() {
            true => eprintln!("about no project"),
            false => eprintln!("about {}", line(&names.join(", "))),
        }
    }
    let params =
        json!({ "target": bot["id"], "queue_item_id": sent["queue_item_id"], "wait": true });
    let item = (call(home, "agent.queue_list", params, None).await).map_err(fail)?;
    waited(&item)?;
    // Newest first: its answer is what it said after the last thing it was told.
    let params = json!({ "session_id": crate::session_of(text(bot, "id")), "limit": 100 });
    let page = (call(home, "diary.read", params, None).await).map_err(fail)?;
    let mut said: Vec<&Value> = all(&page["entries"])
        .take_while(|e| text(e, "kind") != "message.user")
        .filter(|e| text(e, "kind") == "message.assistant")
        .collect();
    said.reverse();
    for part in said {
        println!("{}", text(part, "text"));
        if part["truncated"] == true {
            eprintln!(
                "sei: shortened; `sei logs {}` has all of it",
                text(bot, "id")
            );
        }
    }
    let after = open_tasks(home, bot).await?;
    let id = |task: &Value| text(task, "id").to_owned();
    let new = after
        .iter()
        .filter(|task| !before.iter().any(|b| id(b) == id(task)));
    for task in new {
        println!("{}", suggestion(bot, task));
    }
    Ok(())
}

/// The Tasks this Bot is in charge of that are not closed.
pub async fn open_tasks(home: &Path, bot: &Value) -> Result<Vec<Value>, (u8, String)> {
    let mut tasks = (call(home, "work_item.board", json!({}), None).await).map_err(fail)?;
    let tasks = tasks.as_array_mut().map(std::mem::take).unwrap_or_default();
    let its = |task: &Value| task["bot_id"] == bot["id"] && text(task, "lifecycle") == "open";
    Ok(tasks.into_iter().filter(its).collect())
}

async fn proposals(home: &Path, bot: &Value) -> Done {
    let waiting = open_tasks(home, bot).await?;
    for task in waiting.iter().filter(|t| text(t, "plan_status") == "draft") {
        println!("{}", suggestion(bot, task));
    }
    Ok(())
}

/// One Task with where it runs, on what, and how to answer or stop it.
pub fn suggestion(bot: &Value, task: &Value) -> String {
    let id = text(task, "id");
    let waits = text(task, "plan_status") == "draft";
    let mut said = format!(
        "{}  {}\n  project: {}\n  runs on: {}, in a sandbox\n",
        if waits { "suggested" } else { "started" },
        line(text(task, "title")),
        text(task, "project_id"),
        next_line(&bot["choice"])
    );
    for (name, key) in [("objective", "objective"), ("done when", "done_when")] {
        if let Some(wanted) = task[key].as_str() {
            said.push_str(&format!("  {name}: {}\n", line(wanted)));
        }
    }
    let slug = text(bot, "slug");
    said + &match waits {
        true => format!(
            "  start it:  sei bot proposals approve {slug} {id}\n  turn down: sei bot proposals withdraw {slug} {id}"
        ),
        false => format!("  stop it:   sei tasks cancel {id}"),
    }
}

fn state(bot: &Value) -> &str {
    match bot["paused_at"].is_null() {
        true => text(bot, "status"),
        false => "paused",
    }
}

fn show(bot: &Value) {
    println!(
        "{}  {}  @{}  {}",
        text(bot, "id"),
        state(bot),
        text(bot, "slug"),
        line(text(bot, "title"))
    );
    if let Some(specialty) = bot["specialty"].as_str() {
        println!("  specialty: {}", line(specialty));
    }
    match bot["choice"].is_null() {
        true => println!("  runs on: nothing yet; `sei bot set --harness` chooses"),
        false => println!("  runs on: {}", next_line(&bot["choice"])),
    }
    dispatch(bot);
    for task in all(&bot["reads"]).filter_map(Value::as_str) {
        println!("  may read the history of {task}");
    }
    for project in all(&bot["evidence"]).filter_map(Value::as_str) {
        println!(
            "  may read what was handed in for its Goals in {project}, and nothing else there"
        );
    }
}

/// Each project with what the Bot may do there.
fn dispatch(bot: &Value) {
    let restart = &bot["restart"];
    match restart["revoked_reason"].as_str() {
        _ if restart.is_null() => {}
        None => println!(
            "  started over by itself if it fails twice in a row on {}, until {}: {}",
            line(text(restart, "model")),
            text(restart, "expires_at"),
            line(text(restart, "id"))
        ),
        Some("suspended") => println!(
            "  an emergency stop suspended {}, by which it was started over by itself",
            line(text(restart, "id"))
        ),
        Some(why) => println!(
            "  you are asked before it is started over: the permission is {}",
            line(&why.replace('_', " "))
        ),
    }
    if all(&bot["projects"]).next().is_none() {
        println!("  no projects: it only answers");
    }
    let suspended = |project: &Value| {
        let of = |g: &&Value| g["project_id"] == *project && g["revoked_reason"] == "suspended";
        (all(&bot["dispatch"]).find(of)).map(|g| text(g, "id").to_owned())
    };
    let ended = |project: &Value, why: &str| {
        let mut last = all(&bot["dispatch"]).filter(|g| g["project_id"] == *project);
        last.any(|g| g["revoked_reason"] == why)
    };
    for project in all(&bot["projects"]) {
        let grant = all(&bot["dispatch"])
            .find(|g| g["project_id"] == *project && g["revoked_reason"].is_null());
        let may = match grant {
            Some(grant) => format!(
                "starts Tasks by itself on {}, {} open at most, until {}",
                runs_on(grant),
                grant["max_open"],
                text(grant, "expires_at")
            ),
            None => match suspended(project) {
                Some(id) => format!("asks first; an emergency stop suspended {id}"),
                None if ended(project, "rejected") => {
                    "asks first, because you turned down what came of one of its Tasks".into()
                }
                None if ended(project, "device_revoked") => {
                    "asks first, because the device that let it start Tasks has no access any more"
                        .into()
                }
                None => "asks first".into(),
            },
        };
        println!("  {}  {may}", project.as_str().unwrap_or_default());
        let asks = all(&bot["delegation"]).find(|g| g["project_id"] == *project);
        if let Some(asks) = asks {
            let id = line(text(asks, "id"));
            match asks["revoked_reason"].as_str() {
                None => println!(
                    "    its Sessions have others {} by themselves on {}, {} open at most and up to ${} each, until {}: {id}",
                    if asks["tries"] == true {
                        "read and run things"
                    } else {
                        "read"
                    },
                    runs_on(asks),
                    asks["max_open"],
                    asks["budget"]["maxUsdPerTaskEstimated"],
                    text(asks, "expires_at")
                ),
                Some("suspended") => println!(
                    "    an emergency stop suspended {id}, by which its Sessions had others do something"
                ),
                Some(_) => {}
            }
        }
        let retry = all(&bot["plugin_retry"]).find(|g| g["project_id"] == *project);
        if let Some(retry) = retry {
            let id = line(text(retry, "id"));
            match retry["revoked_reason"].as_str() {
                None => println!(
                    "    has paused work of plugins tried again once by itself on {}, until {}: {id}",
                    line(text(retry, "model")),
                    text(retry, "expires_at")
                ),
                Some("suspended") => println!(
                    "    an emergency stop suspended {id}, by which it had paused work tried again"
                ),
                Some("device_revoked") => println!(
                    "    has no paused work tried again, because the device that allowed it has no access any more"
                ),
                Some(_) => {}
            }
        }
    }
}
