//! `sei tasks` and `sei run`: what is to be done, and each time it was tried.
use crate::{Verify, attended, by_a_person, call, exec, fail, line, new_key, race, send};
use sei_types::policy::SpendingLimit;
use serde_json::{Value, json};
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Tasks {
    /// Add a Task, or a Goal that Tasks work towards. Nothing runs yet.
    Create {
        #[arg(long)]
        project: String,
        /// A check delivers nothing. At its times its Bot looks whether there is something to do
        /// for the Goal, and suggests it. `sei tasks schedule` sets the times.
        #[arg(long, value_parser = ["task", "goal", "check"], default_value = "task")]
        kind: String,
        /// Make it a part of this Task or Goal, which then only groups its parts and never runs
        /// itself.
        #[arg(long, value_name = "TASK")]
        parent: Option<String>,
        /// The Goal it works towards, also for a Goal. A part always has the Goal of its parent.
        #[arg(long, value_name = "GOAL")]
        goal: Option<String>,
        /// A Task that has to be completed first, of any project. Repeat for each.
        #[arg(long, value_name = "TASK")]
        depends_on: Vec<String>,
        /// Work from this result, in exactly this version, such as `art_…@2`; `sei results list`
        /// shows them. Repeat for each.
        #[arg(long = "use", value_name = "RESULT")]
        uses: Vec<String>,
        /// Only propose it. It takes no place among the open Tasks of its Goal until you approve it.
        #[arg(long)]
        draft: bool,
        /// For a new Goal: let this Task, with its parts and Sessions, work towards it.
        #[arg(long, value_name = "TASK")]
        from_task: Option<String>,
        /// What to do, for the model.
        #[arg(long, value_name = "TEXT")]
        objective: Option<String>,
        /// For a check: read this instead of asking the Bot, because others write there. What
        /// comes of it only ever runs in a sandbox. Repeat for each.
        #[arg(long, value_name = "CREDENTIAL:/PATH")]
        read: Vec<String>,
        /// When it is done, for the model.
        #[arg(long, value_name = "TEXT")]
        done_when: Option<String>,
        /// Start no more turns once they cost this much, by what the harness estimates. Codex
        /// does not say what a turn costs, so there only `--budget-tokens` limits it.
        #[arg(long, value_name = "USD", value_parser = usd)]
        budget_usd: Option<SpendingLimit>,
        /// Start no more turns once they used this many tokens, in and out.
        #[arg(long, value_name = "N")]
        budget_tokens: Option<u64>,
        /// Close it when a run passed, instead of asking you to accept what it delivered.
        #[arg(long)]
        no_review: bool,
        /// Have a model that had no part in it look at what it delivers. It cannot be accepted
        /// before that model says that it is done. A Goal always needs this.
        #[arg(long)]
        review: bool,
        /// Remind you once in `sei feed list` when it is completed.
        #[arg(long)]
        notify: bool,
        /// For a Goal: it is never done, such as looking after a release, and goes on until
        /// `sei tasks end`.
        #[arg(long)]
        ongoing: bool,
        /// Change nothing: `reads` only looks at the code of one commit, without a shell, a network
        /// or your credentials. `tries` may build and test in a sandbox that is never delivered.
        #[arg(long, value_parser = ["reads", "tries"])]
        way: Option<String>,
        /// Who is to do it, and nobody else: a harness, such as `claude:opus`, or a Bot whose
        /// specialty it is to follow, such as `@reviewer`.
        #[arg(long, value_name = "WHO")]
        with: Option<String>,
        /// Let all Tasks with this name, which ask exactly the same, work without seeing what the
        /// others found until each of them is done.
        #[arg(long, value_name = "NAME", requires = "way")]
        apart: Option<String>,
        /// A Task whose result helps but is not waited for. Repeat for each.
        #[arg(long, value_name = "TASK")]
        refers_to: Vec<String>,
        /// A repository of the project to work in, by its name, instead of the project's own folder.
        /// Repeat for each: with several, the Task gets a copy of each.
        #[arg(long, value_name = "NAME")]
        repo: Vec<String>,
        #[command(flatten)]
        verify: Verify,
        title: String,
    },
    /// List Tasks and Goals, newest first, with how the last run of each ended.
    Board {
        #[arg(long, value_parser = ["all", "task", "goal"], default_value = "all")]
        kind: String,
        #[arg(long)]
        json: bool,
    },
    /// Show what a Task or a Goal goes back to, or which of them go back to a message.
    Origin {
        /// Its ID, or the ID of the message, as `sei logs --positions` shows it.
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// List the Goals, with how many Tasks of each are open and which wait for each other.
    Goals {
        #[arg(long)]
        json: bool,
    },
    /// Change what a Task or a Goal says. A run that began already keeps the text it began with,
    /// and so does `sei run retry`. The next run gets the new one.
    #[command(group = clap::ArgGroup::new("what").required(true).multiple(true)
        .args(["title", "objective", "done_when", "command", "ongoing", "review"]))]
    Edit {
        id: String,
        #[arg(long, value_name = "TEXT")]
        title: Option<String>,
        /// What to do, for the model. An empty text takes it away.
        #[arg(long, value_name = "TEXT")]
        objective: Option<String>,
        /// When it is done, for the model. An empty text takes it away.
        #[arg(long, value_name = "TEXT")]
        done_when: Option<String>,
        /// For a Goal: whether it goes on until you end it.
        #[arg(long, value_name = "on|off", value_parser = super::on_off)]
        ongoing: Option<bool>,
        /// Whether it can only be accepted once a model that had no part in it says that it is done.
        #[arg(long, value_name = "on|off", value_parser = super::on_off)]
        review: Option<bool>,
        #[command(flatten)]
        verify: Verify,
    },
    /// Add a new Task with the text and the check of this one. It has no part in what this one
    /// waits for, was allowed, may use or did, and gets a Session of its own.
    Copy {
        task: String,
        /// Another title.
        #[arg(long, value_name = "TEXT")]
        title: Option<String>,
        /// Only propose it, until you approve it.
        #[arg(long)]
        draft: bool,
    },
    /// Have another Bot lead a Task or a Goal, with all that the Bot before led in it. Its Sessions
    /// go on as they are.
    Lead {
        id: String,
        /// The Bot, such as `@release`.
        bot: String,
        /// A part that has a Bot of its own and is to go over as well. It then follows what it is a
        /// part of again. Repeat for each.
        #[arg(long, value_name = "ID")]
        also: Vec<String>,
        /// The code from when you looked at what goes over. Without it nothing is changed.
        #[arg(long, value_name = "CODE")]
        seen: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Change what a Task waits for or may use, or give it a Goal; or how many Tasks a Goal may have.
    Update {
        id: String,
        /// A Task that has to be completed first. Repeat for each.
        #[arg(long, value_name = "TASK")]
        depends_on: Vec<String>,
        /// It no longer waits for this Task. Repeat for each.
        #[arg(long, value_name = "TASK")]
        not_depends_on: Vec<String>,
        /// From its next run on, work from this result, in exactly this version, also instead of
        /// another version of it. Repeat for each.
        #[arg(long = "use", value_name = "RESULT")]
        uses: Vec<String>,
        /// It no longer works from this result. Repeat for each.
        #[arg(long = "not-use", value_name = "RESULT")]
        not_uses: Vec<String>,
        /// Let the Task, with its parts and Sessions, work towards this Goal, for good.
        #[arg(long, conflicts_with = "auto_pick")]
        goal: Option<String>,
        /// Let a Goal without an end that is a part of another one go on by itself.
        #[arg(long, conflicts_with_all = ["depends_on", "not_depends_on", "uses", "not_uses", "goal", "max_open", "max_drafts", "budget_usd", "budget_tokens", "no_budget", "share_results", "auto_pick"])]
        no_goal: bool,
        /// For a Goal: how many of its Tasks may be open at once. It is 5 at first.
        #[arg(long, value_name = "N")]
        max_open: Option<u32>,
        /// For a Goal: how many drafts may wait for you at once. It is 5 at first.
        #[arg(long, value_name = "N")]
        max_drafts: Option<u32>,
        /// Start no more turns once they cost this much, by what the harness estimates. Codex
        /// does not say what a turn costs, so there only `--budget-tokens` limits it.
        #[arg(long, value_name = "USD", value_parser = usd)]
        budget_usd: Option<SpendingLimit>,
        /// Start no more turns once they used this many tokens, in and out.
        #[arg(long, value_name = "N")]
        budget_tokens: Option<u64>,
        /// Take its budget away.
        #[arg(long, conflicts_with_all = ["budget_usd", "budget_tokens"])]
        no_budget: bool,
        /// Whether agents in the project may find what this Task found and delivered, or for a
        /// Goal, what its Tasks do.
        #[arg(long, value_name = "on|off", value_parser = super::on_off)]
        share_results: Option<bool>,
        /// For a race: whether Sei picks by itself when there is no doubt.
        #[arg(long, value_name = "on|off", value_parser = super::on_off)]
        auto_pick: Option<bool>,
        /// With `--goal` or `--no-goal`: the code from when you looked at what that would bring.
        /// Without it nothing is changed.
        #[arg(long, value_name = "CODE")]
        seen: Option<String>,
    },
    /// Let a draft become an open Task. Several at once each need the version that you read, as in
    /// `wrk_…@<version>`; one that changed since is left as it is, and the others go on.
    Approve {
        #[arg(required = true, value_name = "TASK")]
        tasks: Vec<String>,
        /// The version you read, as `sei feed list` shows it. A Task that somebody outside can still
        /// add to needs it.
        #[arg(long, value_name = "VERSION")]
        seen: Option<String>,
    },
    /// Let what a check suggests, or what a Bot suggests for a Goal that it leads, start from now on
    /// without asking you, always in a sandbox. What waits for you already still does.
    ///
    /// For a Goal this holds for all of its parts too, and replaces what you said of it before. The
    /// Goal needs a budget. What you say of a Goal inside it can only be less.
    #[command(group = clap::ArgGroup::new("how").required(true).args(["days", "off"]))]
    Allow {
        #[arg(value_name = "CHECK|GOAL")]
        id: String,
        /// Of a Goal: only in this project. Give it several times for several. Without it, in all
        /// that its Bot works in.
        #[arg(long, requires = "days")]
        project: Vec<String>,
        /// Of a Goal: what the work may run on, such as `codex` or `claude:opus`. Give it several
        /// times for several. Without it, on what its Bot runs on.
        #[arg(long, value_name = "HARNESS[:MODEL]", requires = "days")]
        on: Vec<String>,
        /// Of a Goal: how many that nobody was asked about may be open in it at once. Without it, as
        /// many as the Goal may have.
        #[arg(long, value_name = "N", requires = "days")]
        max_open: Option<u32>,
        /// For so many days, 90 at most.
        #[arg(long)]
        days: Option<u32>,
        /// Ask me again each time.
        #[arg(long)]
        off: bool,
    },
    /// Let something go on that Sei stopped or set aside by itself: a check that suggests nothing
    /// more or asks about each suggestion again, a suggestion that nobody answered for two weeks,
    /// or a schedule.
    Resume { task: String },
    /// Make this Task a Goal, which can have Tasks and Goals of its own. Its ID, its Session, its runs
    /// and what waits for it stay. Only you accept a Goal, so it no longer closes by itself.
    Promote {
        task: String,
        /// The code from when you looked at what that would bring. Without it nothing is changed.
        #[arg(long, value_name = "CODE")]
        seen: Option<String>,
    },
    /// Whether the Task's agent goes on by itself with a pull request that it opened from its own
    /// branch: after failed checks, after what you ask for there, and when the branch it is to go
    /// into has moved on and both clash. At most twice in a row; then you are asked. It never merges.
    ///
    /// Sei learns of all that from a GitHub channel of the project. See `sei channel`.
    Follow {
        task: String,
        #[arg(value_name = "on|off", value_parser = crate::on_off)]
        on: bool,
    },
    /// Begin nothing new for a Goal: no check, no suggestion, no next time of a schedule. What was
    /// approved is still carried out.
    End { goal: String },
    /// Give a Task to two or three agents at once. Each works in a checkout of its own, all of them
    /// from the same commit. The Task's check then judges each result in a new checkout, where
    /// changes to the check itself do not count.
    ///
    /// Waits for all of them. Exits 0 only when one did what was asked. When none did, the same
    /// command starts another round.
    Race {
        task: String,
        /// Two or three harnesses, each with a model if you want to name one, such as
        /// `codex,claude:opus`.
        #[arg(
            id = "race",
            long = "with",
            value_name = "HARNESS[:MODEL]",
            value_delimiter = ',',
            required = true
        )]
        with: Vec<String>,
        #[command(flatten)]
        how: race::RaceRules,
        /// How often each may repair after its check failed: once, or not at all.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(0..=1))]
        repair_attempts: Option<u8>,
        /// Let the harnesses see this environment variable. Repeat for each.
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Return once they have started. They go on.
        #[arg(long)]
        no_wait: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show the candidates of a race side by side.
    Compare {
        race: String,
        #[arg(long)]
        json: bool,
    },
    /// Go on with one candidate of a race. The others keep what they did. Nothing is delivered.
    Pick {
        candidate: String,
        /// The version you looked at, as `sei tasks compare` shows it. If anything changed since,
        /// nothing is done.
        #[arg(long, value_name = "VERSION")]
        seen: String,
        /// Stop the others, which only a candidate that passed the check allows.
        #[arg(long)]
        stop_others: bool,
    },
    /// Take the choice back, so that another candidate can be picked.
    Unpick { race: String },
    /// Have a model that had no part in it look at what a Task delivered, or at a Goal whose Tasks
    /// are done. It gets no tools, and what it says accepts nothing.
    ///
    /// Exits 0 only when it says that all is done.
    Review {
        task: String,
        /// Ask this one instead of those that you set up, such as `codex` or `claude:opus`.
        #[arg(long, value_name = "HARNESS[:MODEL]")]
        with: Option<String>,
        /// Only show what was said last.
        #[arg(long, conflicts_with = "with")]
        last: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show what a check or a reviewer found wrong with a Task since its context began anew. When it
    /// runs again, the agent is told the three newest that still count.
    Failures {
        task: String,
        /// Do not tell the next try about this one.
        #[arg(long, value_name = "FAILURE", conflicts_with_all = ["correct", "restore"])]
        ignore: Option<String>,
        /// Tell the next try what you say about this one as well.
        #[arg(
            long,
            value_name = "FAILURE",
            requires = "says",
            conflicts_with = "restore"
        )]
        correct: Option<String>,
        #[arg(long, value_name = "TEXT", requires = "correct")]
        says: Option<String>,
        /// Take back what you said about this one, or that it is to be ignored.
        #[arg(long, value_name = "FAILURE")]
        restore: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Accept what a Task delivered. What waited for it may go on. A Goal is completed once a model
    /// that had no part in it says that it is done.
    Complete {
        task: String,
        /// The version you looked at, as `sei feed list` shows it. When anything about it changed
        /// since, nothing is accepted.
        #[arg(long, value_name = "VERSION")]
        seen: Option<String>,
    },
    /// Bring what a completed Task left to a branch: it is put together with what is there, checked
    /// again if that makes a difference, and kept on a line of its own. Your branch only moves
    /// with `sei project apply`.
    ///
    /// Exits 0 only when it was delivered.
    Deliver {
        task: String,
        /// The branch, instead of the one that the project's folder is on.
        #[arg(long, value_name = "BRANCH")]
        to: Option<String>,
        /// Which of the repositories that it worked in, by its name. Each is delivered by itself.
        #[arg(long, value_name = "NAME")]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Give a Task up. Its history stays. With the ID of something that is looked at later, only that ends.
    Cancel { task: String },
    /// Have a Task run by itself: at the times of a crontab, again and again after some time,
    /// once, or whenever something happened outside. A time that Sei was not running for is made up for within ten minutes, and once at
    /// most; after that it is only noted.
    #[command(group = clap::ArgGroup::new("when").required(true).args(["cron", "every", "at", "on", "off"]))]
    Schedule {
        task: String,
        /// Five fields: minute, hour, day of the month, month and weekday, such as `0 9 * * 1-5`.
        #[arg(long, value_name = "EXPRESSION")]
        cron: Option<String>,
        /// Such as `30m` or `12h`.
        #[arg(long, value_name = "TIME")]
        every: Option<String>,
        /// Such as `2026-12-24T21:00`.
        #[arg(long, value_name = "TIME")]
        at: Option<String>,
        /// The full ID of a channel. The Task runs soon after somebody that the channel allows did
        /// something, once for all that comes until then.
        #[arg(long, value_name = "CHANNEL")]
        on: Option<String>,
        /// Only for these, such as `pull_request` or `pull_request.opened`.
        #[arg(
            long = "event",
            value_name = "KIND",
            value_delimiter = ',',
            requires = "on"
        )]
        events: Vec<String>,
        /// Only if the event says this, such as `repository.name=api`. Repeat for each.
        #[arg(long = "match", value_name = "PATH=VALUE", requires = "on", value_parser = says)]
        matches: Vec<(String, String)>,
        /// It only runs when somebody asks for it again.
        #[arg(long)]
        off: bool,
        /// The time zone of `--cron` and `--at`, such as Europe/Paris, instead of the Space's.
        #[arg(long, value_name = "ZONE", conflicts_with_all = ["every", "on", "off"])]
        timezone: Option<String>,
        /// Where the first run works, instead of the project's own checkout.
        #[arg(long, conflicts_with = "off")]
        workspace: Option<String>,
        /// What the first run is on. Later ones stay on what the Session is on.
        #[arg(long, value_name = "NAME", conflicts_with = "off")]
        harness: Option<String>,
        #[arg(long, conflicts_with = "off")]
        model: Option<String>,
        /// How much its model is to think, as in `sei exec`.
        #[arg(long, conflicts_with = "off")]
        effort: Option<String>,
        /// Let the harness see this environment variable. Repeat for each.
        #[arg(long = "pass-env", value_name = "NAME", conflicts_with = "off")]
        pass_env: Vec<String>,
    },
    /// Run a Task once and wait for it. Every run of a Task uses the same Session.
    ///
    /// Exits 0 only when the run is completed, with its check passed if the Task has one. Of a
    /// check, let somebody look now; that does not wait.
    Run {
        task: String,
        /// Where the first run works, instead of the project's own checkout. The Task stays there.
        #[arg(long)]
        workspace: Option<String>,
        /// Let the first run start from what this completed Task left, although it was not delivered
        /// yet, in a checkout of its own. That one has to be delivered first later.
        #[arg(long, value_name = "TASK", conflicts_with = "workspace")]
        on: Option<String>,
        /// What the project's settings say on the first run, and what ran last on a later one, unless
        /// you name it: codex, claude or pi.
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// How much the model is to think, as in `sei exec`.
        #[arg(long)]
        effort: Option<String>,
        /// Let the harness see this environment variable. Repeat for each.
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Start the model over: it gets the Task and nothing from earlier runs. Files stay as
        /// they are, and you still see all of the history.
        #[arg(long, value_name = "WHY", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        fresh_context: Option<String>,
        /// Nobody saw how the last run ended, and you checked what it left behind.
        #[arg(long)]
        reviewed: bool,
        /// Return once the run is durably accepted. It goes on.
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum Runs {
    /// List runs, newest first.
    List {
        /// Only those of this Task.
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one run: the Task as it was then, its attempts and how it ended.
    Show { run_id: String },
    /// Try the last run of a Task again if it failed, and wait for it: with the Task, the check
    /// and the harness as they were then, in the same Session, as the next attempt of that run.
    ///
    /// To use the Task as it is now, run it again with `sei tasks run`.
    Retry {
        run_id: String,
        /// Let the harness see this environment variable. Repeat for each.
        #[arg(long = "pass-env", value_name = "NAME")]
        pass_env: Vec<String>,
        /// Return once the attempt is durably accepted. It goes on.
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(clap::Subcommand)]
pub enum Gates {
    /// List what waited for an answer, newest first.
    List {
        /// Only what still waits.
        #[arg(long)]
        pending: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show all that would be allowed.
    Inspect { gate_id: String },
    /// Allow exactly what was asked for, once. The run goes on in the background.
    Approve {
        gate_id: String,
        /// Something the model should know, or the answer when the gate is a question.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
    /// Refuse it, which ends the run.
    Deny {
        gate_id: String,
        /// Kept with the answer. The model does not get it.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
}

pub async fn gates(home: &Path, action: Gates) -> Result<(), (u8, String)> {
    let (gate_id, answer, note) = match &action {
        Gates::List { pending, json } => {
            let found = list(home, json!({ "pending": pending })).await?;
            if *json {
                println!("{}", json!(found));
                return Ok(());
            }
            for gate in &found {
                let first = &gate["requests"][0];
                println!(
                    "{}  {:<9}  {}  {}",
                    text(gate, "gate_id"),
                    text(gate, "status"),
                    text(gate, "created_at"),
                    line(first["what"].as_str().unwrap_or(text(gate, "title")))
                );
            }
            return Ok(());
        }
        Gates::Inspect { gate_id } => {
            let found = list(home, json!({ "gate_id": gate_id })).await?;
            let gate = (found.first()).ok_or_else(|| (2, format!("there is no gate {gate_id}")))?;
            println!("{}", serde_json::to_string_pretty(gate).unwrap_or_default());
            return Ok(());
        }
        Gates::Approve { gate_id, note } => (gate_id, "approve", note),
        Gates::Deny { gate_id, reason } => (gate_id, "deny", reason),
    };
    by_a_person().map_err(fail)?;
    let params = json!({ "gate_id": gate_id, "answer": answer, "note": note });
    let sent = send(home, "gate.resolve", params, Some(new_key())).await;
    sent.map_err(fail)
}

/// How a Task is carried out if it is not ordinary work, and what it has nothing from.
pub fn how(of: &Value, say: impl Fn(String)) {
    match of["way"].as_str() {
        Some("reads") => say("only reads the code, so there is nothing to deliver".into()),
        Some("tries") => say("tries it out in a sandbox, so there is nothing to deliver".into()),
        _ => {}
    }
    let repositories = of["repositories"].as_array().into_iter().flatten();
    let names: Vec<_> = repositories
        .filter_map(|one| one["name"].as_str())
        .collect();
    if !names.is_empty() {
        say(line(&format!("works in {}", names.join(", "))));
    }
    let who = &of["worker"];
    if let Some(harness) = who["provider"].as_str() {
        let model = who["model"].as_str().map(|model| format!(":{model}"));
        let bot = who["bot"].as_str().map(|bot| format!(" as {bot}"));
        let (model, bot) = (model.unwrap_or_default(), bot.unwrap_or_default());
        say(line(&format!("only {harness}{model}{bot} may do it")));
    }
    if of["apart"] == true {
        say("does not see what others find who are asked the same, until each is done".into());
    }
    for need in of["needs"].as_array().into_iter().flatten() {
        let id = need["work_item_id"].as_str().or(need["task"].as_str());
        let needed = match need["needed"] == true {
            true => "needs",
            false => "refers to",
        };
        let state = need["state"].as_str().filter(|state| *state != "done");
        let state = state.map(|state| format!(", nothing there yet: {}", state.replace('_', " ")));
        let id = id.unwrap_or_default();
        say(line(&format!("{needed} {id}{}", state.unwrap_or_default())));
    }
}

/// Which other work had this one done, and whether that waits.
pub fn delegated(of: &Value, say: impl Fn(String)) {
    let Some(by) = of["work_item_id"].as_str() else {
        return;
    };
    let waits = match of["why"].as_str() {
        _ if of["waits"] == true => {
            format!("which waits for it until {}", text(of, "until"))
        }
        Some("done") => "which has the result".into(),
        Some("late") => "which went on without it, because it took too long".into(),
        Some("dropped") => "which goes on without it, as you said".into(),
        _ => "which waits for it no longer".into(),
    };
    say(line(&format!(
        "the agent at work on {by} asked for this, {waits}"
    )));
}

pub async fn run(home: &Path, action: Tasks) -> Result<(), (u8, String)> {
    match action {
        Tasks::Create {
            project,
            kind,
            parent,
            goal,
            depends_on,
            uses,
            draft,
            from_task,
            objective,
            read,
            done_when,
            budget_usd,
            budget_tokens,
            no_review,
            review,
            notify,
            ongoing,
            way,
            with,
            apart,
            refers_to,
            repo,
            verify,
            title,
        } => {
            if from_task.is_some() {
                by_a_person().map_err(fail)?;
            }
            let params = json!({ "project_id": project, "kind": kind, "parent_id": parent,
                "goal_id": goal, "title": title, "objective": objective, "read": read, "done_when": done_when,
                "depends_on": depends_on, "uses": uses, "draft": draft, "from_task_id": from_task,
                "budget": budget(budget_usd, budget_tokens), "no_review": no_review, "review": review, "notify": notify, "ongoing": ongoing,
                "way": way, "with": with, "apart": apart, "refers": refers_to, "repositories": repo,
                "verify": verify.command, "repair_attempts": verify.repair_attempts });
            let sent = send(home, "work_item.create", params, Some(new_key())).await;
            sent.map_err(fail)
        }
        Tasks::Board { kind, json } => {
            let mut items = board(home, None).await?;
            items.retain(|item| kind == "all" || item["kind"] == kind.as_str());
            if json {
                println!("{}", json!(items));
                return Ok(());
            }
            for item in &items {
                let state = match (&item["lifecycle"], item["runs"].get(0)) {
                    (lifecycle, _) if lifecycle != "open" => lifecycle.as_str().unwrap_or("?"),
                    _ if item["plan_status"] != "ready" => text(item, "plan_status"),
                    _ if item["check"].is_object() => "check",
                    (_, None) => "open",
                    (_, Some(last)) => outcome(last),
                };
                println!(
                    "{}  {:<4}  {state:<9}  {}",
                    text(item, "id"),
                    text(item, "kind"),
                    line(text(item, "title"))
                );
                if let Some(why) = item["held_back"].as_str() {
                    println!("    {why}");
                }
                how(item, |told| println!("    {told}"));
                delegated(&item["delegated"], |told| println!("    {told}"));
                scheduled(&item["schedule"], |told| println!("    {told}"));
                looked(&item["check"], |told| println!("    {told}"));
                if let Some(times) = item["noticed"]["times"].as_u64().filter(|n| *n > 1) {
                    println!("    checks came upon it {times} times");
                }
                used(&item["budget"], |told| println!("    {told}"));
                allowed(&item["scope"], |told| println!("    {told}"));
                for one in item["waits"].as_array().into_iter().flatten() {
                    println!("    {}", later(one));
                }
                for one in item["pulls"].as_array().into_iter().flatten() {
                    println!("    {}", pull(one));
                }
                for one in item["deliveries"].as_array().into_iter().flatten() {
                    let to = text(one, "line");
                    let told = match text(one, "state") {
                        "sent" => format!("delivered to {to}"),
                        "sending" => format!("being delivered to {to}"),
                        "unknown" => format!("perhaps delivered to {to}"),
                        _ => format!("not delivered to {to}: {}", line(text(one, "reason"))),
                    };
                    println!("    {told}");
                }
            }
            Ok(())
        }
        Tasks::Origin { id, json } => {
            if id.starts_with("evt_") {
                let from = all(home, "work_item.board", json!({ "event_id": id })).await?;
                if json {
                    println!("{}", json!(from));
                    return Ok(());
                }
                if from.is_empty() {
                    println!("Nothing goes back to that, as far as is known.");
                }
                for item in &from {
                    println!("{}  {}", text(item, "id"), line(text(item, "title")));
                }
                return Ok(());
            }
            let item = board(home, Some(&id)).await?.pop();
            let item =
                item.ok_or_else(|| fail(crate::worker::invalid("there is no such Task or Goal")))?;
            let origins = item["origins"].as_array().cloned().unwrap_or_default();
            if json {
                println!("{}", json!(origins));
                return Ok(());
            }
            if origins.is_empty() {
                println!("Nobody knows any more what this goes back to.");
            }
            for next in item["led_to"].as_array().into_iter().flatten() {
                println!(
                    "led to    {}  {}",
                    text(next, "work_item_id"),
                    line(text(next, "title"))
                );
            }
            for one in &origins {
                let of = line(text(one, "of"));
                let what = match text(one, "kind") {
                    "person" => "somebody made it directly".to_owned(),
                    "message" => format!("message {of} to {}", text(one, "session_id")),
                    "work" => format!("other work, {of}"),
                    kind => format!("the {kind} {of}"),
                };
                let when = if one["began"] == true {
                    "made for"
                } else {
                    "also"
                };
                let gone = if one["erased"] == true {
                    ", erased since"
                } else {
                    ""
                };
                let through = match one["through"].as_str() {
                    Some(from) => format!(" (through {from})"),
                    None => String::new(),
                };
                println!("{when:<8}  {what}{gone}{through}");
                if let Some(said) = one["quote"].as_str() {
                    said.lines()
                        .for_each(|said| println!("          > {}", line(said)));
                }
            }
            Ok(())
        }
        Tasks::Goals { json } => {
            let goals = all(home, "work_item.goals", json!({})).await?;
            if json {
                println!("{}", json!(goals));
                return Ok(());
            }
            for goal in &goals {
                println!(
                    "{}  {}/{} open  {}/{} drafts  {}",
                    text(goal, "id"),
                    goal["open"],
                    goal["max_open"],
                    goal["drafts"],
                    goal["max_drafts"],
                    line(text(goal, "title"))
                );
                if goal["ongoing"] == true && goal["lifecycle"] == "open" {
                    println!("    goes on until you end it");
                }
                if goal["stands_still"] == true {
                    println!("    nothing happened for it in 7 days");
                }
                if let Some(cost) = goal["cost_microusd"].as_f64() {
                    let done = goal["completed"].as_f64().unwrap_or_default();
                    let each = match done > 0.0 {
                        true => format!(", about ${:.2} for each", cost / 1e6 / done),
                        false => String::new(),
                    };
                    let least = if goal["without_cost"] == true {
                        " at least"
                    } else {
                        ""
                    };
                    println!(
                        "    in 7 days: {done} completed,{least} about ${:.2} used{each}",
                        cost / 1e6
                    );
                }
                if let Some(n) = goal["set_aside"].as_u64().filter(|n| *n > 0) {
                    println!(
                        "    {n} suggestions set aside, since nobody answered them for two weeks; `sei tasks board` shows them as parked"
                    );
                }
                if let Some(spare) = goal["spare_microusd"].as_f64() {
                    println!(
                        "    about ${:.2} of its budget is not set aside for a Task",
                        spare / 1e6
                    );
                }
                blocked(&goal["stuck"], |told| println!("    {told}"));
            }
            Ok(())
        }
        Tasks::Update {
            id,
            depends_on,
            not_depends_on,
            uses,
            not_uses,
            goal,
            no_goal,
            max_open,
            max_drafts,
            budget_usd,
            budget_tokens,
            no_budget,
            share_results,
            auto_pick,
            seen,
        } => {
            let moves = goal.is_some() || no_goal;
            if moves {
                by_a_person().map_err(fail)?;
            } else if seen.is_some() {
                return Err((2, "--seen goes with --goal or --no-goal".into()));
            }
            if let Some(on) = auto_pick {
                race::auto_pick(home, &id, on).await?;
            }
            if share_results == Some(true) {
                by_a_person().map_err(fail)?;
            }
            let budget = match no_budget {
                true => json!({}),
                false => budget(budget_usd, budget_tokens),
            };
            let params = json!({ "work_item_id": id, "depends_on": depends_on,
                "not_depends_on": not_depends_on, "uses": uses, "not_uses": not_uses, "goal_id": goal, "no_goal": no_goal, "max_open": max_open,
                "max_drafts": max_drafts, "budget": budget, "share_results": share_results, "seen": seen });
            if moves && seen.is_none() {
                return would_bring(home, "work_item.update", params).await;
            }
            change(home, "work_item.update", params).await
        }
        Tasks::Edit {
            id,
            title,
            objective,
            done_when,
            ongoing,
            review,
            verify,
        } => {
            if review.is_some() {
                by_a_person().map_err(fail)?;
            }
            let params = json!({ "work_item_id": id, "title": title, "objective": objective,
                "done_when": done_when, "ongoing": ongoing, "review": review, "verify": verify.command,
                "repair_attempts": verify.repair_attempts });
            change(home, "work_item.edit", params).await
        }
        Tasks::Copy { task, title, draft } => {
            let params = json!({ "work_item_id": task, "title": title, "draft": draft });
            let sent = send(home, "work_item.copy", params, Some(new_key())).await;
            sent.map_err(fail)
        }
        Tasks::Lead {
            id,
            bot,
            also,
            seen,
            json,
        } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "work_item_id": id, "bot": bot, "seen": seen, "also": also });
            if seen.is_some() {
                return change(home, "work_item.lead", params).await;
            }
            let plan = call(home, "work_item.lead", params, Some(new_key())).await;
            let plan = plan.map_err(fail)?;
            if json {
                println!("{plan}");
                return Ok(());
            }
            let moves = plan["moves"].as_array().map_or(&[][..], Vec::as_slice);
            if moves.is_empty() {
                println!("{bot} leads it already");
                return Ok(());
            }
            if let Some(now) = plan["now"].as_str() {
                println!("@{now} leads it now");
            }
            println!("{bot} would lead:");
            for one in moves {
                let now = match (one["running"] == true, one["questions"].as_u64()) {
                    (_, Some(1..)) => "  waits for your answer",
                    (true, _) => "  running",
                    _ if one["check"] == true => "  looks by itself",
                    _ => "",
                };
                println!(
                    "  {}  {:<4}  {}{now}",
                    text(one, "id"),
                    text(one, "kind"),
                    line(text(one, "title"))
                );
                if let Some(open @ 1..) = one["duties"].as_u64() {
                    println!("      {open} of what came back is not dealt with yet");
                }
                for action in one["actions"].as_array().into_iter().flatten() {
                    println!("      {}", line(action.as_str().unwrap_or("?")));
                }
            }
            for one in plan["stays"].as_array().into_iter().flatten() {
                println!(
                    "  has a lead of its own, and keeps it unless you add --also: {}",
                    one.as_str().unwrap_or("?")
                );
            }
            println!(
                "It runs on {}, and sees how far they are and what they delivered. It cannot read the history of their Sessions unless you allow that.\nWhat you allowed the Bot before does not go along.",
                text(&plan["runs_on"], "provider")
            );
            let also: String = also.iter().map(|id| format!(" --also {id}")).collect();
            println!(
                "sei tasks lead {id} {bot}{also} --seen {}",
                text(&plan, "seen")
            );
            Ok(())
        }
        Tasks::Approve { tasks, seen } => {
            if let ([task], Some(seen)) = (&tasks[..], &seen) {
                let asked = json!({ "work_item_id": task, "version": seen });
                return change(home, "work_item.approve", asked).await;
            }
            let read: Vec<_> = (tasks.iter())
                .map(|task| (task.split_once('@')).map_or((&**task, None), |(id, v)| (id, Some(v))))
                .collect();
            if seen.is_some() || (read.len() > 1 && read.iter().any(|(_, seen)| seen.is_none())) {
                let why =
                    "several at once each need the version that you read, as in `wrk_…@<version>`";
                return Err((2, why.into()));
            }
            let mut left = 0;
            for (task, seen) in &read {
                let asked = json!({ "work_item_id": task, "version": seen });
                match change(home, "work_item.approve", asked).await {
                    Err((_, why)) if read.len() > 1 => {
                        eprintln!("{task} still waits: {why}");
                        left += 1;
                    }
                    done => done?,
                }
            }
            match left {
                0 => Ok(()),
                _ => Err((1, format!("{left} of {} still wait for you", read.len()))),
            }
        }
        Tasks::Allow {
            id,
            days,
            off: _,
            project,
            on,
            max_open,
        } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "work_item_id": id, "days": days, "projects": project, "on": on,
                "max_open": max_open });
            change(home, "work_item.allow", params).await?;
            if let Some(item) = board(home, Some(&id)).await?.pop() {
                allowed(&item["scope"], |told| eprintln!("sei: {told}"));
            }
            Ok(())
        }
        Tasks::Resume { task } => {
            by_a_person().map_err(fail)?;
            change(home, "work_item.resume", json!({ "work_item_id": task })).await
        }
        Tasks::Promote { task, seen } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "work_item_id": task, "seen": seen });
            match seen {
                Some(_) => change(home, "work_item.promote", params).await,
                None => would_bring(home, "work_item.promote", params).await,
            }
        }
        Tasks::Follow { task, on } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "work_item_id": task, "on": on });
            change(home, "work_item.follow_pull", params).await
        }
        Tasks::End { goal } => change(home, "work_item.end", json!({ "work_item_id": goal })).await,
        Tasks::Race {
            task,
            with,
            how,
            repair_attempts,
            pass_env,
            no_wait,
            json,
        } => {
            let mut asked = how.asked(&task, &with);
            asked["repair_attempts"] = json!(repair_attempts);
            asked["pass_env"] = json!(pass_env);
            race::start(home, asked, (no_wait, json)).await
        }
        Tasks::Compare { race, json } => race::compare(home, &race, json).await,
        Tasks::Pick {
            candidate,
            seen,
            stop_others,
        } => race::pick(home, &candidate, &seen, stop_others).await,
        Tasks::Unpick { race } => race::unpick(home, &race).await,
        Tasks::Review {
            task,
            with,
            last,
            json,
        } => {
            let (asked, params) = match last {
                true => ("review.get", json!({ "work_item_id": task })),
                false => (
                    "review.start",
                    json!({ "work_item_id": task, "with": with }),
                ),
            };
            let found = call(home, asked, params, None).await.map_err(fail)?;
            let review = &found["current"];
            if json {
                println!("{found}");
            } else if review.is_null() {
                println!("nobody reviewed what is there now");
            } else {
                reviewed(review, |told| println!("{told}"));
            }
            if !json {
                let whole = &found["whole"];
                if whole["done"] == true {
                    let names = whole["shown_by"].as_array().into_iter().flatten();
                    let names: Vec<_> = names.filter_map(|one| one.as_str()).map(line).collect();
                    println!(
                        "its lead found that all of it together is what was wanted, shown by {}",
                        names.join(", ")
                    );
                }
                for gap in found["gaps"].as_array().into_iter().flatten() {
                    let title = gap["title"]
                        .as_str()
                        .map(|title| format!("\"{}\" ", line(title)));
                    println!(
                        "missing: {}{}",
                        title.unwrap_or_default(),
                        line(text(gap, "why"))
                    );
                }
            }
            match review["verdict"].as_str() {
                Some("done") => Ok(()),
                _ => Err((1, "no review says that it is done".into())),
            }
        }
        Tasks::Failures {
            task,
            ignore,
            correct,
            says,
            restore,
            json,
        } => {
            let ignored = ignore.is_some();
            let found = match ignore.or(correct).or(restore) {
                Some(failure) => {
                    by_a_person().map_err(fail)?;
                    let params = json!({ "work_item_id": task, "failure_id": failure,
                        "ignored": ignored, "says": says });
                    call(home, "work_item.note_failure", params, None).await
                }
                None => {
                    call(
                        home,
                        "work_item.failures",
                        json!({ "work_item_id": task }),
                        None,
                    )
                    .await
                }
            };
            let found = found.map_err(fail)?;
            if json {
                println!("{}", found["failures"]);
                return Ok(());
            }
            for one in found["failures"].as_array().into_iter().flatten() {
                println!(
                    "{}  {}  {}",
                    text(one, "id"),
                    text(one, "at"),
                    text(one, "from")
                );
                for told in text(one, "says").lines() {
                    println!("    {}", line(told));
                }
                if let Some(says) = one["correction"].as_str() {
                    println!("    you: {}", line(says));
                }
                if let Some(why) = one["not_told"].as_str() {
                    println!("    not told to the next try: {why}");
                }
            }
            Ok(())
        }
        Tasks::Complete { task, seen } => {
            let asked = json!({ "work_item_id": task, "version": seen });
            change(home, "work_item.complete", asked).await
        }
        Tasks::Deliver {
            task,
            to,
            repo,
            json,
        } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "work_item_id": task, "to": to, "repository": repo });
            let done = call(home, "work_item.deliver", params, Some(new_key())).await;
            let done = done.map_err(fail)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&done).unwrap_or_default()
                );
            }
            let (to, reason) = (text(&done, "line"), text(&done, "reason"));
            match text(&done, "state") {
                _ if json => {}
                "there" => println!("{to} has this already"),
                "sent" => {
                    changes(&done["files"]);
                    if let Some(why) = done["check"]["why"].as_str() {
                        let how = match done["check"]["again"] == true {
                            true => "ran again and passed",
                            false => "did not run again",
                        };
                        println!("its check {how}: {why}");
                    }
                    let repo = to.split_once(':');
                    let repo = repo.map(|(name, _)| format!(" --repo {name}"));
                    println!(
                        "delivered to {to}; `sei project apply{}` brings your branch there",
                        repo.unwrap_or_default()
                    );
                }
                _ => {}
            }
            match text(&done, "state") {
                "there" | "sent" => Ok(()),
                "unknown" => Err((
                    1,
                    format!("nobody knows whether it was delivered: {reason}"),
                )),
                _ => {
                    let output = done["output"].as_str().unwrap_or_default();
                    let output = match output.is_empty() || json {
                        true => String::new(),
                        false => format!("\n{output}"),
                    };
                    Err((1, format!("not delivered to {to}: {reason}{output}")))
                }
            }
        }
        Tasks::Cancel { task } if task.starts_with("dty_") => {
            change(home, "work_item.unwatch", json!({ "duty_id": task })).await
        }
        Tasks::Cancel { task } => {
            change(home, "work_item.cancel", json!({ "work_item_id": task })).await
        }
        Tasks::Schedule {
            task,
            cron,
            every,
            at,
            on,
            events,
            matches,
            off,
            timezone,
            workspace,
            harness,
            model,
            effort,
            pass_env,
        } => {
            // It lets work start later without anybody there.
            by_a_person().map_err(fail)?;
            let params = json!({ "work_item_id": task, "cron": cron, "every": every, "at": at,
                "on": on, "events": events, "off": off,
                "matches": matches.into_iter().collect::<std::collections::BTreeMap<_, _>>(), "zone": timezone, "workspace_id": workspace, "harness": harness,
                "model": model, "effort": effort, "pass_env": pass_env });
            change(home, "work_item.schedule", params).await
        }
        Tasks::Run {
            task,
            workspace,
            on,
            harness,
            model,
            effort,
            pass_env,
            fresh_context,
            reviewed,
            no_wait,
        } => {
            let found = board(home, Some(&task)).await.unwrap_or_default();
            if found.first().is_some_and(|task| task["check"].is_object()) {
                return change(home, "work_item.look", json!({ "work_item_id": task })).await;
            }
            let params = json!({ "work_item_id": task, "workspace_id": workspace, "on": on,
                "harness": harness, "model": model, "effort": effort, "pass_env": pass_env,
                "fresh_context": fresh_context, "reviewed": reviewed,
                "background": no_wait, "interactive": attended() });
            exec(home, "work_item.run_again", params).await
        }
    }
}

