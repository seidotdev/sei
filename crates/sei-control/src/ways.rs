//! Work that only looks into something: who may do it and what they are told, and how one that has
//! no files of its own reads the project's code.
use crate::interaction::invalid;
use sei_store::{BotStore, sqlite::StorePool};
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{ProjectId, WorkItemId},
    store::{How, Named, Way},
};
use sei_worker::stream::Redactor;
use serde_json::{Value, json};
use std::{io, path::Path, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, BufReader};

/// Most text of one answer, and most of a line.
const MOST: usize = 32 * 1024;
const LINE: usize = 1000;
/// Most of a file that is looked through for the lines that were asked for.
const FILE: u64 = 16 * 1024 * 1024;
const TIME: Duration = Duration::from_secs(30);

/// How a Task is to be carried out, as somebody asks for it.
pub async fn asked(store: &StorePool, params: &Value, project: ProjectId) -> Result<How, SeiError> {
    let text = |name: &str| {
        let text = params[name].as_str().map(str::trim);
        text.filter(|text| !text.is_empty()).map(str::to_owned)
    };
    let ids = |name: &str| {
        let all = params[name].as_array().into_iter().flatten();
        let all: Option<Vec<WorkItemId>> = all.map(|id| id.as_str()?.parse().ok()).collect();
        all.ok_or_else(|| invalid(format!("{name} lists full Task IDs")))
    };
    let way = match text("way") {
        None => None,
        Some(way) => Some(
            serde_json::from_value(json!(way)).map_err(|_| invalid("way is `reads` or `tries`"))?,
        ),
    };
    let (worker, rules) = match text("with") {
        None => (None, None),
        Some(name) if name.starts_with('@') => {
            let bot = store.bots(Some(&name)).await?.pop();
            let bot = bot.filter(|bot| bot.projects.contains(&project));
            let bot = bot.ok_or_else(|| invalid(format!("{name} is no Bot of this project")))?;
            let (Some(choice), Some(rules)) = (bot.choice, bot.specialty) else {
                return Err(invalid(format!(
                    "{name} needs a specialty and a harness before it can be named"
                )));
            };
            let bot = Some(format!("@{}", bot.slug));
            let rules = format!("Work as the owner describes it here:\n\n{rules}");
            (Some(Named { choice, bot }), Some(rules))
        }
        Some(name) => {
            let choice = crate::daemon::harness(&name)?;
            (Some(Named { choice, bot: None }), None)
        }
    };
    if let (Some(Way::Reads), Some(named)) = (way, &worker) {
        reader(&named.choice.provider)?;
    }
    Ok(How {
        way,
        worker,
        rules,
        apart: text("apart"),
        needs: ids("needs")?,
        refers: ids("refers")?,
        repositories: match &params["repositories"] {
            Value::Null => Vec::new(),
            names => serde_json::from_value(names.clone())
                .map_err(|_| invalid("repositories lists their names"))?,
        },
    })
}

/// Refuse a harness whose own tools cannot be turned off.
pub fn reader(harness: &str) -> Result<(), SeiError> {
    match harness {
        "codex" | "claude" => Ok(()),
        _ => Err(invalid(
            "work that only reads runs on codex or claude, which can go without tools of their own",
        )),
    }
}

/// Have somebody else look into something for the Task of this turn.
pub async fn delegate(
    store: &sei_store::sqlite::StorePool,
    turn: sei_types::id::PhysicalSessionId,
    clean: &Arc<Redactor>,
    asked: &Value,
) -> Result<Value, SeiError> {
    use sei_store::TaskStore;
    let text = |name: &str| clean.all(asked[name].as_str().unwrap_or_default()).text;
    let hours = match &asked["hours"] {
        Value::Null => Some(24),
        hours => hours.as_u64().and_then(|n| u32::try_from(n).ok()),
    };
    let new = sei_types::store::Delegation {
        title: text("title"),
        objective: text("objective"),
        done_when: Some(text("done_when")).filter(|text| !text.trim().is_empty()),
        tries: asked["runs"] == true,
        hours: hours
            .filter(|n| (1..=168).contains(n))
            .ok_or_else(|| invalid("hours is a whole number from 1 to 168"))?,
    };
    // The same twice in one turn is one thing.
    let key = sei_types::sanitize::canonical_content_sha256(asked)
        .map_err(|_| invalid("the arguments cannot be read"))?;
    let done = store.delegate(turn, &key, &new).await?;
    let note = match done.approved {
        true => "It starts once your turn has ended.",
        false => "The user was asked, and it starts once they agree and your turn has ended.",
    };
    Ok(
        json!({ "task": done.work_item_id, "approved": done.approved, "note": format!("{note} \
        End your turn now. You go on with the result, or with why there is none.") }),
    )
}

/// Refuse to give it anything of the user's.
pub fn alone(params: &Value) -> Result<(), SeiError> {
    match params["pass_env"].as_array().is_none_or(Vec::is_empty) {
        true => Ok(()),
        false => Err(SeiError {
            code: ErrorCode::ScopeForbidden,
            ..invalid("work that only looks into something gets no variables of yours")
        }),
    }
}

