//! What is filled in in panels and not sent yet. It is the same on all devices of the user that may
//! fill in something. That it goes to whoever made the panel is allowed apart from that.
use super::{panels::there, protocols::Using, *};
use crate::ui::Interface;
use sei_store::PanelStore;
use sei_types::{
    id::{DraftId, PanelId},
    store::{DraftChange, DraftEdit, DraftSeen, DraftView, Maker, PanelView, StoreResult},
};
use std::collections::{BTreeSet, HashMap};
use tokio::sync::oneshot;

pub(super) const FILLED: &str =
    "something was filled in in this panel since you saw it; open it again and look";
/// How long what is typed waits for more, so that not every key is a write of its own.
const HOLD: Duration = Duration::from_millis(200);
/// So many are written at once without waiting.
const MANY: usize = 64;

fn refused(why: &str) -> SeiError {
    error(ErrorCode::Conflict, why)
}

fn invalid(why: &str) -> SeiError {
    error(ErrorCode::InvalidParams, why)
}

type Waiting = (DraftEdit, oneshot::Sender<StoreResult<DraftView>>);

/// Edits that wait to be written, by their panel.
#[derive(Default)]
pub(super) struct Batches {
    waiting: std::sync::Mutex<HashMap<PanelId, Vec<Waiting>>>,
    /// What was taken out to be written is written before anybody else looks.
    writing: tokio::sync::Mutex<()>,
}

impl Batches {
    /// Answers once it is written, with others that came at about the same time.
    async fn add(
        &self,
        shared: &Arc<Shared>,
        panel: PanelId,
        edit: DraftEdit,
    ) -> Result<DraftView, SeiError> {
        let (done, told) = oneshot::channel();
        let count = {
            let mut waiting = self.waiting.lock().unwrap();
            let all = waiting.entry(panel).or_default();
            all.push((edit, done));
            all.len()
        };
        if count == 1 || count == MANY {
            let shared = shared.clone();
            // Apart, because it is written whether or not this client waits for that.
            tokio::spawn(async move {
                if count == 1 {
                    tokio::time::sleep(HOLD).await;
                }
                shared.drafts.flush(&shared, panel).await;
            });
        }
        told.await.map_err(|_| shutting_down())?
    }

    /// Write all that waits for this panel, and wait for what is being written.
    pub(super) async fn flush(&self, shared: &Shared, panel: PanelId) {
        let _writing = self.writing.lock().await;
        let all = self.waiting.lock().unwrap().remove(&panel);
        let Some(all) = all else {
            return;
        };
        let (edits, told): (Vec<_>, Vec<_>) = all.into_iter().unzip();
        let count = edits.len();
        let done = match shared.store.edit_panel(panel, edits).await {
            Ok(done) => done,
            Err(e) => vec![Err(e); count],
        };
        for (one, told) in done.into_iter().zip(told) {
            let _ = told.send(one);
        }
        shared.queues.send_replace(());
    }
}

/// Whether the caller may fill in something in this panel, and so sees what others did.
pub(super) async fn may(shared: &Arc<Shared>, caller: Caller, panel: &PanelView) -> bool {
    let (method, mut about) = match panel.is.maker {
        Maker::Plugin { id, .. } => ("plugin.press", json!({ "plugin_id": id })),
        Maker::Agent(id) => ("agent.send", json!({ "target": id })),
    };
    view(shared, caller, method, &mut about).await.is_ok()
}

/// The panel that this is about, for somebody who may fill in something in it.
async fn mine(view: &View, params: &Value) -> Result<PanelView, SeiError> {
    let id = params["panel_id"].as_str().unwrap_or_default();
    let panel = there(&view.shared, view.caller, id).await?;
    match may(&view.shared, view.caller, &panel).await {
        true => Ok(panel),
        false => Err(error(
            ErrorCode::ScopeForbidden,
            "this device may only read this panel",
        )),
    }
}

/// A draft as somebody saw it, or nothing.
pub(super) fn seen(of: &Value) -> Result<Option<DraftSeen>, SeiError> {
    if of.is_null() {
        return Ok(None);
    }
    let id: Option<DraftId> = of["id"].as_str().and_then(|id| id.parse().ok());
    match (id, of["revision"].as_i64()) {
        (Some(id), Some(revision)) => Ok(Some((id, revision))),
        _ => Err(invalid("a draft has an id and a revision")),
    }
}

