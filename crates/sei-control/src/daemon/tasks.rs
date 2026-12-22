//! Tasks and Goals as a client creates and reads them, and how a run of one is accepted.
use super::*;
use sei_store::TaskStore;
use sei_types::{
    id::WorkItemId,
    schema::WorkItemKind,
    store::{RunRequest, WorkItemDraft, WorkItemView},
};

fn invalid(message: &str) -> SeiError {
    error(ErrorCode::InvalidParams, message)
}

fn item(params: &Value, name: &str) -> Result<Option<WorkItemId>, SeiError> {
    let id = params[name].as_str().map(str::parse).transpose();
    id.map_err(|_| invalid(&format!("{name} must be a full Task or Goal ID")))
}

pub(super) async fn create(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("work_item.create needs an idempotency key"))?;
    let kind = match params["kind"].as_str() {
        None | Some("task") => WorkItemKind::Task,
        Some("goal") => WorkItemKind::Goal,
        Some(_) => return Err(invalid("kind is task or goal")),
    };
    let project = project_id(params)?;
    let (_, redactor) = approved_env(shared, project, &json!({})).await?;
    // Stored as a prompt is: without the secrets known here.
    let text = |name: &str| {
        let text = params[name].as_str().map(|t| clean_prompt(t, &redactor));
        text.filter(|t| !t.is_empty())
    };
    let title = text("title").ok_or_else(|| invalid("a title is required"))?;
    let root = shared.store.project(project).await?.root_path;
    // Every run freezes the check again, against the files as they are then.
    let gate = crate::verify::Gate::requested(params, &root, &redactor).await?;
    let draft = WorkItemDraft {
        idempotency_key: key,
        kind,
        project_id: project,
        parent_id: item(params, "parent_id")?,
        goal_id: item(params, "goal_id")?,
        title,
        objective: text("objective"),
        done_when: text("done_when"),
        verify: gate.as_ref().map(crate::verify::Gate::request),
    };
    let id = (shared.store.create_work_item(&StoreCaller::Host, &draft)).await?;
    Ok(json!({ "work_item_id": id }))
}

pub(super) async fn board(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let only = item(params, "work_item_id")?;
    Ok(json!(shared.store.work_items(only).await?))
}

/// Accept one run of a Task, in the Session that every run of it uses.
pub(super) async fn accept_run(
    shared: &Shared,
    params: &Value,
    key: Option<String>,
) -> Result<(Value, Option<Launch>), SeiError> {
    let key = key.ok_or_else(|| invalid("work_item.run_again needs an idempotency key"))?;
    let task_id = item(params, "work_item_id")?.ok_or_else(|| invalid("a Task ID is required"))?;
    let found = shared.store.work_items(Some(task_id)).await?;
    let task: WorkItemView = (found.into_iter().next()).ok_or_else(|| invalid("no such Task"))?;
    let project = task.project_id.ok_or_else(|| invalid("no such Task"))?;
    let wanted = (params["workspace_id"].as_str())
        .map(|_| workspace_id(params))
        .transpose()?;
    let (ready, choice) = match task.session_id {
        Some(session) => {
            let summary = resolve(&shared.store, &session.to_string()).await?;
            if wanted.is_some() && wanted != summary.workspace_id {
                return Err(invalid("a Task stays in the workspace of its first run"));
            }
            let choice = asked(params, &summary)?;
            let ready = continuation(shared, summary, choice.clone(), params).await?;
            (ready, choice)
        }
        None => {
            let choice = Choice {
                provider: params["harness"].as_str().unwrap_or("codex").to_owned(),
                model: model(params)?,
            };
            let (requested, redactor) = approved_env(shared, project, params).await?;
            let (program, instructions) =
                prepare(shared, project, &choice.provider, params).await?;
            let workspace = match wanted.or(task.workspace_id) {
                Some(id) => shared.store.workspace(id).await?,
                None => own_checkout(shared, project, &task.title, &key).await?,
            };
            if workspace.project_id != project {
                return Err(invalid(
                    "that workspace is of another project than the Task",
                ));
            }
            let place = Place {
                project,
                checkout: workspace.checkout_id,
                cwd: workspace.root_path,
                requested,
                choice: choice.clone(),
                program,
                instructions,
            };
            let workspace = workspace.workspace_id;
            let ready = Ready {
                place,
                redactor,
                workspace,
            };
            (ready, Some(choice))
        }
    };
    let Ready {
        place,
        redactor,
        workspace,
    } = ready;
    let hold = shared.checkpoints.hold(place.checkout)?;
    let check = task.verify.unwrap_or_default();
    let check = json!({ "verify": check["command"], "repair_attempts": check["repair_attempts"] });
    let gate = crate::verify::Gate::requested(&check, &place.cwd, &redactor).await?;
    let fresh_context = match &params["fresh_context"] {
        Value::Null => None,
        why => Some(
            (why.as_str().map(|why| clean_prompt(why, &redactor)))
                .filter(|why| !why.is_empty())
                .ok_or_else(|| invalid("say why the model starts over"))?,
        ),
    };
    let reviewed = params["reviewed"] == true;
    let request = RunRequest {
        idempotency_key: key,
        request: json!({ "harness": params["harness"], "model": params["model"],
            "workspace_id": params["workspace_id"], "pass_env": place.requested,
            "fresh_context": fresh_context, "reviewed": reviewed }),
        task_id,
        revision: task.revision,
        workspace_id: Some(workspace),
        choice,
        fresh_context,
        reviewed,
    };
    let started = shared.store.run_task(&StoreCaller::Host, &request).await?;
    let session = started.session;
    let result = json!({ "run": { "run_id": started.run_id }, "work_item_id": task_id,
        "session": session, "workspace_id": workspace, "harness": place.choice.provider });
    let launch = session.fresh.then_some(Launch {
        session,
        prompt: started.prompt,
        hold,
        gate,
        place,
        joined: None,
    });
    Ok((result, launch))
}
