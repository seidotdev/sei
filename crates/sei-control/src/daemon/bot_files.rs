//! The Markdown files that say how a Bot works: how its owner sees and changes them, and what the
//! Bot is told of them.
use super::*;
use crate::interaction::invalid;
use sei_store::{
    FileStore,
    sqlite::{GONE, Looked},
};
use sei_types::{
    files::{self, FileChange, Files},
    policy::AGENT,
};

/// How often the folder is looked at.
// shortcut: reads all of it each time, which is little; watch it once people have many files there.
const LOOKS: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Last {
    found: Option<String>,
    odd: Vec<files::LeftOut>,
    failed: String,
}

/// Take over what the owner saved in the folder, if there is one, and put there what changed here.
pub(super) async fn look(shared: &Shared) {
    let mut last = shared.folder.lock().await;
    let Ok((_, redactor)) = approved_env(shared, None, &Value::Null).await else {
        return;
    };
    let (store, mut found) = (shared.store.clone(), last.found.take());
    let looked = tokio::task::spawn_blocking(move || {
        let clean = |text: &str| redactor.all(text).text;
        let looked = store.look_at_folder(&mut found, &clean, GONE);
        looked.map(|looked| (looked.unwrap_or_default(), found))
    });
    let looked = match looked.await {
        Ok(looked) => looked.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let failed = match looked {
        Ok((Looked { odd, aside, .. }, found)) => {
            (last.found, last.odd) = (found, odd);
            if let Some(aside) = aside {
                crate::log!(
                    "sei: the folder of Bot files was not of this state of the Space; it is {} now",
                    aside.display()
                );
            }
            String::new()
        }
        Err(why) => why,
    };
    if !failed.is_empty() && failed != last.failed {
        crate::log!("sei: the folder of Bot files was not looked at: {failed}");
    }
    last.failed = failed;
}

pub(super) async fn watch(shared: Arc<Shared>) {
    loop {
        look(&shared).await;
        tokio::time::sleep(LOOKS).await;
    }
}

/// The folder and what is wrong with it.
async fn folder(view: &View) -> Result<Value, SeiError> {
    let store = view.store.clone();
    let found = tokio::task::spawn_blocking(move || store.folder()).await;
    let mut found = found.map_err(internal)??;
    let last = view.shared.folder.lock().await;
    found.odd = last.odd.clone();
    let mut found = json!(found);
    if !last.failed.is_empty() {
        found["failed"] = json!(last.failed);
    }
    Ok(found)
}

/// The Bot, unless it is about shared files.
pub(super) async fn whose(shared: &Shared, params: &Value) -> Result<Option<AgentId>, SeiError> {
    match params["bot"].as_str() {
        Some(bot) => Ok(Some(bots::one(shared, bot).await?.id)),
        None if params["bot"].is_null() => Ok(None),
        None => Err(invalid("name the Bot, or none for shared files")),
    }
}

pub(super) fn path(params: &Value) -> Result<&str, SeiError> {
    (params["path"].as_str()).ok_or_else(|| invalid("name the file"))
}

fn version(params: &Value, name: &str) -> Result<Option<i64>, SeiError> {
    match &params[name] {
        Value::Null => Ok(None),
        n => (n.as_i64().map(Some)).ok_or_else(|| invalid(format!("{name} is a whole number"))),
    }
}

pub(super) async fn get(view: &View, params: &Value) -> Result<Value, SeiError> {
    knows(
        params,
        &["bot", "path", "version", "history", "folder", "saved"],
    )?;
    look(&view.shared).await;
    if params["folder"] == true {
        return folder(view).await;
    }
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
    if params["saved"] == true {
        let (store, path) = (view.store.clone(), path(params)?.to_owned());
        let saved = tokio::task::spawn_blocking(move || store.saved_in_folder(bot, &path));
        let saved = saved.await.map_err(internal)??;
        let (_, redactor) = approved_env(view, None, &Value::Null).await?;
        return Ok(json!({ "text": saved.map(|text| redactor.all(&text).text) }));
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
    if params["change"] == "folder" {
        let store = shared.store.clone();
        let made = tokio::task::spawn_blocking(move || store.make_folder()).await;
        let made = made.map_err(internal)??;
        shared.folder.lock().await.found = None;
        look(shared).await;
        return Ok(json!({ "path": made }));
    }
    look(shared).await;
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
    look(shared).await;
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