fn short(draft: &DraftView) -> Value {
    // Without what anybody filled in: this is said to many, and kept.
    let conflicts: Vec<_> = draft.conflicts.iter().map(|one| one.id).collect();
    json!({ "draft_id": draft.id, "revision": draft.revision, "conflicts": conflicts })
}

pub(super) async fn edit(
    view: &View,
    params: &Value,
    key: Option<String>,
) -> Result<Value, SeiError> {
    let key = key.ok_or_else(|| invalid("panel.edit needs an idempotency key"))?;
    let panel = mine(view, params).await?;
    let changes = params["changes"].as_array().map(Vec::as_slice);
    let changes = changes.unwrap_or_default().iter().map(|one| {
        let path = one["path"].as_str();
        Ok(DraftChange {
            path: path.ok_or_else(|| invalid("a change has a path"))?.into(),
            was: one.get("was").cloned(),
            value: one.get("value").cloned(),
        })
    });
    let changes: Vec<_> = changes.collect::<Result<_, SeiError>>()?;
    let settles = params["settles"].as_array().into_iter().flatten();
    let settles: Vec<_> = settles.filter_map(Value::as_i64).collect();
    let (draft, revision) = (params["draft_id"].as_str(), params["revision"].as_i64());
    let draft = draft.map(str::parse::<DraftId>).transpose();
    let draft = draft.map_err(|_| invalid("there is no such draft"))?;
    if draft.is_none() && revision.is_none() {
        return Err(invalid(
            "name the draft that this goes on with, or the revision of the panel",
        ));
    }
    let (_, redactor) = approved_env(&view.shared, None, &Value::Null).await?;
    for value in changes.iter().filter_map(|one| one.value.as_ref()) {
        if redactor.whole(value) != *value {
            return Err(invalid(
                "this is a secret that Sei knows; it does not go into a panel",
            ));
        }
    }
    let edit = DraftEdit {
        key,
        draft,
        revision: revision.unwrap_or_default(),
        changes,
        settles,
        device: match view.caller {
            Caller::Local(_) => None,
            Caller::Device(id) => Some(id),
        },
    };
    let now = (view.shared.drafts).add(&view.shared, panel.id, edit);
    Ok(short(&now.await?))
}

/// All of it, also once the panel is over or nothing here can draw it any more.
pub(super) async fn read(view: &View, params: &Value) -> Result<Value, SeiError> {
    let panel = mine(view, params).await?;
    let draft = panel.draft.map(|draft| {
        json!({ "id": draft.id, "revision": draft.revision, "model": draft.model,
            "conflicts": draft.conflicts })
    });
    Ok(
        json!({ "panel_id": panel.id, "revision": panel.revision, "closed": panel.closed,
        "summary": panel.is.summary, "model": panel.model, "draft": draft }),
    )
}

pub(super) async fn clear(view: &View, params: &Value) -> Result<Value, SeiError> {
    let panel = mine(view, params).await?;
    // What still waits goes as well.
    view.shared.drafts.flush(&view.shared, panel.id).await;
    view.store.clear_panel(panel.id).await?;
    view.shared.queues.send_replace(());
    Ok(json!({ "panel_id": panel.id }))
}

/// The user wants no more of a panel that an agent made.
pub(super) async fn close(view: &View, params: &Value) -> Result<Value, SeiError> {
    let panel = mine(view, params).await?;
    let Maker::Agent(session) = panel.is.maker else {
        return Err(refused("a panel of a plugin is simply not opened any more"));
    };
    (view.store.close_panels(session, &[panel.is.name])).await?;
    view.shared.queues.send_replace(());
    Ok(json!({ "panel_id": panel.id }))
}

/// Who gets what is filled in in a panel of an agent.
pub(super) async fn receiver(shared: &Shared, panel: &PanelView) -> Result<String, SeiError> {
    let Maker::Agent(session) = panel.is.maker else {
        return Err(refused("a plugin gets only what goes with a button"));
    };
    let bot = listener(&shared.store, &session.to_string()).await?;
    let agent = shared.proxy.agent(&bot.provider);
    let agent = agent.ok_or_else(|| refused("the agent that made this panel is not set up now"))?;
    Ok(format!("{} at {}", agent.name, agent.url))
}