/// What it is told before anything else.
pub fn told(commit: &str, own: Option<String>) -> String {
    let own = own.map(|own| format!("\n\n{own}")).unwrap_or_default();
    format!(
        "You only look into something and say what you found. You have no shell, no network and no \
         files, and change nothing. Read the project's code with `{}`: it shows commit {commit}, and \
         nothing that is not in it yet. If the project has an `AGENTS.md`, read that first. In your \
         answer name the files and lines that it rests on, and what you could not find out.{own}",
        sei_worker::harness::CODE,
    )
}

/// Part of the code in `commit`.
pub async fn code(
    root: &Path,
    commit: &str,
    clean: &Arc<Redactor>,
    asked: &Value,
) -> Result<Value, SeiError> {
    let text = |name: &str| match &asked[name] {
        Value::Null => Ok(""),
        text => text
            .as_str()
            .ok_or_else(|| invalid(format!("{name} is text"))),
    };
    let path = text("path")?.trim_matches('/');
    let path = path.strip_prefix("./").unwrap_or(path);
    let path = if path == "." { "" } else { path };
    let from = asked["from"].as_u64().unwrap_or(1).max(1);
    let read = async {
        let find = text("find")?;
        if !find.is_empty() {
            let mut args = vec![
                "grep",
                "-n",
                "-I",
                "-E",
                "--no-color",
                "--no-recurse-submodules",
            ];
            args.extend(["-e", find, commit, "--"]);
            let at = format!(":(literal){path}");
            args.extend((!path.is_empty()).then_some(at.as_str()));
            // It names the commit in front of each.
            let front = format!("{commit}:");
            let (lines, more) = lines(root, &args, 1, &[0, 1], &front).await?;
            return Ok(json!({ "commit": commit, "found": lines, "more": more }));
        }
        let object = format!("{commit}:{path}");
        let kind = lines(root, &["cat-file", "-t", &object], 1, &[0, 128], "").await?;
        match kind.0.trim() {
            "tree" => {
                let args = ["ls-tree", "--format=%(objecttype) %(path)", &object];
                let (lines, more) = lines(root, &args, from, &[0], "").await?;
                let lines = lines.replace("tree ", "folder ").replace("blob ", "file ");
                Ok(json!({ "commit": commit, "folder": path, "has": lines, "more": more }))
            }
            "blob" => {
                let args = ["cat-file", "blob", &object];
                let (lines, more) = lines(root, &args, from, &[0], "").await?;
                Ok(
                    json!({ "commit": commit, "path": path, "from": from, "text": lines,
                    "more": more }),
                )
            }
            _ => Err(invalid("there is no such file or folder in this commit")),
        }
    };
    let mut read = tokio::time::timeout(TIME, read)
        .await
        .map_err(|_| invalid("that took too long; look for something narrower"))??;
    for part in ["found", "has", "text"] {
        if let Some(text) = read[part].as_str() {
            read[part] = json!(clean.all(text).text);
        }
    }
    Ok(read)
}

/// What Git says, from this line on, each line without `front`, and whether there is more.
async fn lines(
    root: &Path,
    args: &[&str],
    from: u64,
    codes: &[i32],
    front: &str,
) -> Result<(String, bool), SeiError> {
    let failed = |e: io::Error| invalid(format!("the code could not be read: {e}"));
    let mut git = sei_worker::process::git(root).map_err(failed)?;
    // Only what is here already counts, and nothing that the repository sets up runs.
    git.env("GIT_NO_LAZY_FETCH", "1")
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = tokio::process::Command::from(git)
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let mut out = BufReader::new(child.stdout.take().expect("it is piped").take(FILE));
    let mut all = Vec::new();
    out.read_to_end(&mut all).await.map_err(failed)?;
    let cut = all.len() as u64 == FILE;
    if cut {
        let _ = child.start_kill();
    }
    let done = child.wait_with_output().await.map_err(failed)?;
    if !cut && !done.status.code().is_some_and(|code| codes.contains(&code)) {
        let why = String::from_utf8_lossy(&done.stderr);
        return Err(invalid(format!(
            "the code could not be read: {}",
            why.trim()
        )));
    }
    if all.contains(&0) {
        return Err(invalid("that file is not text"));
    }
    let all = String::from_utf8_lossy(&all);
    let mut text = String::new();
    let mut rest = all.lines().skip((from - 1) as usize);
    while let Some(line) = rest.next() {
        let line = line.strip_prefix(front).unwrap_or(line);
        let end = line.floor_char_boundary(LINE);
        text.push_str(&line[..end]);
        if end < line.len() {
            text.push_str(" [the rest of this line is left out]");
        }
        text.push('\n');
        if text.len() > MOST {
            return Ok((text, rest.next().is_some() || cut));
        }
    }
    Ok((text, cut))
}