/// One line for each file that a delivery changes.
pub(super) fn changes(files: &Value) {
    for file in files.as_array().into_iter().flatten() {
        let count = |name: &str| file[name].as_u64().map_or("-".into(), |n| n.to_string());
        println!(
            "{:<8}  +{} -{}  {}",
            text(file, "status"),
            count("insertions"),
            count("deletions"),
            line(text(file, "path"))
        );
    }
}

pub fn says(given: &str) -> Result<(String, String), String> {
    let (path, value) = given.split_once('=').ok_or("say it as path=value")?;
    Ok((path.into(), value.into()))
}

/// What a reviewer said, and how far it is from whoever did the work.
pub fn reviewed(review: &Value, tell: impl Fn(String)) {
    let verdict = match text(review, "verdict") {
        "done" => "all is done",
        "continue" => "something is missing",
        _ => "nobody can tell",
    };
    let by = match review["reviewer"]["provider"].as_str() {
        Some(provider) => {
            let model = review["reviewer"]["model"].as_str();
            let model = model.map_or(String::new(), |model| format!(" on {}", line(model)));
            let far = match text(review, "independence") {
                "cross_vendor" => "another vendor's model",
                "same_vendor" => "another model of the same vendor",
                _ => "the same model, started anew",
            };
            format!(", says {provider}{model}: {far}")
        }
        None => String::new(),
    };
    tell(format!("review: {verdict}{by}"));
    if let Some(why) = review["fallback"].as_str() {
        tell(format!("    not reviewed from further away: {}", line(why)));
    }
    for finding in review["findings"].as_array().into_iter().flatten() {
        tell(format!(
            "    - {}",
            line(finding.as_str().unwrap_or_default())
        ));
    }
}