/// What describes a panel, as long as that is there.
fn using(shared: &Shared, panel: &PanelView) -> Option<Using<dyn Interface>> {
    let (name, version) = panel.interface.as_deref()?.split_once('@')?;
    let found = shared
        .protocols
        .drawing(name, Some(version), |_, _| Some(()));
    found.map(|(_, using, ())| using)
}

/// All that is in the panel with what was filled in, and the places of that.
fn all_of(what: &dyn Interface, panel: &PanelView, model: &Value) -> BTreeSet<String> {
    let made = panel.is.content["operations"].as_array();
    let made = what.filled(made.map(Vec::as_slice).unwrap_or_default(), model);
    what.places(&panel.is.name, &made)
}

fn model(panel: &PanelView) -> Value {
    let draft = panel.draft.as_ref().map(|draft| draft.model.clone());
    draft
        .or_else(|| panel.model.clone())
        .unwrap_or_else(|| json!({}))
}

const NOT_NOW: &str = "what describes this panel is not available now";

/// Whether the user allowed that all of this panel goes to whoever gets it now.
pub(super) async fn allowed(shared: &Shared, panel: &PanelView) -> Result<(), SeiError> {
    let to = receiver(shared, panel).await?;
    let what = using(shared, panel).ok_or_else(|| refused(NOT_NOW))?;
    let places = all_of(&*what.what, panel, &model(panel));
    let allows = panel.allows.as_ref().filter(|allows| allows["to"] == to);
    let known = allows.and_then(|allows| allows["places"].as_array());
    let known: Vec<_> = (known.into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    let covered = |place: &String| {
        let below = |known: &&str| {
            (place.strip_prefix(*known))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        known.iter().any(below)
    };
    match allows.is_some() && places.iter().all(covered) {
        true => Ok(()),
        false => {
            let why = format!(
                "the panel {:?} ({}) is made so that all that is filled in in it, sent or not, \
                 goes to {to} with every message. Allow that with panel.allow, or close the \
                 panel with panel.close",
                panel.is.name, panel.id
            );
            Err(refused(&why))
        }
    }
}

pub(super) async fn allow(view: &View, params: &Value) -> Result<Value, SeiError> {
    let id = params["panel_id"].as_str().unwrap_or_default();
    let panel = there(&view.shared, view.caller, id).await?;
    let session = params["target"].as_str().unwrap_or_default();
    let session = listener(&view.store, session).await?.session_id;
    if !matches!(panel.is.maker, Maker::Agent(of) if of == session) || !panel.is.wants_model {
        return Err(invalid("nobody wants what is filled in in this panel"));
    }
    if params["allow"] == false {
        view.store.allow_panel(panel.id, None).await?;
        view.shared.queues.send_replace(());
        return Ok(json!({ "panel_id": panel.id, "allowed": false }));
    }
    let to = receiver(&view.shared, &panel).await?;
    // Somebody was shown who gets it, and that is who gets it.
    if params["to"] != to {
        return Err(refused(&format!(
            "say to whom, as you were told: this goes to {to}"
        )));
    }
    let what = using(&view.shared, &panel).ok_or_else(|| refused(NOT_NOW))?;
    let places = all_of(&*what.what, &panel, &model(&panel));
    let by = match view.caller {
        Caller::Local(_) => None,
        Caller::Device(id) => Some(id),
    };
    let allows = json!({ "to": to, "places": places, "by": by });
    view.store.allow_panel(panel.id, Some(&allows)).await?;
    view.shared.queues.send_replace(());
    Ok(json!({ "panel_id": panel.id, "allowed": true, "to": to, "places": places }))
}

/// What goes along with a message to an agent: all that is filled in in its open panels that want
/// that. `given` is what the client shows of them, which has to be what is here, or `true` for
/// what is here. Nothing is left out silently.
pub(super) async fn along(
    shared: &Shared,
    session: AgentId,
    given: &Value,
) -> Result<Option<Value>, SeiError> {
    let open = shared.store.open_panels(session).await?.into_iter();
    let (mut models, mut of) = (serde_json::Map::new(), Vec::new());
    let mut words = None;
    for panel in open.filter(|panel| panel.is.wants_model) {
        shared.drafts.flush(shared, panel.id).await;
        let panel = shared.store.panel(panel.id).await?;
        let Some(panel) = panel.filter(|panel| !panel.closed) else {
            continue;
        };
        allowed(shared, &panel).await?;
        let what = using(shared, &panel).ok_or_else(|| refused(NOT_NOW))?;
        let now = model(&panel);
        let name = &panel.is.name;
        if panel.draft.is_some_and(|draft| !draft.conflicts.is_empty()) {
            return Err(refused(&format!(
                "two devices filled in different things in the panel {name:?}; choose which one \
                 counts first"
            )));
        }
        if *given != true {
            let shows = match given.is_null() {
                true => None,
                false => what.what.models(given)?.remove(name),
            };
            if shows.as_ref() != Some(&now) {
                return Err(refused(&format!(
                    "all that is filled in in the panel {name:?} goes along with this, and you do \
                     not show it as it is now; open it again and look"
                )));
            }
        }
        models.insert(name.clone(), now);
        of.push(json!(panel.id));
        words = Some(what);
    }
    let Some(words) = words else {
        return Ok(None);
    };
    let models = words.what.tells(models);
    let (_, redactor) = approved_env(shared, None, &Value::Null).await?;
    if redactor.whole(&models) != models {
        return Err(refused(
            "there is a secret that Sei knows in what goes along with this, so nothing was sent",
        ));
    }
    Ok(Some(json!({ "models": models, "of": of })))
}

/// Whether what waited still may go along, when it goes out.
pub(super) async fn still(shared: &Shared, session: AgentId, of: &Value) -> Result<(), SeiError> {
    let open = shared.store.open_panels(session).await?;
    for id in of.as_array().into_iter().flatten() {
        let panel = open.iter().find(|panel| json!(panel.id) == *id);
        let panel = panel.ok_or_else(|| {
            refused("a panel is gone whose content was to go along; send this again")
        })?;
        allowed(shared, panel).await?;
    }
    Ok(())
}

/// The open panels of one agent, for a client that draws none.
pub(super) async fn list(view: &View, params: &Value) -> Result<Value, SeiError> {
    let session = params["target"].as_str().unwrap_or_default();
    let session = listener(&view.store, session).await?.session_id;
    let mut all = Vec::new();
    for panel in view.store.open_panels(session).await? {
        let mut one = json!({ "panel_id": panel.id, "name": panel.is.name,
            "summary": panel.is.summary, "revision": panel.revision,
            "filled_in": panel.draft.is_some() });
        if panel.is.wants_model {
            let allowed = allowed(&view.shared, &panel).await.is_ok();
            one["wants"] =
                json!({ "to": receiver(&view.shared, &panel).await?, "allowed": allowed });
        }
        all.push(one);
    }
    Ok(json!({ "panels": all }))
}

/// Have a panel described by another version from now on. Only where Sei itself made the
/// description, and only if all of its data comes out the same: nothing is lost, and nothing that
/// was shown before can be used any more.
pub(super) async fn change(view: &View, params: &Value) -> Result<Value, SeiError> {
    use crate::ui::Scene;
    let panel = mine(view, params).await?;
    view.shared.drafts.flush(&view.shared, panel.id).await;
    let (Maker::Plugin { .. }, false) = (panel.is.maker, panel.closed) else {
        return Err(refused(
            "only who made this panel can describe it in another way; it stays as it is",
        ));
    };
    let to = params["to"].as_str().unwrap_or_default();
    let (name, version) = (to.split_once('@')).ok_or_else(|| invalid("to is like a2ui@1.0"))?;
    let new = (view.shared.protocols).drawing(name, Some(version), |_, _| Some(()));
    let (_, new, ()) = new.ok_or_else(|| refused(NOT_NOW))?;
    let content = serde_json::from_value(panel.is.content.clone()).map_err(internal)?;
    let blank = vec![String::new(); sei_plugin::panel::BUTTONS];
    let scene = Scene::Panel {
        panel: &content,
        buttons: &blank,
    };
    let id = panel.id.to_string();
    let drawn = new.what.draw(&id, &scene, &new.what.catalogs());
    let model = drawn.map(|drawn| new.what.model(&id, &drawn.operations));
    let model = model.filter(|model| Some(model) == panel.model.as_ref());
    let model = model.ok_or_else(|| {
        refused("not all that is in this panel can be said in that version; it stays as it is")
    })?;
    let revision = params["revision"].as_i64().unwrap_or_default();
    (view.store.move_panel(panel.id, revision, to, &model)).await?;
    view.shared.queues.send_replace(());
    Ok(json!({ "panel_id": panel.id, "revision": revision + 1, "interface": to }))
}
