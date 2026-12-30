//! `sei bot memory`: what a Bot keeps between conversations.
use crate::{by_a_person, call, fail, new_key};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand)]
pub enum Memory {
    /// What it is for and what it noted, as Markdown.
    Show {
        bot: String,
        /// As it was at this version.
        #[arg(long = "at", value_name = "N")]
        version: Option<i64>,
        #[arg(long)]
        json: bool,
    },
    /// Note something for it. It cannot change or remove what you wrote.
    Add {
        bot: String,
        note: String,
        /// Tell the Bot only while it may work in this project.
        #[arg(long)]
        project: Option<String>,
    },
    /// Say it differently. The number is in `show`.
    Correct { bot: String, id: i64, note: String },
    /// Take one note out. It stays in the history, and the Bot cannot note it again for 14 days.
    Forget { bot: String, id: i64 },
    /// Every note there was: from which version to which, what it came of and why it went.
    History {
        bot: String,
        #[arg(long)]
        json: bool,
    },
    /// Go back to how it was at a version. What came later stays in the history.
    Restore { bot: String, version: i64 },
    /// Have the Bot's model say which notes are double, over, or only for one topic. It changes no
    /// words, never touches yours, and takes out a quarter at most.
    Tidy { bot: String },
    /// Take over a Markdown file, one note for each paragraph or item. The file is not changed.
    Import {
        bot: String,
        file: PathBuf,
        #[arg(long)]
        project: Option<String>,
    },
}

type Done = Result<(), (u8, String)>;

fn text<'a>(from: &'a Value, key: &str) -> &'a str {
    from[key].as_str().unwrap_or_default()
}

/// Several lines stay so, without anything that a terminal would act on.
fn plain(text: &str) -> String {
    text.replace(|c: char| c.is_control() && c != '\n', " ")
}

fn rows(from: &Value) -> impl Iterator<Item = &Value> {
    from["notes"].as_array().into_iter().flatten()
}

fn show(memory: &Value) {
    println!(
        "<!-- version {}, {} of {} tokens used -->",
        memory["version"], memory["tokens"], memory["room"]
    );
    if let Some(specialty) = memory["specialty"].as_str() {
        println!("\n# Specialty\n\n{}", plain(specialty));
    }
    let mut topics: Vec<&str> = rows(memory).map(|note| text(note, "topic")).collect();
    topics.sort_unstable();
    topics.dedup();
    for topic in topics {
        match topic {
            "" => println!("\n# Notes\n"),
            topic => println!("\n# Notes on {topic}, looked up when needed\n"),
        }
        for note in rows(memory).filter(|note| text(note, "topic") == topic) {
            let only = match note["project_id"].as_str() {
                Some(project) => format!(", only for {project}"),
                None => String::new(),
            };
            println!(
                "- {} <!-- {}, by {}{only} -->",
                plain(text(note, "text")).replace('\n', "\n  "),
                note["id"],
                text(note, "author"),
            );
        }
    }
}

/// What there is to know about a project.
pub fn context(all: &Value, history: bool) {
    if let Some(said) = all["instructions"].as_str() {
        println!("# To everybody who works in it\n\n{}\n", plain(said));
    }
    println!("# Notes\n");
    let list = |name: &str| all[name].as_array().into_iter().flatten();
    let earlier = list("earlier").filter(|_| history);
    for note in list("notes").chain(earlier) {
        let gone = match note["ended_why"].as_str() {
            Some(why) => format!("  (no more: {why})"),
            None => String::new(),
        };
        println!(
            "n{}  {}  by {}  {}{gone}",
            note["id"],
            text(note, "made_at"),
            text(note, "author"),
            crate::line(text(note, "text")),
        );
        if let Some(result) = note["source"]["result"].as_str() {
            println!("    from {}", crate::line(result));
        }
    }
    for one in list("given_to") {
        println!(
            "    {}  {}",
            text(one, "task"),
            match text(one, "state") {
                "waiting" => "is told what is new before it goes on",
                "told" => "has all of it, and works",
                _ => "has all of it, and answered",
            }
        );
    }
    println!("\n# What was found out and delivered\n");
    for one in list("results") {
        println!(
            "{}  {}  {}  {}",
            text(one, "result"),
            text(one, "kind"),
            text(one, "state"),
            crate::line(text(one, "title"))
        );
    }
}

