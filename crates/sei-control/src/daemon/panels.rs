//! What plugins have to show, in every client. The plugin says it anew each time a panel is
//! opened, and again before a button does anything.
use super::plugins::{Asked, CALL, VETO, ask, plugin_of};
use super::*;
use sei_plugin::{
    Effect, Manifest,
    panel::{Controls, Panel, Part, part},
};
use sei_store::{PanelStore, PluginStore};
use sei_types::{
    id::ButtonId,
    sanitize::canonical_content_sha256,
    store::{PanelButton, Plugin},
};

fn refused(why: &str) -> SeiError {
    error(ErrorCode::Conflict, why)
}

const OLD: &str = "this button is too old, or not yours; open the panel again";

/// The panels that there are, for a client to choose from.
pub(super) async fn list(view: &View) -> Result<Value, SeiError> {
    let mut all = Vec::new();
    for plugin in view.store.plugins(None).await? {
        let panels = plugin.content.manifest["panels"].as_object();
        for (name, panel) in panels.into_iter().flatten() {
            all.push(
                json!({ "plugin_id": plugin.id, "project_id": plugin.project,
                "package": plugin.content.package, "panel": name, "about": panel["about"] }),
            );
        }
    }
    Ok(json!({ "panels": all }))
}

struct Opened {
    manifest: Manifest,
    panel: Panel,
    controls: Controls,
    revision: String,
}

async fn found(view: &View, id: sei_types::id::PluginId) -> Result<Plugin, SeiError> {
    let all = view.store.plugins(None).await?.into_iter();
    (all.into_iter().find(|plugin| plugin.id == id))
        .ok_or_else(|| error(ErrorCode::InvalidParams, "there is no such plugin"))
}

fn asked(plugin: &Plugin, may: Effect, capability: &str, version: u32, input: Value) -> Asked {
    Asked {
        project: plugin.project,
        session: None,
        may,
        chain: Vec::new(),
        parent: None,
        capability: capability.to_owned(),
        version,
        input,
        limit: CALL,
        only: Some(plugin.id),
        digest: None,
    }
}

/// Have the plugin say what is in its panel now.
async fn opened(view: &View, plugin: &Plugin, name: &str) -> Result<Opened, SeiError> {
    let manifest: Manifest = serde_json::from_value(plugin.content.manifest.clone())
        .map_err(|e| refused(&e.to_string()))?;
    let version = manifest.panels.get(name).map(|panel| panel.version);
    let version =
        version.ok_or_else(|| error(ErrorCode::InvalidParams, "the plugin has no such panel"))?;
    let asked = Asked {
        limit: VETO,
        ..asked(plugin, Effect::Read, name, version, json!({}))
    };
    let said = ask(&view.shared, asked).await.map_err(|e| refused(&e))?;
    let (panel, controls) =
        Panel::read(&said, &manifest).map_err(|e| refused(&format!("{name}: {e}")))?;
    let revision = match &panel.revision {
        Some(revision) => revision.clone(),
        None => canonical_content_sha256(&said).map_err(|e| refused(&e.to_string()))?,
    };
    Ok(Opened {
        manifest,
        panel,
        controls,
        revision,
    })
}

pub(super) async fn open(view: &View, params: &Value) -> Result<Value, SeiError> {
    let plugin = found(view, plugin_of(params)?).await?;
    let name = params["panel"].as_str().unwrap_or_default();
    let mut there = opened(view, &plugin, name).await?;
    let shown = PanelButton {
        plugin: plugin.id,
        generation: plugin.generation,
        panel: name.to_owned(),
        revision: there.revision.clone(),
        button: Value::Null,
        device: device(view),
    };
    let buttons: Vec<_> = there.controls.buttons.iter().map(|b| json!(b)).collect();
    let ids = view.store.show_buttons(&shown, &buttons).await?;
    number(&mut there.panel.body, &there.manifest, &mut ids.into_iter());
    Ok(
        json!({ "plugin_id": plugin.id, "package": plugin.content.package, "panel": name,
        "about": there.manifest.panels[name].about, "summary": there.panel.summary,
        "revision": there.revision, "body": there.panel.body }),
    )
}

fn device(view: &View) -> Option<DeviceId> {
    match view.caller {
        Caller::Device(id) => Some(id),
        Caller::Local(_) => None,
    }
}

/// Write its number into each button, in the order in which they were found.
fn number(body: &mut [Value], of: &Manifest, ids: &mut impl Iterator<Item = ButtonId>) {
    for one in body {
        match part(one) {
            Ok(Some(Part::Group { .. })) => {
                if let Some(body) = one["body"].as_array_mut() {
                    number(body, of, ids);
                }
            }
            Ok(Some(Part::Button(button))) => {
                one["button_id"] = json!(ids.next());
                let does = of.provides.get(&button.does);
                one["changes"] = json!(does.is_some_and(|does| does.effect == Effect::Write));
            }
            // Whatever it calls itself, nothing can be done with it.
            _ => {}
        }
    }
}

/// Do what a button says, once, if it still is what the user saw.
pub(super) async fn press(view: &View, params: &Value) -> Result<Value, SeiError> {
    let id: Option<ButtonId> = params["button_id"].as_str().and_then(|id| id.parse().ok());
    let id = id.ok_or_else(|| error(ErrorCode::InvalidParams, "name the button by its ID"))?;
    let shown = view.store.button(id).await?;
    if shown.device != device(view) {
        return Err(refused(OLD));
    }
    let plugin = found(view, shown.plugin).await?;
    let now = opened(view, &plugin, &shown.panel).await?;
    let button = (now.controls.buttons.iter()).find(|button| json!(button) == shown.button);
    let button = button.filter(|_| now.revision == shown.revision);
    let button = button.ok_or_else(|| {
        refused("what this button is about has changed; open the panel again and look")
    })?;
    let none = Default::default();
    let given = params["fields"].as_object().unwrap_or(&none);
    let input = now.controls.input(button, given);
    let input = input.map_err(|e| error(ErrorCode::InvalidParams, &e.to_string()))?;
    let version = now.manifest.provides[&button.does].version;
    let asked = Asked {
        // Exactly what was asked just now.
        digest: Some(plugin.content.digest.clone()),
        ..asked(&plugin, Effect::Write, &button.does, version, input)
    };
    view.store.press_button(id, device(view)).await?;
    // Apart, because it goes on when the one who pressed it has no connection any more.
    let shared = view.shared.clone();
    let done = tokio::spawn(async move { ask(&shared, asked).await }).await;
    let output = done.map_err(|e| error(ErrorCode::Internal, &e.to_string()))?;
    Ok(json!({ "output": output.map_err(|e| refused(&e))? }))
}