pub fn usd(given: &str) -> Result<SpendingLimit, String> {
    let given: f64 = (given.parse()).map_err(|_| "give an amount in US dollars, such as 2.50")?;
    Ok(given.try_into()?)
}

/// The limits that were named, or null.
fn budget(usd: Option<SpendingLimit>, tokens: Option<u64>) -> Value {
    match (usd, tokens) {
        (None, None) => Value::Null,
        _ => json!({ "maxUsdPerTaskEstimated": usd, "maxTokensPerTask": tokens }),
    }
}

/// What counts against a budget. Turns that did not say what they used make it a lower bound.
fn used(budget: &Value, mut tell: impl FnMut(String)) {
    let least = |unknown: &Value| if *unknown == true { "at least " } else { "" };
    if let (Some(limit), Some(spent)) = (
        budget["limit_microusd"].as_f64(),
        budget["spent_microusd"].as_f64(),
    ) {
        tell(format!(
            "used {}about ${:.2} of ${:.2}",
            least(&budget["without_cost"]),
            spent / 1e6,
            limit / 1e6
        ));
    }
    if let Some(max) = budget["max_tokens"].as_u64() {
        let least = least(&budget["without_tokens"]);
        tell(format!("used {least}{} of {max} tokens", budget["tokens"]));
    }
}