async fn change(home: &Path, bot: &str, params: Value) -> Done {
    by_a_person().map_err(fail)?;
    let mut params = params;
    params["bot"] = crate::bot::find(home, bot).await?["id"].take();
    let done = call(home, "bot.change_memory", params, Some(new_key())).await;
    let done = done.map_err(fail)?;
    println!(
        "version {}, {} of {} tokens used",
        done["version"], done["tokens"], done["room"]
    );
    Ok(())
}

pub async fn specialty(home: &Path, bot: &str, specialty: String) -> Done {
    change(
        home,
        bot,
        json!({ "change": "specialty", "text": specialty }),
    )
    .await
}

pub async fn run(home: &Path, action: Memory) -> Done {
    let get = async |bot: &str, params: Value| {
        let mut params = params;
        params["bot"] = crate::bot::find(home, bot).await?["id"].take();
        (call(home, "bot.memory", params, None).await).map_err(fail)
    };
    match action {
        Memory::Show { bot, version, json } => {
            let memory = get(&bot, json!({ "version": version })).await?;
            match json {
                true => println!("{memory}"),
                false => show(&memory),
            }
            Ok(())
        }
        Memory::History { bot, json } => {
            let history = get(&bot, json!({ "history": true })).await?;
            if json {
                println!("{history}");
                return Ok(());
            }
            for note in rows(&history) {
                let until = match note["until_version"].as_i64() {
                    Some(until) => format!("{until} ({})", text(note, "ended_why")),
                    None => "now".into(),
                };
                let source = match &note["source"] {
                    Value::Object(of) if of.is_empty() => String::new(),
                    of => format!("  from {}", plain(&of.to_string())),
                };
                println!(
                    "{}  {} to {until}  by {}  {}{source}",
                    note["id"],
                    note["from_version"],
                    text(note, "author"),
                    crate::line(text(note, "text")),
                );
            }
            Ok(())
        }
        Memory::Add { bot, note, project } => {
            let params = json!({ "change": "add", "text": note, "project_id": project });
            change(home, &bot, params).await
        }
        Memory::Correct { bot, id, note } => {
            let params = json!({ "change": "correct", "note": id, "text": note });
            change(home, &bot, params).await
        }
        Memory::Forget { bot, id } => {
            change(home, &bot, json!({ "change": "forget", "note": id })).await
        }
        Memory::Restore { bot, version } => {
            let params = json!({ "change": "restore", "version": version });
            change(home, &bot, params).await
        }
        Memory::Import { bot, file, project } => {
            let failed = |e: std::io::Error| (1, format!("{}: {e}", file.display()));
            let text = std::fs::read_to_string(&file).map_err(failed)?;
            let file = std::path::absolute(&file).map_err(failed)?;
            let params =
                json!({ "change": "import", "text": text, "file": file, "project_id": project });
            change(home, &bot, params).await
        }
        Memory::Tidy { bot } => {
            by_a_person().map_err(fail)?;
            let bot = crate::bot::find(home, &bot).await?["id"].take();
            let done = call(home, "bot.tidy_memory", json!({ "bot": bot }), None).await;
            let done = done.map_err(fail)?;
            println!(
                "version {}: {} taken out, {} moved to a topic, {} new",
                done["version"], done["out"], done["moved"], done["added"]
            );
            for why in done["refused"].as_array().into_iter().flatten() {
                eprintln!(
                    "not done: {}",
                    crate::line(why.as_str().unwrap_or_default())
                );
            }
            Ok(())
        }
    }
}
