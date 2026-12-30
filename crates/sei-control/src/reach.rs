//! One more repository for work that is under way.
use crate::{interaction::invalid, workspace::Workspaces};
use sei_store::{ProjectStore, ReachStore, sqlite::StorePool};
use sei_types::{
    error::SeiError,
    id::{HostId, PhysicalSessionId},
    sanitize::canonical_content_sha256,
    schema::ProjectKind,
    store::{ADD_REPOSITORY, Asked, Repository, StoreCaller, WorkspaceView},
};
use sei_worker::{checkout, stream::Redactor};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// The copies of repositories that a workspace has outside of `cwd`.
pub fn beyond(view: &WorkspaceView, cwd: &Path) -> Vec<PathBuf> {
    let all = view.repos.as_ref().and_then(Value::as_array);
    let all = all.into_iter().flatten();
    all.filter_map(|one| one["worktreePath"].as_str())
        .map(PathBuf::from)
        .filter(|path| !path.starts_with(cwd))
        .collect()
}

/// The Git repository at `path`, by the name of its folder.
pub fn repository(path: &Path, host: HostId) -> Result<Repository, SeiError> {
    if !path.is_absolute() {
        return Err(invalid("name a repository by its full path"));
    }
    let found = crate::project::identify(path, host)
        .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    match found.kind {
        ProjectKind::Git => Ok(Repository {
            name: found.title,
            path: found.root_path,
        }),
        _ => Err(invalid(format!(
            "{} is not the top folder of a Git repository",
            path.display()
        ))),
    }
}

/// Give the work of this turn a copy of one more repository, or have the user asked for it.
pub async fn add(
    store: &StorePool,
    workspaces: &Workspaces,
    host: HostId,
    turn: PhysicalSessionId,
    clean: &Arc<Redactor>,
    asked: &Value,
) -> Result<Value, SeiError> {
    let now = store.reach(turn).await?;
    let project = store.project(now.project_id).await?;
    let name = asked["repository"].as_str().unwrap_or_default().trim();
    let known = |said: &str| {
        let mut all = now.known.iter();
        all.find(|one| one.name == said || one.path == said)
            .cloned()
    };
    let found = match known(name) {
        Some(found) => found,
        None if !Path::new(name).is_absolute() => {
            let names: Vec<_> = now.known.iter().map(|one| one.name.as_str()).collect();
            return Err(invalid(format!(
                "the project has no repository {name}; it has {}. Name another by its full path, and the \
                 user is asked",
                names.join(", ")
            )));
        }
        None => {
            let path = PathBuf::from(name);
            let found = tokio::task::spawn_blocking(move || repository(&path, host)).await;
            let found = found.map_err(|e| invalid(e.to_string()))??;
            match known(&found.path) {
                Some(found) => found,
                None => {
                    let why = clean.all(asked["why"].as_str().unwrap_or_default()).text;
                    if let Some(note) = outside(store, turn, &now.known, &found, &why).await? {
                        return Ok(note);
                    }
                    let mut to = store.project_settings(now.project_id).await?;
                    to.repositories.push(found.clone());
                    let done = store.set_project_settings(&StoreCaller::Host, now.project_id, &to);
                    done.await?;
                    found
                }
            }
        }
    };
    let there = match &now.workspace.repos {
        Some(Value::Array(all)) => all.clone(),
        _ => vec![json!({
            "name": now.known[0].name, "repoPath": project.root_path,
            "worktreePath": now.workspace.root_path, "branch": now.workspace.branch,
        })],
    };
    if let Some(one) = there.iter().find(|one| one["name"] == found.name) {
        return Ok(json!({ "repository": found.name, "at": one["worktreePath"],
            "note": "You have it already." }));
    }
    let source = workspaces.source(&project, &found);
    let made = workspaces.beside(&now.workspace, source).await?;
    let at = PathBuf::from(&made.worktree_path);
    let base = tokio::task::spawn_blocking(move || checkout::git(&at, &["rev-parse", "HEAD"]));
    let base = base.await.map_err(|e| invalid(e.to_string()))?;
    let mut new = json!(made);
    new["base"] = json!(base.map_err(|e| invalid(e.to_string()))?.trim());
    store.add_copy(turn, there[0].clone(), new).await?;
    Ok(json!({ "repository": made.name, "at": made.worktree_path,
        "note": "You can write there from your next turn on. End your turn now: you go on by yourself \
            with both." }))
}

/// What to say as long as the user has not agreed to a repository that the project does not have.
async fn outside(
    store: &StorePool,
    turn: PhysicalSessionId,
    known: &[Repository],
    new: &Repository,
    why: &str,
) -> Result<Option<Value>, SeiError> {
    let named = |one: &&Repository| one.name.eq_ignore_ascii_case(&new.name);
    if let Some(one) = known.iter().find(named) {
        return Err(invalid(format!(
            "the project has another repository {} at {}, and two of one name cannot be told apart",
            one.name, one.path
        )));
    }
    let params = json!({ "path": new.path });
    let sha256 = canonical_content_sha256(&json!([ADD_REPOSITORY, params]))
        .map_err(|_| invalid("the path cannot be read"))?;
    if store.repository_agreed(turn, &sha256).await? {
        return Ok(None);
    }
    if why.trim().is_empty() {
        return Err(invalid(
            "say in `why` what you need it for; the user reads that",
        ));
    }
    let asked = Asked {
        what: format!("Add the repository {} to the project: {why}", new.path),
        tool: ADD_REPOSITORY.into(),
        params,
        sha256,
    };
    store.ask_repository(turn, asked).await?;
    Ok(Some(
        json!({ "asked": true, "note": "The project does not have it, so the user is asked once \
        your turn has ended. End your turn now. You go on by yourself once they agree." }),
    ))
}