/// When it runs next by itself, and what passed since the last time it did.
fn scheduled(schedule: &Value, mut tell: impl FnMut(String)) {
    if let Some(next) = schedule["next_run_at"].as_str() {
        match schedule["waits_since"].as_str() {
            Some(since) => tell(format!(
                "waits for room since {since}: too much waits for you, or as much runs as you allowed"
            )),
            None => tell(format!("runs next at {next}")),
        }
    }
    if let Some(since) = schedule["stopped_at"].as_str() {
        tell(format!(
            "does not run by itself since {since}: the device that set when it does has no access any more; answer in `sei feed list`"
        ));
    }
    let missed = &schedule["missed"];
    if let Some(count) = missed["count"].as_u64() {
        let why = line(text(missed, "why"));
        let last = text(missed, "last");
        tell(format!(
            "{count} of its times passed without a run, the last at {last}: {why}"
        ));
    }
}

/// What the last look of a check came to.
fn looked(check: &Value, mut tell: impl FnMut(String)) {
    let last = &check["last"];
    if let Some(state) = last["state"].as_str() {
        let found = last["tasks"].as_array().map_or(0, Vec::len);
        tell(format!(
            "last look: {state}, {found} found ({})",
            text(last, "at")
        ));
    }
    if let Some(why) = last["failed"].as_str() {
        tell(line(why));
    }
    if let Some(n) = last["left_out"].as_u64().filter(|n| *n > 0) {
        tell(format!(
            "at least {n} more was left for later: the Goal has no place for another suggestion"
        ));
    }
    for title in last["held"].as_array().into_iter().flatten() {
        let title = line(title.as_str().unwrap_or_default());
        tell(format!("found, and not suggested: {title}"));
    }
    let record = &check["record"];
    if record["suggested"].as_u64().is_some_and(|n| n > 0) {
        tell(format!(
            "of {} suggestions you approved {} and turned down {}; {} were done well",
            record["suggested"], record["approved"], record["refused"], record["accepted"]
        ));
    }
    if record["quiet"] == true {
        tell("suggests nothing more, since you turned down several in a row; `sei tasks resume` changes that".into());
    }
    if record["asks_again"] == true {
        tell("asks about each suggestion again, since several that it started were wrong; `sei tasks resume` changes that".into());
    }
    if record["offer"] == true {
        tell("the last ones were all good; `sei tasks allow` with `--days` lets them start without asking you, and with `--off` ends this question".into());
    }
    if let Some(until) = check["starts_until"].as_str() {
        tell(format!(
            "what it suggests starts without asking until {until}"
        ));
    }
}

