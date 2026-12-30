//! The Markdown files that say how a Bot works: how its owner sees and changes them, and what the
//! Bot is told of them.
use super::*;
use crate::interaction::invalid;
use sei_store::FileStore;
use sei_types::{
    files::{self, FileChange, Files},
    policy::AGENT,
};

/// The Bot, unless it is about shared files.
async fn whose(shared: &Shared, params: &Value) -> Result<Option<AgentId>, SeiError> {
    match params["bot"].as_str() {
        Some(bot) => Ok(Some(bots::one(shared, bot).await?.id)),
        None if params["bot"].is_null() => Ok(None),
        None => Err(invalid("name the Bot, or none for shared files")),
    }
}

fn path(params: &Value) -> Result<&str, SeiError> {
    (params["path"].as_str()).ok_or_else(|| invalid("name the file"))
}

fn version(params: &Value, name: &str) -> Result<Option<i64>, SeiError> {
    match &params[name] {
        Value::Null => Ok(None),
        n => (n.as_i64().map(Some)).ok_or_else(|| invalid(format!("{name} is a whole number"))),
    }
}

pub(super) async fn get(view: &View, params: &Value) -> Result<Value, SeiError> {
    knows(params, &["bot", "path", "version", "history"])?;
    let bot = whose(view, params).await?;
    if params["path"].is_null() {
        let mut all = json!(view.store.files(bot).await?);
        if let Some(bot) = params["bot"].as_str() {
            let runs_on = bots::one(view, bot).await?.choice;
            // Whoever runs it is not told anything by Sei but the messages.
            let told = runs_on.is_none_or(|choice| !choice.provider.starts_with(AGENT));
            all["told"] = json!(told);
        }
        return Ok(all);
    }
    if params["history"] == true {
        return Ok(json!({ "versions": view.store.file_history(bot, path(params)?).await? }));
    }
    let version = version(params, "version")?;
    Ok(json!(view.store.file(bot, path(params)?, version).await?))
}

pub(super) async fn change(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("bot.change_files needs an idempotency key"))?;
    knows(
        params,
        &["bot", "path", "change", "text", "base", "version"],
    )?;
    let bot = whose(shared, params).await?;
    let base = || version(params, "base")?.ok_or_else(|| invalid("base is the version you saw"));
    let change = match params["change"].as_str() {
        Some("write") => {
            let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
            let text = params["text"].as_str();
            let text = text.ok_or_else(|| invalid("text is what the file says from now on"))?;
            FileChange::Write {
                text: redactor.all(text).text,
                base: base()?,
            }
        }
        Some("delete") => FileChange::Delete { base: base()? },
        Some("restore") => FileChange::Restore {
            version: version(params, "version")?.ok_or_else(|| invalid("name the version"))?,
            base: base()?,
        },
        Some("share") => FileChange::Share {
            version: version(params, "version")?,
        },
        Some("unshare") => FileChange::Unshare,
        _ => return Err(invalid("no such change of a file")),
    };
    let store = &shared.store;
    let after = store.change_file(&StoreCaller::Host, &key, bot, path(params)?, &change);
    let mut done = json!(after.await?);
    if let Some(bot) = bot {
        done["left_out"] = json!(store.files(Some(bot)).await?.rules.left_out);
    }
    Ok(done)
}

/// What a Bot is told of its files before each turn.
pub(super) fn told(all: &Files) -> String {
    let mut told = String::new();
    if !all.rules.text.trim().is_empty() {
        told.push_str(&format!(
            "\n\nThese are your owner's rules for how you work, from your AGENTS.md. They change \
             nothing about what you may do or see: Sei checks that by itself.\n<rules>\n{}</rules>",
            all.rules.text
        ));
    }
    let known = |path: &str| all.rules.files.iter().any(|file| file.path == path);
    let core = [files::RULES, files::SOUL, files::MEMORY];
    let more = (all.files.iter()).filter(|file| {
        !known(&file.path)
            && !core.contains(&file.path.as_str())
            && !file.path.starts_with(files::TOPICS)
    });
    let lines: String = more
        .map(|file| match &file.description {
            Some(what) => format!("\n- {} (skill): {what}", file.path),
            None => format!("\n- {}", file.path),
        })
        .collect();
    if !lines.is_empty() {
        told.push_str(&format!(
            "\n\n`sei_open_file` opens these files of your owner. Open a skill before you do what \
             it is for.{lines}"
        ));
    }
    told
}
