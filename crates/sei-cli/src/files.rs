//! `sei bot files`: the Markdown files that say how Bots work.
use crate::{by_a_person, call, fail, line, new_key};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand)]
pub enum Files {
    /// The files of a Bot, or with `shared` those that no Bot owns. Says also what of them goes
    /// before each of its turns, and what could not.
    List {
        bot: String,
        #[arg(long)]
        json: bool,
    },
    /// What a file says, such as `reviewer/AGENTS.md` or `shared/style.md`.
    Show {
        #[arg(value_name = "BOT/FILE")]
        file: String,
        /// As it was in this version.
        #[arg(long = "at", value_name = "N")]
        version: Option<i64>,
    },
    /// Have a file say what a Markdown file on this computer says now. That one is not changed, and
    /// Sei does not read it again.
    Write {
        #[arg(value_name = "BOT/FILE")]
        file: String,
        from: PathBuf,
        /// Only if this is still the newest version. 0 is: only if there is none yet.
        #[arg(long, value_name = "N")]
        base: Option<i64>,
    },
    /// Every version there was.
    History {
        #[arg(value_name = "BOT/FILE")]
        file: String,
    },
    /// Go back to a version, also of a deleted file. This makes a new version.
    Restore {
        #[arg(value_name = "BOT/FILE")]
        file: String,
        version: i64,
    },
    /// Take a file away. `restore` brings it back.
    Delete {
        #[arg(value_name = "BOT/FILE")]
        file: String,
    },
    /// Make a folder in which you edit all these files with any editor. What you save there counts
    /// by itself. Without a change, say where it is and what of it Sei did not take over.
    Folder {
        #[arg(long)]
        json: bool,
    },
    /// Show what is different: in the folder from what Sei has, or with `--at` now from a version.
    Diff {
        #[arg(value_name = "BOT/FILE")]
        file: String,
        #[arg(long = "at", value_name = "N")]
        version: Option<i64>,
    },
    /// Permanently empty every version of a file. Without an option it only shows what would go,
    /// and what it cannot reach.
    Erase {
        #[arg(value_name = "BOT/FILE")]
        file: String,
        #[command(flatten)]
        step: crate::purge::Step,
    },
    /// Let a Bot read a shared file: always the newest version, or with `--only` just one. A skill
    /// is always shared in one version.
    Share {
        #[arg(value_name = "shared/FILE")]
        file: String,
        bot: String,
        #[arg(long, value_name = "N")]
        only: Option<i64>,
    },
    /// Do not let a Bot read a shared file any more.
    Unshare {
        #[arg(value_name = "shared/FILE")]
        file: String,
        bot: String,
    },
}

type Done = Result<(), (u8, String)>;

fn text(of: &Value, key: &str) -> String {
    line(of[key].as_str().unwrap_or_default())
}

fn all(of: &Value) -> impl Iterator<Item = &Value> {
    of.as_array().into_iter().flatten()
}

/// The Bot and the file in it. A shared file keeps the whole name and has no Bot.
async fn named(home: &Path, file: &str) -> Result<Value, (u8, String)> {
    match file.split_once('/') {
        Some(("shared", _)) => Ok(json!({ "path": file })),
        Some((bot, path)) if !path.is_empty() => {
            Ok(json!({ "bot": crate::bot::find(home, bot).await?["id"], "path": path }))
        }
        _ => Err((
            2,
            "name the Bot and the file, such as reviewer/AGENTS.md".into(),
        )),
    }
}

async fn get(home: &Path, params: Value) -> Result<Value, (u8, String)> {
    (call(home, "bot.files", params, None).await).map_err(fail)
}

fn left_out(of: &Value) {
    for one in all(of) {
        println!("not told: {}: {}", text(one, "path"), text(one, "why"));
    }
}

/// Change it as it is now, unless a version was named.
async fn change(home: &Path, file: &str, what: Value, base: Option<i64>) -> Done {
    by_a_person().map_err(fail)?;
    let mut params = named(home, file).await?;
    let base = match base {
        Some(base) => json!(base),
        None => get(home, params.clone()).await?["version"].take(),
    };
    params["base"] = base;
    send(home, params, what).await
}

async fn send(home: &Path, mut params: Value, what: Value) -> Done {
    for (name, value) in what.as_object().into_iter().flatten() {
        params[name] = value.clone();
    }
    let done = call(home, "bot.change_files", params, Some(new_key())).await;
    let done = done.map_err(fail)?;
    println!("{} version {}", text(&done, "path"), done["version"]);
    left_out(&done["left_out"]);
    Ok(())
}

async fn shares(home: &Path, file: &str, bot: &str, what: Value) -> Done {
    by_a_person().map_err(fail)?;
    let bot = crate::bot::find(home, bot).await?["id"].take();
    send(home, json!({ "path": file, "bot": bot }), what).await
}

