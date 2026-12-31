//! What Sei does by itself about the pull requests of Sessions: try whether they still go together
//! with where they are to go, start a Session again, and clear up after those that were merged.
use super::{Shared, bots, race, tasks};
use sei_store::{PullStore, TaskStore};
use sei_types::{
    error::{ErrorCode, SeiError},
    store::{PullDue, StoreCaller, WorkItemChange},
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc};

pub(super) async fn look(shared: &Arc<Shared>) -> Result<(), SeiError> {
    let due = shared.store.pulls_due().await?;
    let (compare, start): (Vec<_>, Vec<_>) =
        (due.into_iter()).partition(|due| matches!(due, PullDue::Compare { .. }));
    if !compare.is_empty()
        && let Ok(alone) = shared.comparing.clone().try_lock_owned()
    {
        // It takes as long as the network does, and nothing else waits for that.
        let own = shared.clone();
        tokio::spawn(async move {
            for due in compare {
                if let Err(e) = tried(&own, due).await {
                    crate::log!("sei: a pull request was not compared: {}", e.message);
                }
            }
            drop(alone);
            own.alarm.notify_one();
        });
    }
    for due in start {
        let PullDue::Start {
            id,
            task_id,
            key,
            pass_env,
        } = due
        else {
            continue;
        };
        let Some(task) = shared.store.work_items(Some(task_id)).await?.pop() else {
            continue;
        };
        let asked = json!({ "background": true, "pull": id, "pass_env": pass_env });
        match tasks::accept(shared, &asked, Some(key), task, None, None, false).await {
            Ok((_, launch)) => bots::go(shared, launch),
            // The next daemon does it.
            Err(e) if e.code == ErrorCode::DaemonShuttingDown => {}
            Err(e) => shared.store.pull_stuck(&id, &e.message).await?,
        }
    }
    over(shared).await
}

async fn tried(shared: &Arc<Shared>, due: PullDue) -> Result<(), SeiError> {
    let PullDue::Compare {
        id,
        repo,
        path,
        branch,
        head,
        base,
        moves,
    } = due
    else {
        return Ok(());
    };
    // One for each repository: they have nothing in common.
    let name: String = (repo.chars())
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let dir = shared.path.join("pulls").join(format!("{name}.git"));
    let found = race::disk(move || {
        sei_worker::delivery::clashes(&dir, &PathBuf::from(path), &branch, &base)
    });
    match found.await {
        Ok((now, onto, files)) if now == head => {
            (shared
                .store
                .pull_compared(&id, &head, moves, &onto, Ok(files)))
            .await
        }
        Ok(_) => {
            let why = "the branch has another commit than the service told of";
            (shared
                .store
                .pull_compared(&id, &head, moves, "", Err(why.into())))
            .await
        }
        Err(e) => {
            (shared
                .store
                .pull_compared(&id, &head, moves, "", Err(e.message)))
            .await
        }
    }
}

/// Whoever merged one accepted the work. What was only there for it goes.
async fn over(shared: &Arc<Shared>) -> Result<(), SeiError> {
    for over in shared.store.pulls_over().await? {
        if over.open {
            let change = WorkItemChange::Complete;
            let key = format!("merged/{}", over.id);
            let done = (shared.store)
                .change_work_item(&StoreCaller::Host, &key, over.task_id, &change)
                .await;
            // Such as one whose check did not pass. A person decides that, with its card.
            let Ok(stuck) = done else { continue };
            tasks::changed(shared, over.task_id, &change, false, stuck).await?;
        }
        let Some(workspace) = over.workspace_id else {
            shared.store.pull_tidied(&over.id, None).await?;
            continue;
        };
        let why = "its pull request was merged";
        match super::remove_workspace(shared, workspace, why, false).await {
            Ok(_) => shared.store.pull_tidied(&over.id, None).await?,
            // Somebody is still at work there. It is looked at again after them.
            Err(e) if e.code == ErrorCode::Conflict => {}
            Err(e)
                if e.details
                    .as_ref()
                    .is_some_and(|of| of["running_agents"] != 0) => {}
            Err(e) => shared.store.pull_tidied(&over.id, Some(&e.message)).await?,
        }
    }
    Ok(())
}
