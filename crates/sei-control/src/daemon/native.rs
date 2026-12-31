//! A vendor CLI's own session files: a Session written as one, and one taken over as a Session.
//! Both are copies. Sei never changes a file or database the vendor already has.
use super::*;
use crate::interaction::invalid;
use sei_store::NativeStore;
use sei_types::{
    store::{Conversation, SessionImport},
    transcript::{Content, Dialogue, Event},
};
use sei_worker::native::{self, Format, Target};
use std::path::PathBuf;

fn conflict(message: impl AsRef<str>) -> SeiError {
    error(ErrorCode::Conflict, message.as_ref())
}

fn format(params: &Value, key: &str) -> Result<Format, SeiError> {
    (params[key].as_str().and_then(Format::named))
        .ok_or_else(|| invalid(format!("{key} must be claude, codex or pi")))
}

fn absolute(params: &Value, key: &str) -> Result<Option<PathBuf>, SeiError> {
    match params[key].as_str().map(PathBuf::from) {
        Some(path) if !path.is_absolute() => Err(invalid(format!("{key} must be absolute"))),
        path => Ok(path),
    }
}

/// The endpoint Codex would use now, as its own settings name it.
// shortcut: reads the user's file only; ask Codex once a project or an administrator sets it.
fn codex_provider(env: impl Fn(&str) -> Option<String>) -> String {
    let home = (env("CODEX_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from))
    .or_else(|| Some(PathBuf::from(env("HOME")?).join(".codex")));
    let config = home.and_then(|home| std::fs::read_to_string(home.join("config.toml")).ok());
    let config: toml::Table = config.and_then(|c| c.parse().ok()).unwrap_or_default();
    let profile = (config.get("profile").and_then(|name| name.as_str()))
        .and_then(|name| config.get("profiles")?.get(name)?.get("model_provider"));
    (profile.or_else(|| config.get("model_provider")))
        .and_then(|name| name.as_str())
        .unwrap_or("openai")
        .to_owned()
}

pub(super) async fn export(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let to = format(params, "to")?;
    let out = absolute(params, "out")?;
    let session = resolve(&shared.store, params["target"].as_str().unwrap_or_default()).await?;
    let workspace = (session.workspace_id).ok_or_else(|| {
        conflict(
            "the Session's workspace is gone, and with it the directory the file would belong to",
        )
    })?;
    let root = shared.store.workspace(workspace).await?.root_path;
    let cwd = tokio::fs::canonicalize(&root)
        .await
        .map_err(|e| conflict(format!("{root}: {e}")))?;
    // These formats are the vendors' own and change without notice.
    let told = program_name(to.name()).and_then(|name| shared.ambient.get(name));
    let (_, version) = shared.providers.checked(to.name(), told).await?;
    if !to.tested().contains(&version.as_str()) {
        return Err(error(
            ErrorCode::ProviderPreflightFailed,
            &format!(
                "{} {version} is installed, and Sei writes its session files only for versions they were tested with: {}",
                to.name(),
                to.tested().join(", ")
            ),
        ));
    }
    let Conversation { events, mut loss } = shared
        .store
        .conversation(session.session_id.agent())
        .await?;
    let env = shared.ambient.clone();
    let dry_run = params["dry_run"] == true;
    let id = session.session_id;
    let write = move || {
        let env = |name: &str| env.get(name).cloned().or_else(|| std::env::var(name).ok());
        let events = native::portable(events, to, &mut loss);
        let events = native::pair(events, &mut loss, "tool_side_missing");
        if events.is_empty() {
            return Err(conflict(
                "the Session holds nothing that another CLI could go on from",
            ));
        }
        let (uuid, now) = (uuid::Uuid::new_v4(), jiff::Timestamp::now());
        let target = Target {
            format: to,
            version: &version,
            id: uuid,
            cwd: cwd
                .to_str()
                .ok_or_else(|| conflict("the workspace path is not UTF-8"))?,
            provider: &codex_provider(env),
            now,
        };
        let bytes = native::write(&target, &events, &session.title).map_err(conflict)?;
        let resume = out.is_none().then(|| to.resume(&uuid));
        let path = match out {
            Some(path) => path,
            None => to.location(env, &cwd, &uuid, now).map_err(conflict)?,
        };
        if !dry_run {
            native::install(&path, &bytes).map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => conflict(format!(
                    "{} is already there and was left alone",
                    path.display()
                )),
                _ => conflict(format!("{}: {e}", path.display())),
            })?;
        }
        Ok(
            json!({ "session_id": id, "to": to.name(), "version": version, "native_id": uuid,
            "path": path, "written": !dry_run, "cwd": cwd, "resume": resume, "events": events.len(),
            "bytes": bytes.len(), "loss": loss }),
        )
    };
    tokio::task::spawn_blocking(write).await.map_err(internal)?
}

fn first_words(events: &[Event]) -> Option<String> {
    let said = |event: &Event| match &event.data {
        Content::Message(Dialogue::User(m)) => Some(m.text.trim().chars().take(60).collect()),
        _ => None,
    };
    events.iter().find_map(said)
}

/// Take over a session file as a new Session at rest. What it asked for, approved or left
/// running elsewhere has no effect here.
pub(super) async fn import(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("agent.import_native needs an idempotency key"))?;
    let from = format(params, "from")?;
    let path = absolute(params, "path")?.ok_or_else(|| invalid("path is required"))?;
    let bot = match params["bot"].as_str() {
        Some(bot) => Some(
            bot.parse()
                .map_err(|_| invalid("bot must be a full Bot ID"))?,
        ),
        None => None,
    };
    if params["workspace_id"].is_null() == params["project_id"].is_null() {
        return Err(invalid("name either a project or a workspace"));
    }
    let request = json!({ "from": from.name(), "path": path, "bot": bot,
        "workspace_id": params["workspace_id"], "project_id": params["project_id"] });
    if let Some(done) = (shared.store.imported(&StoreCaller::Host, &key, &request)).await? {
        return Ok(json!(done));
    }
    let existing = match params["workspace_id"].is_null() {
        true => None,
        false => Some(shared.store.workspace(workspace_id(params)?).await?),
    };
    let project = match &existing {
        Some(workspace) => workspace.project_id,
        None => project_id(params)?,
    };
    let (_, redactor) = approved_env(shared, project, params).await?;
    let file = path.clone();
    let read = tokio::task::spawn_blocking(move || native::read(from, &file, &redactor))
        .await
        .map_err(internal)?
        .map_err(|why| invalid(format!("{}: {why}", path.display())))?;
    let title = (read.title.filter(|t| !t.trim().is_empty()))
        .or_else(|| first_words(&read.events))
        .unwrap_or_else(|| format!("Imported from {}", from.name()));
    let workspace = match existing {
        Some(workspace) => workspace,
        None => own_checkout(shared, project, &[], (false, None), &title, &key).await?,
    };
    let new = SessionImport {
        idempotency_key: key,
        request,
        workspace_id: workspace.workspace_id,
        bot,
        title,
        choice: Choice {
            provider: from.name().to_owned(),
            model: None,
            effort: None,
        },
        source: json!({ "harness": from.name(), "session": read.session, "loss": read.loss }),
        native_id: read.session,
        events: read.events,
    };
    Ok(json!(
        shared.store.import_session(&StoreCaller::Host, new).await?
    ))
}