pub async fn run(home: &Path, action: Files) -> Done {
    match action {
        Files::List { bot, json } => {
            let params = match bot.as_str() {
                "shared" => json!({}),
                bot => json!({ "bot": crate::bot::find(home, bot).await?["id"] }),
            };
            let found = get(home, params).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            let told: Vec<String> = (all(&found["rules"]["files"]))
                .map(|file| text(file, "path"))
                .collect();
            for file in all(&found["files"]) {
                let path = text(file, "path");
                let mut notes = Vec::new();
                if told.contains(&path) {
                    notes.push("told before each turn".to_owned());
                }
                if file["fixed"] == true {
                    notes.push("only this version".into());
                }
                if let Some(newer) = file["newer"].as_i64() {
                    notes.push(format!("there is version {newer}"));
                }
                let read_by: Vec<_> = all(&file["read_by"]).filter_map(Value::as_str).collect();
                if !read_by.is_empty() {
                    notes.push(format!("read by {}", line(&read_by.join(", "))));
                }
                let notes = match notes.is_empty() {
                    true => String::new(),
                    false => format!("  ({})", notes.join("; ")),
                };
                let (version, bytes) = (&file["version"], &file["bytes"]);
                println!("{path}  version {version}, {bytes} bytes{notes}");
            }
            left_out(&found["rules"]["left_out"]);
            if found["told"] == false {
                println!("this Bot runs on an agent elsewhere, which is told none of this");
            }
            Ok(())
        }
        Files::Show { file, version } => {
            let mut params = named(home, &file).await?;
            params["version"] = json!(version);
            let found = get(home, params).await?;
            let Some(said) = found["text"].as_str() else {
                let why = match found["version"].as_i64() {
                    Some(0) => "there is no such file".to_owned(),
                    _ => format!("{} was deleted; `history` has its versions", line(&file)),
                };
                return Err((1, why));
            };
            print!(
                "{}",
                said.replace(|c: char| c.is_control() && !"\n\t".contains(c), " ")
            );
            if !said.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        Files::Write { file, from, base } => {
            let failed = |e: std::io::Error| (1, format!("{}: {e}", from.display()));
            let said = std::fs::read_to_string(&from).map_err(failed)?;
            change(
                home,
                &file,
                json!({ "change": "write", "text": said }),
                base,
            )
            .await
        }
        Files::History { file } => {
            let mut params = named(home, &file).await?;
            params["history"] = json!(true);
            for one in all(&get(home, params).await?["versions"]) {
                let size = match one["text"].as_str() {
                    Some(said) => format!("{} bytes", said.len()),
                    None => "deleted".into(),
                };
                let from = match &one["source"] {
                    Value::Object(of) if of.is_empty() => String::new(),
                    of => format!("  {}", line(&of.to_string())),
                };
                println!("{}  {}  {size}{from}", one["version"], text(one, "made_at"));
            }
            Ok(())
        }
        Files::Restore { file, version } => {
            change(
                home,
                &file,
                json!({ "change": "restore", "version": version }),
                None,
            )
            .await
        }
        Files::Folder { json } => {
            let mut found = get(home, json!({ "folder": true })).await?;
            if found["path"].is_null() {
                by_a_person().map_err(fail)?;
                let made = json!({ "change": "folder" });
                (call(home, "bot.change_files", made, Some(new_key())).await).map_err(fail)?;
                found = get(home, json!({ "folder": true })).await?;
            }
            if json {
                println!("{found}");
                return Ok(());
            }
            println!("{}", text(&found, "path"));
            eprintln!(
                "What you save there counts from the next turn of the Bot on. Sei cannot tell who \
                 saved a file: any program of your account can, also an agent that runs without a \
                 sandbox. To stop, delete the whole folder; the files stay in Sei."
            );
            if found["waits"] != 0 {
                println!("{} files wait for you: see `sei feed list`", found["waits"]);
            }
            for one in all(&found["odd"]) {
                println!("not read: {}: {}", text(one, "path"), text(one, "why"));
            }
            for one in all(&found["aside"]).filter_map(Value::as_str) {
                println!("not of this state of the Space, so not read: {}", line(one));
            }
            if found["failed"].is_string() {
                println!("it could not be read: {}", text(&found, "failed"));
            }
            Ok(())
        }
        Files::Diff { file, version } => {
            let params = named(home, &file).await?;
            let mut other = params.clone();
            match version {
                Some(version) => other["version"] = json!(version),
                None => other["saved"] = json!(true),
            }
            let now = get(home, params).await?;
            let other = get(home, other).await?;
            let [now, other] = [&now, &other].map(|of| of["text"].as_str());
            if version.is_none() && other.is_none() {
                return Err((1, format!("{} is not in the folder", line(&file))));
            }
            let [now, other] = [now, other].map(Option::unwrap_or_default);
            match version {
                Some(_) => crate::feed::differs(other, now),
                None => crate::feed::differs(now, other),
            }
            Ok(())
        }
        Files::Erase { file, step } => {
            let params = named(home, &file).await?;
            crate::purge::run(home, "bot.erase_file", params, &file, step).await
        }
        Files::Delete { file } => change(home, &file, json!({ "change": "delete" }), None).await,
        Files::Share { file, bot, only } => {
            let what = json!({ "change": "share", "version": only });
            shares(home, &file, &bot, what).await
        }
        Files::Unshare { file, bot } => {
            shares(home, &file, &bot, json!({ "change": "unshare" })).await
        }
    }
}
