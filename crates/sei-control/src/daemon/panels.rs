//! What plugins have to show, in every client. The plugin says it anew each time a panel is
//! opened, and again before a button does anything. An agent that runs somewhere else can make
//! panels, too: they are checked, kept, and never do anything by themselves.
use super::plugins::{Asked, CALL, VETO, ask, plugin_of};
use super::{drafts, interaction, protocols::Using, *};
use crate::{
    interaction::{Act, Draws, Interaction, Shown},
    ui::{Drawn, Interface, NOTHING, Scene, Up},
};
use sei_plugin::{
    Effect, Manifest,
    panel::{Controls, Panel, Part, part},
};
use sei_store::{PanelStore, PluginStore};
use sei_types::{
    id::{ButtonId, CheckpointId, PanelId},
    policy::IN_PANEL,
    sanitize::canonical_content_sha256,
    store::{DraftSeen, Maker, PanelButton, PanelContent, PanelView, Plugin},
};

fn refused(why: &str) -> SeiError {
    error(ErrorCode::Conflict, why)
}

const OLD: &str = "this button is too old, or not yours; open the panel again";
const CHANGED: &str = "the panel has changed since you saw it; open it again and look";
/// How many panels of one agent can be open.
const OPEN: usize = 64;
const A2UI: &str = "a2ui";
/// The most that is shown of a patch, in bytes. All of it is in the checkpoints.
const PATCH: usize = 256 * 1024;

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
    now: PanelContent,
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
    let mark = match &panel.revision {
        Some(revision) => revision.clone(),
        None => canonical_content_sha256(&said).map_err(|e| refused(&e.to_string()))?,
    };
    let now = PanelContent {
        maker: Maker::Plugin {
            id: plugin.id,
            generation: plugin.generation,
        },
        name: name.to_owned(),
        mark,
        content: said,
        summary: panel.summary.clone(),
        wants_model: false,
    };
    Ok(Opened {
        manifest,
        panel,
        controls,
        now,
    })
}

/// Buttons in a panel for this device.
async fn buttons(
    view: &View,
    panel: &PanelView,
    controls: &Controls,
) -> Result<Vec<ButtonId>, SeiError> {
    let shown = PanelButton {
        panel: panel.id,
        revision: panel.revision,
        button: Value::Null,
        device: device(view),
    };
    let buttons: Vec<_> = controls.buttons.iter().map(|b| json!(b)).collect();
    view.store.show_buttons(&shown, &buttons).await
}