async fn change(home: &Path, method: &str, params: Value) -> Result<(), (u8, String)> {
    let done = call(home, method, params, Some(new_key())).await;
    let done = done.map_err(fail)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&done).unwrap_or_default()
    );
    if done["redacted"] == true {
        eprintln!("{}", crate::REDACTED);
    }
    blocked(&done["stuck"], |told| eprintln!("sei: {told}"));
    let running = done["unconfirmed"].as_array().map_or(0, Vec::len);
    match running {
        0 => Ok(()),
        _ => Err((
            1,
            format!(
                "{running} of its Tasks did not stop in time and stay open; nothing new starts in it. Cancel it again to go on"
            ),
        )),
    }
}

/// Show what a change would bring for all that goes along, and how to agree to it.
async fn would_bring(home: &Path, method: &str, params: Value) -> Result<(), (u8, String)> {
    let plan = call(home, method, params, Some(new_key())).await;
    let plan = plan.map_err(fail)?;
    println!("Nothing is changed yet. That would bring:");
    for one in plan["work"].as_array().into_iter().flatten() {
        println!(
            "  {}  {:<4}  {}  (version {})",
            text(one, "id"),
            text(&one["now"], "kind"),
            line(text(one, "title")),
            one["revision"]
        );
        let ids = |of: &Value| -> Vec<String> {
            (of.as_array().into_iter().flatten())
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect()
        };
        let says = |of: &Value| {
            let budgets = of["budgets"].as_object().into_iter().flatten();
            let budgets = budgets.map(|(id, limit)| {
                let usd = (limit["maxUsdPerTaskEstimated"].as_f64()).map(|usd| format!("${usd}"));
                let tokens =
                    (limit["maxTokensPerTask"].as_u64()).map(|tokens| format!("{tokens} tokens"));
                let limits: Vec<String> = usd.into_iter().chain(tokens).collect();
                format!("{} of {id}", limits.join(" and "))
            });
            let bot = of["bot_id"]
                .as_str()
                .map(|id| match plan["bots"][id].as_str() {
                    Some(name) => format!("@{name}"),
                    None => id.to_owned(),
                });
            let shared = match of["shared"] == true {
                true => "other work in the project may see them",
                false => "kept back",
            };
            [
                ("it is a", vec![text(of, "kind").to_owned()]),
                (
                    "part of",
                    // A check has only its Goal.
                    (of["parent_id"].as_str().or(of["goal_id"].as_str()))
                        .map(str::to_owned)
                        .into_iter()
                        .collect(),
                ),
                ("led by", bot.into_iter().collect()),
                ("limited by", budgets.collect()),
                ("its results", vec![shared.to_owned()]),
                (
                    "begins without asking, by what you said of",
                    ids(&of["begins"]),
                ),
            ]
        };
        let mut same = true;
        for ((what, now), (_, then)) in says(&one["now"]).into_iter().zip(says(&one["then"])) {
            if now != then {
                same = false;
                let all = |of: Vec<String>| match of.is_empty() {
                    true => "nothing".to_owned(),
                    false => of.join(", "),
                };
                println!("      {what}: {} -> {}", all(now), all(then));
            }
        }
        if same {
            println!("      nothing else");
        }
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-@./:=,".contains(c);
    let again: String = (std::env::args().skip(1))
        .map(|arg| match !arg.is_empty() && arg.chars().all(plain) {
            true => format!(" {arg}"),
            false if cfg!(windows) => format!(" \"{arg}\""),
            false => format!(" '{}'", arg.replace('\'', r"'\''")),
        })
        .collect();
    println!("sei{again} --seen {}", text(&plan, "seen"));
    Ok(())
}

/// What begins in a Goal without asking.
fn allowed(scope: &Value, tell: impl Fn(String)) {
    let Some(projects) = scope["projects"].as_object() else {
        return;
    };
    if let Some(why) = scope["revoked_reason"].as_str() {
        let why = match why {
            "withdrawn" => "you ended that",
            "expired" => "its time is over",
            "suspended" => "an emergency stop suspended that",
            "rejected" => "you turned down what came of it",
            "device_revoked" => "the device that allowed it has no access any more",
            "model_changed" => "its Bot runs on something else now",
            other => other,
        };
        return tell(format!(
            "nothing begins in it without you any more: {}",
            line(why)
        ));
    }
    tell(format!(
        "its Bot begins what it needs without you, {} at once, until {}:",
        scope["max_open"],
        line(text(scope, "expires_at"))
    ));
    for (project, on) in projects {
        let on = crate::bot::runs_on(&json!({ "on": on }));
        tell(format!("  {}  on {on}", line(project)));
    }
}

/// What a Bot looks at later, and until when.
fn later(one: &Value) -> String {
    let condition = &one["condition"];
    let about = match one["about"].as_str() {
        Some(about) => line(about),
        None => match text(condition, "kind") {
            "event" => line(&format!(
                "{} {}",
                text(condition, "thread"),
                text(condition, "event")
            )),
            "workflow" => text(condition, "flow").to_owned(),
            "completed" => "that this is done".to_owned(),
            _ => "the time".to_owned(),
        },
    };
    let state = match text(one, "state") {
        "waits" => format!("waits for {about}, until {}", text(one, "until")),
        "due" => format!("a Bot looks at {about} now"),
        "asks" => format!("needs you: {about}, see `sei feed`"),
        _ => format!("nobody looks at {about} any more, see `sei feed`"),
    };
    format!("{state}  {}", text(one, "duty_id"))
}

/// Tasks that wait for each other, and what somebody can do about it.
fn blocked(stuck: &Value, mut tell: impl FnMut(String)) {
    for wait in stuck.as_array().into_iter().flatten() {
        let waiting: Vec<&str> = (wait["waiting"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect();
        tell(format!(
            "nothing can go on by itself: {} waits for the draft {}, and Goal {} has no place left for it; raise its `--max-open`, cancel a Task, or change what waits",
            waiting.join(", "),
            text(wait, "first"),
            text(wait, "goal_id")
        ));
    }
}

pub async fn runs(home: &Path, action: Runs) -> Result<(), (u8, String)> {
    let (only, wanted) = match &action {
        Runs::List { task, .. } => (task.as_deref(), None),
        Runs::Show { run_id } => (None, Some(run_id)),
        Runs::Retry {
            run_id,
            pass_env,
            no_wait,
        } => {
            let params = json!({ "run_id": run_id, "pass_env": pass_env, "background": no_wait,
                "interactive": attended() });
            return exec(home, "run.retry", params).await;
        }
    };
    let mut found = Vec::new();
    for item in board(home, only).await? {
        for run in item["runs"].as_array().into_iter().flatten() {
            let mut run = run.clone();
            run["work_item_id"] = item["id"].clone();
            run["session_id"] = item["session_id"].clone();
            found.push(run);
        }
    }
    // An ID starts with its time.
    found.sort_by(|a, b| text(b, "run_id").cmp(text(a, "run_id")));
    if let Some(id) = wanted {
        let run = found.iter().find(|run| text(run, "run_id") == id);
        let run = run.ok_or_else(|| (2, format!("there is no run {id}")))?;
        println!("{}", serde_json::to_string_pretty(run).unwrap_or_default());
        return Ok(());
    }
    if matches!(action, Runs::List { json: true, .. }) {
        println!("{}", json!(found));
        return Ok(());
    }
    for run in &found {
        println!(
            "{}  {:<9}  {}  {}  {}",
            text(run, "run_id"),
            outcome(run),
            text(run, "admitted_at"),
            text(run, "work_item_id"),
            line(text(&run["definition"], "title"))
        );
    }
    Ok(())
}

/// Where a pull request is, in one line.
pub(crate) fn pull(one: &Value) -> String {
    let mut told = format!(
        "pull request {} is {}",
        text(one, "name"),
        text(one, "state")
    );
    if one["landing"] == true {
        told.push_str(", and waits for its turn to be merged");
    }
    if let Some(checks) = one["checks"].as_str().filter(|_| one["state"] != "merged") {
        told.push_str(&format!("; its checks {checks}"));
    }
    let clashes: Vec<_> = (one["clashes"].as_array().into_iter().flatten())
        .filter_map(|file| file.as_str())
        .map(line)
        .collect();
    if !clashes.is_empty() {
        told.push_str(&format!(
            "; clashes with {} in {}",
            text(one, "base"),
            clashes.join(", ")
        ));
    }
    if let Some(why) = one["not_compared"].as_str() {
        told.push_str(&format!(
            "; not compared with {}: {}",
            text(one, "base"),
            line(why)
        ));
    }
    if one["follows"] == true {
        told.push_str(&format!(
            "; the agent goes on with it by itself, {} rounds so far",
            one["rounds"]
        ));
    }
    if let Some(why) = one["kept_folder"].as_str() {
        told.push_str(&format!("; its folder is still there: {}", line(why)));
    }
    format!("{told}  {}", line(text(one, "url")))
}

async fn board(home: &Path, only: Option<&str>) -> Result<Vec<Value>, (u8, String)> {
    all(home, "work_item.board", json!({ "work_item_id": only })).await
}

async fn list(home: &Path, params: Value) -> Result<Vec<Value>, (u8, String)> {
    all(home, "gate.list", params).await
}

async fn all(home: &Path, method: &str, params: Value) -> Result<Vec<Value>, (u8, String)> {
    match call(home, method, params, None).await.map_err(fail)? {
        Value::Array(items) => Ok(items),
        _ => Err((1, "the daemon sent something else than a list".into())),
    }
}

fn outcome(run: &Value) -> &str {
    let steps = run["steps"].as_array();
    match (
        run["outcome"].as_str(),
        steps.and_then(|steps| steps.last()),
    ) {
        (Some(outcome), _) => outcome,
        (None, Some(step)) if step["phase"] == "sleeping" => "resting",
        (None, Some(step)) if step["phase"] == "held" => "waiting",
        _ => "running",
    }
}

fn text<'a>(from: &'a Value, key: &str) -> &'a str {
    from[key].as_str().unwrap_or_default()
}
