//! Work that plugins carry on from one event to the next: ask for each step that is due, see
//! whether it can be done, and have the store do it.
use super::{plugins::*, *};
use sei_plugin::workflow::Next;
use sei_store::{FlowStore, PluginStore};
use sei_types::{
    id::FlowId,
    store::{DueFlow, Rule, Stepped},
};
use std::collections::HashSet;

/// How many steps are asked for at once.
const AT_ONCE: u32 = 8;

fn invalid(why: &str) -> SeiError {
    error(ErrorCode::InvalidParams, why)
}

/// Those whose step is under way.
#[derive(Default)]
pub(super) struct Flows(Mutex<HashSet<FlowId>>);

/// Start each step that is due.
pub(super) async fn look(shared: &Arc<Shared>) -> Result<(), SeiError> {
    for due in shared.store.due_flows(AT_ONCE).await? {
        if !shared.flows.0.lock().unwrap().insert(due.id) {
            continue;
        }
        shared.update(|life| life.turns += 1);
        let own = shared.clone();
        shared.turns.lock().unwrap().spawn(async move {
            let done = step(&own, &due).await;
            own.flows.0.lock().unwrap().remove(&due.id);
            match done {
                Ok(true) => own.alarm.notify_one(),
                // It is due still, and what kept it from that says so when it is over.
                Ok(false) => {}
                Err(e) => eprintln!("sei: a step of {} was not kept: {}", due.id, e.message),
            }
            own.update(|life| life.turns -= 1);
        });
    }
    Ok(())
}

async fn step(shared: &Arc<Shared>, due: &DueFlow) -> Result<bool, SeiError> {
    let there = shared.store.plugins(Some(due.project)).await?;
    let Some(plugin) = there.into_iter().find(|plugin| plugin.id == due.plugin) else {
        return Ok(false);
    };
    let came = match plugins::step(shared, due).await {
        // Neither is the plugin's fault.
        Err(_) if shared.life.lock().unwrap().phase != Phase::Serving => return Ok(false),
        Err(_) if stopped(shared).await? => return Ok(false),
        Err(why) => Stepped::Failed(why),
        Ok(output) => match Next::read(&output) {
            Err(e) => Stepped::Failed(e.to_string()),
            Ok(next) => match can(shared, due, &next).await {
                Err(e) => Stepped::Refused(e.message),
                Ok(()) => Stepped::Next(plugin.generation, Box::new(next)),
            },
        },
    };
    shared.store.step_flow(due.id, due.revision, &came).await
}

async fn stopped(shared: &Shared) -> Result<bool, SeiError> {
    use sei_store::StopStore;
    let stops = shared.store.stops().await?;
    Ok(stops
        .iter()
        .any(|stop| stop.scope == sei_types::store::StopScope::Space))
}

/// Whether the harness that it wants can take this. Nothing has changed until that is known.
async fn can(shared: &Shared, due: &DueFlow, next: &Next) -> Result<(), SeiError> {
    let wanted = (next.task.as_ref().and_then(|task| task.harness.as_deref()))
        .or_else(|| next.again.as_ref()?.harness.as_deref());
    let Some(harness) = wanted else {
        return Ok(());
    };
    if matches!(harness, "pi" | "opencode") || harness.starts_with(harnesses::PLUGIN) {
        // It runs in a sandbox, where these start only with a model that the user allowed.
        return Err(invalid(&format!(
            "{harness} has to be told its model in a sandbox, and a plugin cannot choose one"
        )));
    }
    let nothing = json!({});
    match (&next.again, due.session) {
        (Some(_), Some(session)) => {
            let summary = resolve(&shared.store, &session.to_string()).await?;
            let choice = Choice {
                provider: harness.to_owned(),
                model: None,
            };
            continuation(shared, summary, Some(choice), &nothing).await?;
        }
        _ => {
            prepare(shared, due.project, harness, true, &nothing).await?;
        }
    }
    Ok(())
}

pub(super) async fn add(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let list = |name: &str| serde_json::from_value(params[name].clone());
    let version = params["version"].as_u64().unwrap_or(1).try_into();
    let channel = params["channel_id"].as_str().and_then(|id| id.parse().ok());
    let says = serde_json::from_value(params["matches"].clone());
    let rule = Rule {
        plugin: plugin_of(params)?,
        workflow: params["workflow"].as_str().unwrap_or_default().to_owned(),
        version: version.map_err(|_| invalid("version is a number"))?,
        channel: channel.ok_or_else(|| invalid("a full channel ID is required"))?,
        kinds: list("events").map_err(|_| invalid("events lists kinds of events"))?,
        says: says.map_err(|_| invalid("matches has a text for each path"))?,
        starts: params["starts"] == true,
    };
    Ok(json!(shared.store.add_rule(&rule).await?))
}

pub(super) async fn end(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let rule = params["rule_id"].as_str().and_then(|id| id.parse().ok());
    let rule = rule.ok_or_else(|| invalid("a full rule ID is required"))?;
    shared.store.end_rule(rule).await?;
    Ok(json!({}))
}

pub(super) async fn list(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let project = project_of(params)?;
    let rules = shared.store.rules(project).await?;
    let flows = shared.store.flows(project, 200).await?;
    Ok(json!({ "rules": rules, "flows": flows }))
}