pub(super) async fn open(view: &View, params: &Value) -> Result<Value, SeiError> {
    let plugin = found(view, plugin_of(params)?).await?;
    let name = params["panel"].as_str().unwrap_or_default();
    let mut there = opened(view, &plugin, name).await?;
    let panel = view.store.show_panel(&there.now).await?;
    let ids = buttons(view, &panel, &there.controls).await?;
    number(&mut there.panel.body, &there.manifest, &mut ids.into_iter());
    Ok(
        json!({ "panel_id": panel.id, "plugin_id": plugin.id, "package": plugin.content.package,
        "panel": name, "about": there.manifest.panels[name].about,
        "summary": there.panel.summary, "revision": panel.revision, "body": there.panel.body }),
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
    let panel = view.store.panel(shown.panel).await?;
    let Some(panel) = panel.filter(|panel| panel.revision == shown.revision) else {
        // This refuses, and knows whether it was this button that was pressed.
        view.store.press_button(id, device(view), None).await?;
        return Err(refused(CHANGED));
    };
    let Maker::Plugin { id: maker, .. } = panel.is.maker else {
        return Err(refused(OLD));
    };
    let plugin = found(view, maker).await?;
    let now = opened(view, &plugin, &panel.is.name).await?;
    let button = (now.controls.buttons.iter()).find(|button| json!(button) == shown.button);
    let button = button.filter(|_| now.now.mark == panel.is.mark);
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
    let draft = drafts::seen(&params["draft"])?;
    view.store.press_button(id, device(view), draft).await?;
    // Apart, because it goes on when the one who pressed it has no connection any more.
    let shared = view.shared.clone();
    let done = tokio::spawn(async move { ask(&shared, asked).await }).await;
    let output = done.map_err(|e| error(ErrorCode::Internal, &e.to_string()))?;
    Ok(json!({ "output": output.map_err(|e| refused(&e))? }))
}

/// What describes a panel for this client, and the catalogs that the client can draw: the way that
/// the panel began with, or one that both sides and the protocol between them have.
fn describes(
    shared: &Shared,
    through: &dyn Interaction,
    can: Option<&Draws>,
    settled: Option<&str>,
) -> Option<(String, Using<dyn Interface>, Vec<String>)> {
    let can = can?;
    let settled = match settled.map(|settled| settled.split_once('@')) {
        Some(Some((name, version))) if name == can.interface => Some(version),
        None => None,
        _ => return None,
    };
    let fits = |version: &str, one: &dyn Interface| {
        let catalogs = match through.carries(can.interface, version) {
            true => one.understood(&can.capabilities).unwrap_or_default(),
            false => Vec::new(),
        };
        (!catalogs.is_empty()).then_some(catalogs)
    };
    let (version, using, catalogs) = shared.protocols.drawing(can.interface, settled, fits)?;
    Some((format!("{}@{version}", can.interface), using, catalogs))
}

/// A panel, drawn for this client, or only what can be said of it.
pub(super) async fn draw(
    shared: &Arc<Shared>,
    caller: Caller,
    params: &Value,
    through: &dyn Interaction,
    can: Option<&Draws>,
) -> Result<Shown, SeiError> {
    let given = |key: &str| params[key].as_str();
    if let Some(gate) = given("gate_id") {
        return approval(shared, caller, gate, through, can).await;
    }
    if given("from").is_some() {
        return diff(shared, caller, params, through, can).await;
    }
    let (plugin, name) = match given("panel_id") {
        None => (
            params["plugin_id"].clone(),
            given("panel").map(str::to_owned),
        ),
        Some(id) => {
            let panel = there(shared, caller, id).await?;
            if panel.closed {
                return Ok(told(&panel, source(&panel)));
            }
            match panel.is.maker {
                Maker::Plugin { id, .. } => (json!(id), Some(panel.is.name)),
                Maker::Agent(_) => return made(shared, caller, &panel, through, can).await,
            }
        }
    };
    let mut asked = json!({ "plugin_id": plugin });
    let view = view(shared, caller, "plugin.panel", &mut asked).await?;
    let plugin = found(&view, plugin_of(&asked)?).await?;
    let now = opened(&view, &plugin, &name.unwrap_or_default()).await?;
    let panel = view.store.show_panel(&now.now).await?;
    let said = (&now.panel, &now.controls);
    pressable(&view, &plugin, said, panel, through, can).await
}

/// A panel of a plugin for this client, with buttons of its own and what was filled in.
async fn pressable(
    view: &View,
    plugin: &Plugin,
    (content, controls): (&Panel, &Controls),
    panel: PanelView,
    through: &dyn Interaction,
    can: Option<&Draws>,
) -> Result<Shown, SeiError> {
    let ids = buttons(view, &panel, controls).await?;
    let of = json!({ "kind": "plugin", "pluginId": plugin.id, "package": plugin.content.package,
        "projectId": plugin.project });
    let mut told = told(&panel, of);
    if let Some((interface, using, catalogs)) =
        describes(&view.shared, through, can, panel.interface.as_deref())
    {
        let buttons: Vec<_> = ids.iter().map(ToString::to_string).collect();
        let scene = Scene::Panel {
            panel: content,
            buttons: &buttons,
        };
        if let Some(mut drawn) = using.what.draw(&told.id, &scene, &catalogs) {
            let model = using.what.model(&told.id, &drawn.operations);
            let panel = (view.store.draw_panel(panel.id, &interface, &model)).await?;
            if panel.interface.as_ref() == Some(&interface) {
                fill(
                    &view.shared,
                    view.caller,
                    &panel,
                    &*using.what,
                    &mut drawn,
                    &mut told,
                )
                .await;
                told.drawn = Some((interface, drawn));
            }
        }
    }
    Ok(told)
}

/// Put in what was filled in and not sent yet, for those that may fill in something themselves.
async fn fill(
    shared: &Arc<Shared>,
    caller: Caller,
    panel: &PanelView,
    what: &dyn Interface,
    drawn: &mut Drawn,
    told: &mut Shown,
) {
    if let Some(draft) = &panel.draft
        && drafts::may(shared, caller, panel).await
    {
        drawn.operations = what.filled(&drawn.operations, &draft.model);
        told.draft = Some(json!({ "id": draft.id, "revision": draft.revision,
            "conflicts": draft.conflicts }));
    }
}

/// The panel as it is now, without asking whoever made it.
pub(super) async fn again(
    shared: &Arc<Shared>,
    caller: Caller,
    panel: PanelView,
    through: &dyn Interaction,
    can: Option<&Draws>,
) -> Result<Shown, SeiError> {
    match panel.is.maker {
        _ if panel.closed => Ok(told(&panel, source(&panel))),
        Maker::Agent(_) => made(shared, caller, &panel, through, can).await,
        Maker::Plugin { id, .. } => {
            let view = view(
                shared,
                caller,
                "plugin.panel",
                &mut json!({ "plugin_id": id }),
            )
            .await?;
            let plugin = found(&view, id).await?;
            let manifest: Manifest =
                serde_json::from_value(plugin.content.manifest.clone()).map_err(internal)?;
            let (content, controls) =
                Panel::read(&panel.is.content, &manifest).map_err(internal)?;
            pressable(&view, &plugin, (&content, &controls), panel, through, can).await
        }
    }
}

/// A panel that an agent made, just as it was taken from it, with what was filled in.
pub(super) async fn made(
    shared: &Arc<Shared>,
    caller: Caller,
    panel: &PanelView,
    through: &dyn Interaction,
    can: Option<&Draws>,
) -> Result<Shown, SeiError> {
    let mut told = told(panel, source(panel));
    let settled = panel.interface.as_deref();
    let content = &panel.is.content;
    if panel.closed || settled.is_none() {
        return Ok(told);
    }
    if panel.is.wants_model {
        let to = drafts::receiver(shared, panel).await?;
        let allowed = drafts::allowed(shared, panel).await.is_ok();
        told.wants = Some(json!({ "to": to, "allowed": allowed }));
    }
    if let Some((interface, using, catalogs)) = describes(shared, through, can, settled)
        && let Some(catalog) = content["catalog"].as_str()
        && catalogs.iter().any(|one| one == catalog)
    {
        let operations = content["operations"].as_array().cloned();
        let mut drawn = Drawn {
            catalog: catalog.to_owned(),
            operations: operations.unwrap_or_default(),
        };
        fill(shared, caller, panel, &*using.what, &mut drawn, &mut told).await;
        told.drawn = Some((interface, drawn));
    }
    Ok(told)
}

/// What an agent somewhere else is told about panels with every message: what is taken of it, and
/// what was done in one of them.
pub(super) async fn along(
    shared: &Shared,
    session: AgentId,
    attached: &mut Vec<Value>,
) -> Result<(), SeiError> {
    let offers = shared
        .protocols
        .drawing(A2UI, None, |_, one| Some(one.offers()));
    let Some((_, _, capabilities)) = offers else {
        return Ok(());
    };
    let at = attached
        .iter()
        .position(|file| file["media_type"] == IN_PANEL);
    let did = at.map(|at| attached.remove(at));
    let did: Option<Value> = did
        .and_then(|file| file["data"].as_str().map(serde_json::from_str))
        .and_then(Result::ok);
    let mut data = did.unwrap_or_else(|| json!({}));
    if !data["models"].is_null() {
        drafts::still(shared, session, &data["of"]).await?;
    }
    data["capabilities"] = capabilities;
    attached
        .push(json!({ "name": "panel.json", "media_type": IN_PANEL, "data": data.to_string() }));
    Ok(())
}

/// Takes the panels that the agent of one Session makes.
pub(crate) struct Taker {
    shared: Arc<Shared>,
    session: AgentId,
    /// The turn, and the message that it answers.
    of: (
        sei_types::id::PhysicalSessionId,
        Option<sei_types::id::EventId>,
    ),
}

impl Taker {
    pub(super) fn new(shared: &Arc<Shared>, session: &sei_types::store::DelegatedSession) -> Self {
        Self {
            shared: shared.clone(),
            session: session.session_id.agent(),
            of: (session.physical_session_id, session.prompt_event_id),
        }
    }

    /// Keep what the agent asks of the application, which answers later.
    pub(crate) async fn ask(
        &self,
        redactor: &Arc<sei_worker::stream::Redactor>,
        params: &Value,
    ) -> Result<Value, SeiError> {
        calls::ask(&self.shared, self.session, self.of, redactor, params).await
    }

    /// Check what the agent sent as one activity, and keep it as the panels that it is now. A
    /// refusal is an answer: the agent hears of it with the next message.
    pub(crate) async fn take(
        &self,
        redactor: &Arc<sei_worker::stream::Redactor>,
        params: &Value,
    ) -> Result<Value, SeiError> {
        let store = &self.shared.store;
        let given = redactor.whole(&params["operations"]);
        let given = given.as_array().map(Vec::as_slice).unwrap_or_default();
        let version = given.iter().find_map(|one| one["version"].as_str());
        let any = |_: &str, _: &dyn Interface| Some(());
        let using = (version.and_then(|v| self.shared.protocols.drawing(A2UI, Some(v), any)))
            .or_else(|| self.shared.protocols.drawing(A2UI, None, any));
        let Some((version, using, ())) = using else {
            return Ok(json!({ "refused": true, "panels": [],
                "said": "the agent made a panel, and nothing here describes panels now" }));
        };
        let refusal = |why: &str, reply: Option<Value>| {
            json!({ "refused": true, "panels": [], "reply": reply,
                "said": format!("a panel of the agent was not taken: {why}") })
        };
        let taken = match using.what.take(given) {
            Ok(taken) => taken,
            Err(refused) => return Ok(refusal(&refused.error.message, refused.reply)),
        };
        let interface = format!("{A2UI}@{version}");
        let activity = &params["activity"];
        let open = store.open_panels(self.session).await?;
        let named = |name: &str| open.iter().find(|one| one.is.name == name);
        let new = taken
            .panels
            .iter()
            .filter(|one| named(&one.surface).is_none());
        if open.len() + new.count() > OPEN {
            let why = format!("{OPEN} panels are open, which is the most");
            return Ok(refusal(&why, None));
        }
        let mut now = Vec::new();
        for made in taken.panels {
            let mark = canonical_content_sha256(&json!(made.drawn.operations));
            now.push(PanelContent {
                maker: Maker::Agent(self.session),
                name: made.surface,
                mark: mark.map_err(internal)?,
                content: json!({ "activity": activity, "catalog": made.drawn.catalog,
                    "operations": made.drawn.operations }),
                summary: made.summary,
                wants_model: made.wants_model,
            });
        }
        let of_this = |one: &&PanelView| one.is.content["activity"] == *activity;
        let left = |one: &&PanelView| now.iter().all(|now| now.name != one.is.name);
        let back = |one: &&PanelView| of_this(one) || taken.gone.contains(&one.is.name);
        let gone: Vec<_> = open.iter().filter(back).filter(left).collect();
        let names: Vec<_> = gone.iter().map(|one| one.is.name.clone()).collect();
        store.close_panels(self.session, &names).await?;
        let place = |one: &PanelView| json!({ "panel_id": one.id, "revision": one.revision });
        let mut panels: Vec<_> = gone.into_iter().map(place).collect();
        let mut said = Vec::new();
        for one in now {
            let panel = store.show_panel(&one).await?;
            let model = using.what.model(
                &one.name,
                one.content["operations"]
                    .as_array()
                    .map_or(&[], Vec::as_slice),
            );
            store.draw_panel(panel.id, &interface, &model).await?;
            panels.push(place(&panel));
            said.push(panel.is.summary);
        }
        if said.is_empty() {
            said.push("The panel is gone.".into());
        }
        self.shared.queues.send_replace(());
        Ok(json!({ "panels": panels, "said": said.join("\n\n") }))
    }
}

/// The panel of this ID, if this caller may see what it is of.
pub(super) async fn there(
    shared: &Arc<Shared>,
    caller: Caller,
    id: &str,
) -> Result<PanelView, SeiError> {
    let none = || error(ErrorCode::InvalidParams, "there is no such panel");
    let id: PanelId = id.parse().map_err(|_| none())?;
    let panel = shared.store.panel(id).await?.ok_or_else(none)?;
    let (method, mut about) = match panel.is.maker {
        Maker::Plugin { id, .. } => ("plugin.panel", json!({ "plugin_id": id })),
        Maker::Agent(id) => ("session.attach", json!({ "target": SessionId::from(id) })),
    };
    view(shared, caller, method, &mut about).await?;
    Ok(panel)
}

fn source(panel: &PanelView) -> Value {
    match panel.is.maker {
        Maker::Plugin { id, .. } => json!({ "kind": "plugin", "pluginId": id }),
        Maker::Agent(id) => json!({ "kind": "agent", "sessionId": SessionId::from(id) }),
    }
}

fn told(panel: &PanelView, source: Value) -> Shown {
    let summary = panel.is.summary.trim();
    Shown {
        id: panel.id.to_string(),
        revision: panel.revision,
        source,
        summary: match summary.is_empty() {
            true => NOTHING.to_owned(),
            false => summary.to_owned(),
        },
        drawn: None,
        draft: None,
        wants: None,
    }
}

/// Something of the Space itself, which nobody presses anything in.
fn own(
    shared: &Shared,
    (through, can): (&dyn Interaction, Option<&Draws>),
    id: String,
    summary: String,
    scene: &Scene,
) -> Shown {
    let drawn = describes(shared, through, can, None).and_then(|(name, using, catalogs)| {
        // The names that A2UI takes for a panel have no more than this in them.
        let name_of = id.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        Some((name, using.what.draw(&name_of, scene, &catalogs)?))
    });
    Shown {
        id,
        revision: 1,
        source: json!({ "kind": "sei" }),
        summary,
        drawn,
        draft: None,
        wants: None,
    }
}

async fn approval(
    shared: &Arc<Shared>,
    caller: Caller,
    gate: &str,
    through: &dyn Interaction,
    can: Option<&Draws>,
) -> Result<Shown, SeiError> {
    let found = interaction::ask(
        shared,
        caller,
        "gate.list",
        json!({ "gate_id": gate }),
        None,
    );
    let found = found.await?;
    let gate_of = &found[0];
    let Some(title) = gate_of["title"].as_str() else {
        return Err(error(ErrorCode::InvalidParams, "there is no such gate"));
    };
    let mut details = Vec::new();
    if gate_of["status"] != "pending" {
        let status = gate_of["status"].as_str().unwrap_or_default();
        details.push(format!("This is over: {status}"));
    }
    for one in gate_of["requests"].as_array().into_iter().flatten() {
        details.push(one["what"].as_str().unwrap_or_default().to_owned());
        details.push(format!("{:#}", one["params"]));
    }
    let scene = Scene::Approval {
        gate,
        title,
        details: &details,
    };
    let summary = std::iter::once(title.to_owned()).chain(details.iter().cloned());
    let summary = summary.collect::<Vec<_>>().join("\n");
    Ok(own(
        shared,
        (through, can),
        gate.to_owned(),
        summary,
        &scene,
    ))
}

async fn diff(
    shared: &Arc<Shared>,
    caller: Caller,
    params: &Value,
    through: &dyn Interaction,
    can: Option<&Draws>,
) -> Result<Shown, SeiError> {
    let (from, to) = (&params["from"], &params["to"]);
    let asked = json!({ "from": from, "to": to });
    let found = interaction::ask(shared, caller, "checkpoint.diff", asked, None).await?;
    let id: CheckpointId = (from.as_str().and_then(|id| id.parse().ok()))
        .ok_or_else(|| internal("a checkpoint without an ID"))?;
    let workspace = shared.store.find_checkpoint(id).await?.workspace_id;
    let project = shared.store.workspace(workspace).await?.project_id;
    let (mut patch, mut files) = (String::new(), 0);
    for repo in found["repos"].as_array().into_iter().flatten() {
        let part = |key: &str| repo[key].as_str().unwrap_or_default().to_owned();
        let (root, from, to) = (part("repoPath"), part("from"), part("to"));
        files += repo["files"].as_array().map_or(0, Vec::len);
        let now = params["to"].is_null();
        let text = tokio::task::spawn_blocking(move || {
            let root = Path::new(&root);
            let to = match now {
                true => sei_worker::checkpoint::current_tree(root)?,
                false => to,
            };
            sei_worker::checkpoint::patch(root, &from, &to)
        });
        patch.push_str(&text.await.map_err(internal)?.map_err(internal)?);
    }
    let (_, redactor) = approved_env(shared, project, &Value::Null).await?;
    let patch = redactor.all(&patch).text;
    let truncated = patch.len() > PATCH;
    let short = &patch[..patch.floor_char_boundary(PATCH)];
    let title = match files {
        1 => "Changes in 1 file".to_owned(),
        files => format!("Changes in {files} files"),
    };
    let id = format!(
        "{}:{}",
        params["from"].as_str().unwrap_or_default(),
        to.as_str().unwrap_or("now")
    );
    let scene = Scene::Diff {
        title: &title,
        patch: short,
        truncated,
    };
    Ok(own(shared, (through, can), id, title.clone(), &scene))
}

/// What came of something that was done in a panel.
pub(super) enum Did {
    Done(Option<Value>),
    /// This goes into the panel.
    Into(Value),
    /// It went to the agent that made the panel, as a message in this Session.
    Sent(AgentId, Value),
}

/// What is shown of something that was done, for everybody who reads the conversation.
fn spelled(what: &str, about: &Value) -> String {
    let about = match about.as_object().is_some_and(|about| about.is_empty()) || about.is_null() {
        true => String::new(),
        false => format!(" {about}"),
    };
    let short = about.floor_char_boundary(500);
    let rest = if short < about.len() { "…" } else { "" };
    format!("In a panel: {what}{}{rest}", &about[..short])
}

/// Something was done in a panel of an agent, which hears of it as a message that all can see.
async fn send(
    shared: &Arc<Shared>,
    caller: Caller,
    (panel, session): (&PanelView, AgentId),
    name: &str,
    (act, models, draft): (&Act, Option<Value>, Option<DraftSeen>),
) -> Result<Did, SeiError> {
    let mut params = json!({ "target": SessionId::from(session), "background": true });
    let _request = admit(shared, "agent.send")?;
    let view = view(shared, caller, "agent.send", &mut params).await?;
    let along = drafts::along(shared, session, models.as_ref().unwrap_or(&Value::Null)).await?;
    let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
    let message = redactor.whole(&act.message);
    let text = spelled(name, &message["action"]["context"]);
    // Before it is sent, so that nothing is done twice.
    (shared.store.use_panel(panel.id, panel.revision, draft)).await?;
    shared.queues.send_replace(());
    let mut what = along.unwrap_or_else(|| json!({}));
    what["did"] = json!({ "instanceId": panel.id, "revision": panel.revision, "message": message });
    params["content"] = json!(text);
    let key = Some(uuid::Uuid::new_v4().to_string());
    let sent = queue::send_with(&view, &params, key, Some(what)).await?;
    Ok(Did::Sent(session, sent))
}

/// What somebody did in a panel, or what a client says of one.
pub(super) async fn act(
    shared: &Arc<Shared>,
    caller: Caller,
    act: Act,
    models: Option<Value>,
    through: &dyn Interaction,
) -> Result<Did, SeiError> {
    let id = there(shared, caller, &act.panel).await?.id;
    // All that was filled in so far, on any device.
    shared.drafts.flush(shared, id).await;
    let panel = there(shared, caller, &act.panel).await?;
    if panel.closed {
        return Err(refused("this panel is over; it can only be read"));
    }
    let (name, version) = (panel.interface.as_deref())
        .and_then(|settled| settled.split_once('@'))
        .ok_or_else(|| refused("open the panel first"))?;
    if name != act.interface || !through.carries(name, version) {
        return Err(refused(
            "what you speak cannot carry what is done in this panel; it can only be read here",
        ));
    }
    let using = (shared.protocols).drawing(name, Some(version), |_, _| Some(()));
    let (_, using, ()) = using.ok_or_else(|| {
        refused("what describes this panel is not available now; it can only be read")
    })?;
    if panel.revision != act.revision {
        return Err(refused(CHANGED));
    }
    let draft = match &act.draft {
        Some((id, revision)) => drafts::seen(&json!({ "id": id, "revision": revision }))?,
        None => None,
    };
    // What a client says of a panel by itself changes nothing in it.
    let current = |up: Up, shown: &[Value], surface: &str| match up {
        Up::Did { .. } | Up::Press { .. } => {
            if panel.draft.as_ref().map(|now| (now.id, now.revision)) != draft {
                return Err(refused(drafts::FILLED));
            }
            match draft.is_none() || using.what.agrees(surface, shown, &act.message) {
                true => Ok(up),
                false => Err(refused(
                    "what you filled in is not here yet; put it into the draft first",
                )),
            }
        }
        up => Ok(up),
    };
    let filled = |shown: &[Value]| match &panel.draft {
        Some(draft) => using.what.filled(shown, &draft.model),
        None => shown.to_vec(),
    };
    // The words are the client's own, and can quote what the panel holds.
    let fault = || {
        crate::log!("sei: a client could not show {}", panel.id);
        Ok(Did::Done(None))
    };
    if let Maker::Agent(session) = panel.is.maker {
        let shown = panel.is.content["operations"].as_array();
        let shown = filled(shown.map(Vec::as_slice).unwrap_or_default());
        let up = using.what.read(&panel.is.name, &shown, &act.message)?;
        return match current(up, &shown, &panel.is.name)? {
            Up::Did { name } => {
                let with = (&act, models, draft);
                send(shared, caller, (&panel, session), &name, with).await
            }
            // The catalogs have none that an agent carries out.
            Up::Call { id, function } => Ok(Did::Into(using.what.unknown_function(&id, &function))),
            Up::Fault => fault(),
            Up::Press { .. } | Up::Answer { .. } => Err(refused("nobody waits for this")),
        };
    }
    let content: Panel = serde_json::from_value(panel.is.content.clone()).map_err(internal)?;
    let blank = vec![String::new(); sei_plugin::panel::BUTTONS];
    let scene = Scene::Panel {
        panel: &content,
        buttons: &blank,
    };
    let shown = (using.what).draw(&act.panel, &scene, &using.what.catalogs());
    let shown = filled(&shown.ok_or_else(|| refused(CHANGED))?.operations);
    let up = using.what.read(&act.panel, &shown, &act.message)?;
    match current(up, &shown, &act.panel)? {
        Up::Press { button, fields } => {
            let id: Option<ButtonId> = button.parse().ok();
            let id =
                id.ok_or_else(|| error(ErrorCode::InvalidParams, "there is no such button"))?;
            if shared.store.button(id).await?.panel != panel.id {
                return Err(refused(OLD));
            }
            let draft = act
                .draft
                .map(|(id, revision)| json!({ "id": id, "revision": revision }));
            let params = json!({ "button_id": id, "fields": fields, "draft": draft });
            let done = interaction::ask(shared, caller, "plugin.press", params, None).await?;
            Ok(Did::Done(Some(done)))
        }
        Up::Call { id, function } => Ok(Did::Into(using.what.unknown_function(&id, &function))),
        Up::Fault => fault(),
        Up::Did { .. } | Up::Answer { .. } => Err(refused("nobody waits for this")),
    }
}
