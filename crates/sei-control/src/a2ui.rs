//! A2UI, a way to describe panels that any client can draw with its own parts. Nothing here knows
//! where a panel comes from or what its buttons do.
use crate::{
    interaction::invalid,
    ui::{Drawn, Interface, Made, NOTHING, Refusal, Scene, Taken, Up},
};
use ag_ui_a2ui::{
    A2uiVersion, Catalog, MessageProcessor, SurfaceState,
    client_schema::ClientSchemaValidator,
    message::{Component, RendererMessage, RendererPayload},
    processor::Rejection,
    schema::SchemaBundle,
    schema_validation::{SchemaValidator, validate_capabilities_in},
    validate::ValidateOptions,
};
use sei_plugin::panel::{Button, Field, Panel, Part, Takes, Tone, known, part};
use sei_types::error::SeiError;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

pub(crate) const BASIC: &str = A2uiVersion::V1_0.basic_catalog_id();
pub(crate) const SEI: &str = "https://sei.dev/a2ui/catalogs/v1/catalog.json";
/// The part that only the Space itself may use.
const APPROVAL: &str = "ApprovalSummary";
/// The parts that have a client fetch something from an address.
const MEDIA: &[&str] = &["Image", "Video", "AudioPlayer"];

/// The function that has a client open an address.
const OPENS: &str = "openUrl";

/// What a panel somebody else made may hold.
const OPERATIONS: usize = 1000;
const PARTS: usize = 2000;
/// What is said of such a panel, in characters.
const SUMMARY: usize = 2000;

const PRESS: &str = "sei.press";
const BUTTON: &str = "button";
const FIELD: &str = "field.";

/// With both catalogs and their schemas, and no panel. A panel may come in parts.
static EMPTY: LazyLock<MessageProcessor> =
    LazyLock::new(|| processor(ValidateOptions::incremental_update()));
/// The same for one that has to be there whole.
static WHOLE: LazyLock<MessageProcessor> =
    LazyLock::new(|| processor(ValidateOptions::full_surface()));

fn processor(options: ValidateOptions) -> MessageProcessor {
    let mut all = MessageProcessor::with_options(options).accepting_version(A2uiVersion::V1_0);
    let basic = SchemaBundle::for_version(A2uiVersion::V1_0).expect("the official schemas");
    let own = SchemaBundle {
        catalog: serde_json::from_str(include_str!("../../../conformance/a2ui-1.0/catalog-1.json"))
            .expect("a catalog"),
        ..basic.clone()
    };
    for (id, bundle) in [(BASIC, basic), (SEI, own)] {
        let catalog = Catalog::from_schema(&bundle.catalog).expect("a catalog");
        let schema = SchemaValidator::new(&bundle, &BTreeMap::new()).expect("its schema");
        all.register(catalog).expect("one of two");
        all.register_schema(id, schema).expect("it is registered");
    }
    all
}

static FROM_CLIENTS: LazyLock<ClientSchemaValidator> = LazyLock::new(|| {
    ClientSchemaValidator::for_version(A2uiVersion::V1_0).expect("the official schemas")
});

/// Version 1.0.
pub(crate) struct A2ui;

/// The parts of a panel, one after the other.
#[derive(Default)]
struct Drawing {
    parts: Vec<Value>,
    fields: Map<String, Value>,
}

impl Drawing {
    fn add(&mut self, id: String, kind: &str, props: Value) -> String {
        let mut part = json!({ "id": id, "component": kind });
        let part_of = part.as_object_mut().expect("an object");
        part_of.extend(props.as_object().expect("an object").clone());
        self.parts.push(part);
        id
    }

    fn text(&mut self, id: String, text: &str) -> String {
        self.add(id, "Text", json!({ "text": text }))
    }

    /// Draw each part under a name that says where it is.
    fn body(&mut self, at: &str, body: &[Value], ids: &mut dyn Iterator<Item = &String>) -> Value {
        let each = body.iter().enumerate().filter_map(|(n, one)| {
            let id = format!("{at}_{n}");
            Some(match part(one).ok()?? {
                Part::Text { text, tone } => self.text(id, &toned(tone, &text)),
                Part::Facts { facts } => {
                    let rows: Vec<_> = (facts.iter().enumerate())
                        .map(|(n, (name, value))| {
                            let row = format!("{id}_{n}");
                            let pair = [
                                self.text(format!("{row}_0"), name),
                                self.text(format!("{row}_1"), value),
                            ];
                            self.add(row, "Row", json!({ "children": pair }))
                        })
                        .collect();
                    self.add(id, "Column", json!({ "children": rows }))
                }
                Part::List { items } => {
                    let rows: Vec<_> = (items.iter().enumerate())
                        .map(|(n, item)| {
                            let row = format!("{id}_{n}");
                            let title = toned(item.tone, &item.title);
                            let mut lines = vec![self.text(format!("{row}_0"), &title)];
                            if let Some(detail) = &item.detail {
                                lines.push(self.text(format!("{row}_1"), detail));
                            }
                            self.add(row, "Column", json!({ "children": lines }))
                        })
                        .collect();
                    self.add(id, "List", json!({ "children": rows }))
                }
                Part::Group { title, body } => {
                    let title = self.text(format!("{id}_title"), &title);
                    let mut lines = vec![json!(title)];
                    let body = self.body(&id, &body, ids);
                    lines.extend(body.as_array().into_iter().flatten().cloned());
                    self.add(id, "Column", json!({ "children": lines }))
                }
                Part::Field(field) => self.field(id, &field),
                Part::Button(button) => self.button(id, &button, ids.next()?),
            })
        });
        json!(each.collect::<Vec<_>>())
    }

    fn field(&mut self, id: String, field: &Field) -> String {
        let value = field.value.clone();
        let (kind, value, more) = match field.takes {
            Takes::Text => ("TextField", value.unwrap_or_else(|| json!("")), json!({})),
            Takes::Switch => ("CheckBox", value.unwrap_or(json!(false)), json!({})),
            Takes::Choice => {
                let options = field.options.iter();
                let options: Vec<_> = options
                    .map(|one| json!({ "label": one, "value": one }))
                    .collect();
                let more = json!({ "variant": "mutuallyExclusive", "options": options });
                ("ChoicePicker", json!(Vec::from_iter(value)), more)
            }
        };
        self.fields.insert(field.name.clone(), value);
        let mut props = json!({ "label": field.label, "value": bound(&field.name) });
        let all = props.as_object_mut().expect("an object");
        all.extend(more.as_object().expect("an object").clone());
        self.add(id, kind, props)
    }

    fn button(&mut self, id: String, button: &Button, number: &str) -> String {
        let label = self.text(format!("{id}_label"), &button.label);
        let mut context = json!({ BUTTON: number });
        for name in &button.with {
            context[format!("{FIELD}{name}")] = bound(name);
        }
        let action = json!({ "event": { "name": PRESS, "context": context } });
        self.add(id, "Button", json!({ "child": label, "action": action }))
    }
}

/// What a colour says elsewhere is said in words here, for those who cannot see it.
fn toned(tone: Option<Tone>, text: &str) -> String {
    match tone {
        None => text.to_owned(),
        Some(Tone::Good) => format!("OK: {text}"),
        Some(Tone::Warn) => format!("Warning: {text}"),
        Some(Tone::Bad) => format!("Problem: {text}"),
    }
}

/// The names of fields have nothing in them that a path would read as its own.
fn bound(field: &str) -> Value {
    json!({ "@path": format!("/fields/{field}") })
}

fn panel(panel: &Panel, buttons: &[String]) -> Drawing {
    let mut drawing = Drawing::default();
    // All of it or nothing: a client must not think that it sees all.
    let lines = match known(&panel.body) && !panel.body.is_empty() {
        true => drawing.body("part", &panel.body, &mut buttons.iter()),
        false => json!([drawing.text("summary".into(), &panel.summary)]),
    };
    drawing.add("root".into(), "Column", json!({ "children": lines }));
    drawing
}

/// Of everything that a panel says by itself, never what comes from its data: somebody may have
/// filled that in.
fn said(surface: &SurfaceState) -> String {
    let texts = surface.components.iter().filter_map(|one| {
        let key = match one.component.as_str() {
            "Text" => "text",
            "TextField" | "CheckBox" | "ChoicePicker" | "Slider" | "DateTimeInput" => "label",
            "Diff" => "title",
            "Progress" => "label",
            _ => return None,
        };
        one.prop(key)?
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    });
    let mut said = String::new();
    for text in texts {
        if !said.is_empty() {
            said.push('\n');
        }
        said.push_str(text);
        if said.chars().count() > SUMMARY {
            return said.chars().take(SUMMARY).chain(['…']).collect();
        }
    }
    match said.is_empty() {
        true => NOTHING.to_owned(),
        false => said,
    }
}

/// Whether this opens an address without anybody pressing something for it.
fn opens(value: &Value) -> bool {
    match value {
        Value::Object(of) => {
            let hidden = |text: &Value| text.as_str().is_some_and(|text| text.contains(OPENS));
            let call = of.get("@call").and_then(Value::as_str);
            call == Some(OPENS)
                || (call == Some("formatString")
                    && of.get("args").is_some_and(|a| hidden(&a["value"])))
                || of.values().any(opens)
        }
        Value::Array(of) => of.iter().any(opens),
        _ => false,
    }
}

/// What the rules of this Space forbid, although A2UI allows it.
fn forbidden(surface: &SurfaceState) -> Option<String> {
    let of = |one: &Component| {
        let id = &one.id;
        let event = one.prop("action").and_then(|a| a["event"]["name"].as_str());
        if event.is_some_and(|name| name.starts_with("sei.")) {
            return Some(format!("only Sei itself names an action like this ({id})"));
        }
        let by_itself = one
            .props
            .iter()
            .any(|(key, value)| match &value["functionCall"] {
                // What the user presses may open one, but not what it needs to know for that.
                call if key == "action" && call["@call"] == OPENS => opens(&call["args"]),
                _ => opens(value),
            });
        if by_itself {
            return Some(format!(
                "only something that is pressed opens an address ({id})"
            ));
        }
        match one.component.as_str() {
            APPROVAL => Some(format!(
                "only Sei itself shows what waits for approval ({id})"
            )),
            "TextField" if one.prop("variant").is_some_and(|v| v == "obscured") => Some(format!(
                "a secret is not typed into a panel, use a credential of the Space ({id})"
            )),
            kind if MEDIA.contains(&kind) => {
                let inside = |v: &Value| v.as_str().is_some_and(|url| url.starts_with("data:"));
                (!one.prop("url").is_some_and(inside)).then(|| {
                    format!("a panel loads nothing from elsewhere, put it in as data: ({id})")
                })
            }
            _ => None,
        }
    };
    match surface.components.len() > PARTS {
        true => Some(format!("a panel has at most {PARTS} parts")),
        false => surface.components.iter().find_map(of),
    }
}

/// The least that makes this panel, and always the same for the same one.
fn operations(surface: &SurfaceState) -> Vec<Value> {
    let messages = surface.replay().into_iter();
    let messages = messages.map(|m| serde_json::to_value(m).expect("a message is JSON"));
    let mut messages: Vec<Value> = messages.collect();
    if messages.len() > 1 && !messages[1]["updateComponents"].is_null() {
        let mut parts = messages.remove(1);
        messages[0]["createSurface"]["components"] = parts["updateComponents"]["components"].take();
    }
    messages
}

fn refused(e: &Rejection) -> Refusal {
    Refusal {
        error: Box::new(invalid(format!("the panel cannot be used: {}", e.error))),
        reply: serde_json::to_value(match e.renderer_response() {
            Some(response) => response,
            None => e.renderer_error(),
        })
        .ok(),
    }
}

/// A refusal of something in `surface` that A2UI itself has nothing against.
fn refusal(surface: Option<&str>, why: String) -> Refusal {
    let reply = json!({ "version": "1.0", "error": { "code": "VALIDATION_FAILED", "message": why,
        "surfaceId": surface.unwrap_or_default(), "path": "/" } });
    Refusal {
        error: Box::new(invalid(why)),
        reply: Some(reply),
    }
}

impl Interface for A2ui {
    fn catalogs(&self) -> Vec<String> {
        vec![SEI.to_owned(), BASIC.to_owned()]
    }

    fn understood(&self, capabilities: &Value) -> Result<Vec<String>, SeiError> {
        validate_capabilities_in(A2uiVersion::V1_0, capabilities)
            .map_err(|e| invalid(format!("a2uiRendererCapabilities: {e}")))?;
        let given = capabilities["1.0"]["supportedCatalogIds"].as_array();
        let given = given.into_iter().flatten().filter_map(Value::as_str);
        // One that the client brings along is not looked at: nothing here is made of it.
        Ok(given
            .filter(|id| [SEI, BASIC].contains(id))
            .map(str::to_owned)
            .collect())
    }

    fn draw(&self, surface: &str, scene: &Scene, catalogs: &[String]) -> Option<Drawn> {
        let can = |id: &str| catalogs.iter().any(|one| one == id);
        let mut own = Drawing::default();
        let (catalog, drawing) = match scene {
            Scene::Panel { panel: of, buttons } => (BASIC, panel(of, buttons)),
            Scene::Diff {
                title,
                patch,
                truncated,
            } if can(SEI) => {
                let props = json!({ "title": title, "patch": patch, "truncated": truncated });
                own.add("root".into(), "Diff", props);
                (SEI, own)
            }
            Scene::Diff {
                title,
                patch,
                truncated,
            } => {
                let mut lines = vec![own.text("title".into(), title)];
                lines.push(own.text("patch".into(), &fenced(patch)));
                if *truncated {
                    let rest = "Some of it is left out, because it is too long.";
                    lines.push(own.text("rest".into(), rest));
                }
                own.add("root".into(), "Column", json!({ "children": lines }));
                (BASIC, own)
            }
            Scene::Approval {
                gate,
                title,
                details,
            } if can(SEI) => {
                let props = json!({ "gateId": gate, "title": title, "details": details });
                own.add("root".into(), APPROVAL, props);
                (SEI, own)
            }
            Scene::Approval { title, details, .. } => {
                let mut lines = vec![own.text("title".into(), title)];
                for (n, detail) in details.iter().enumerate() {
                    lines.push(own.text(format!("detail_{n}"), detail));
                }
                own.add("root".into(), "Column", json!({ "children": lines }));
                (BASIC, own)
            }
        };
        if !can(catalog) {
            return None;
        }
        let mut create = json!({ "surfaceId": surface, "catalogId": catalog,
            "sendDataModel": false, "components": drawing.parts });
        if !drawing.fields.is_empty() {
            create["dataModel"] = json!({ "fields": drawing.fields });
        }
        Some(Drawn {
            catalog: catalog.to_owned(),
            operations: vec![json!({ "version": "1.0", "createSurface": create })],
        })
    }

    fn model(&self, surface: &str, operations: &[Value]) -> Value {
        let mut all = EMPTY.clone();
        let made = all.process_all(operations).is_ok();
        let there = all.surfaces().get(surface).filter(|_| made);
        let model = there.and_then(|there| there.data_model.to_json().ok());
        model.filter(Value::is_object).unwrap_or_else(|| json!({}))
    }

    fn filled(&self, operations: &[Value], model: &Value) -> Vec<Value> {
        let mut all = operations.to_vec();
        all.retain(|one| one["updateDataModel"].is_null());
        if let Some(create) = all.first_mut().map(|one| &mut one["createSurface"])
            && create.is_object()
        {
            create["dataModel"] = model.clone();
        }
        all
    }

    fn places(&self, surface: &str, operations: &[Value]) -> BTreeSet<String> {
        let mut all = BTreeSet::new();
        leaves(&self.model(surface, operations), String::new(), &mut all);
        operations.iter().for_each(|one| bindings(one, &mut all));
        all
    }

    fn agrees(&self, surface: &str, shown: &[Value], message: &Value) -> bool {
        let model = self.model(surface, shown);
        let done = &message["action"];
        let parts = |one: &Value| {
            ["createSurface", "updateComponents"]
                .iter()
                .flat_map(|kind| one[*kind]["components"].as_array().cloned())
                .flatten()
                .collect::<Vec<_>>()
        };
        let part = shown.iter().flat_map(parts);
        let part = part
            .into_iter()
            .find(|p| p["id"] == done["sourceComponentId"]);
        let bound = part.map(|part| part["action"]["event"]["context"].clone());
        let bound = bound.unwrap_or_default();
        bound.as_object().into_iter().flatten().all(|(key, value)| {
            match value["@path"].as_str().filter(|path| path.starts_with('/')) {
                Some(path) => {
                    model.pointer(path).unwrap_or(&Value::Null) == &done["context"][key.as_str()]
                }
                // In a part that is made from a list, or worked out by the client.
                None => true,
            }
        })
    }

    fn models(&self, given: &Value) -> Result<Map<String, Value>, SeiError> {
        let given = (FROM_CLIENTS.decode_data_model(given))
            .map_err(|e| invalid(format!("a2uiRendererDataModel: {e}")))?;
        let each = given.surfaces.into_iter();
        Ok(each.map(|(name, model)| (name, model.into())).collect())
    }

    fn tells(&self, models: Map<String, Value>) -> Value {
        json!({ "version": "1.0", "surfaces": models })
    }

    fn offers(&self) -> Value {
        // The catalog of Sei is for what the Space itself shows.
        json!({ "1.0": { "supportedCatalogIds": [BASIC] } })
    }

    fn take(&self, given: &[Value]) -> Result<Taken, Refusal> {
        if given.len() > OPERATIONS {
            let why = format!("a panel comes in at most {OPERATIONS} messages");
            return Err(refusal(None, why));
        }
        let mut all = EMPTY.clone();
        all.process_all(given).map_err(|e| refused(&e))?;
        let mut taken = Taken::default();
        let (gone, live): (Vec<_>, Vec<_>) = all.surfaces().surfaces().partition(|one| one.deleted);
        taken.gone = (gone.iter()).map(|one| one.surface_id.clone()).collect();
        let panels = live.into_iter().map(|one| {
            let id = one.surface_id.as_str();
            let operations = operations(one);
            let mut whole = WHOLE.clone();
            whole.process_all(&operations).map_err(|e| refused(&e))?;
            if one.components.is_empty() {
                return Err(refusal(Some(id), "there is nothing in the panel".into()));
            }
            if let Some(why) = forbidden(one) {
                return Err(refusal(Some(id), why));
            }
            Ok(Made {
                surface: id.to_owned(),
                drawn: Drawn {
                    catalog: one.catalog_id.clone().unwrap_or_default(),
                    operations,
                },
                summary: said(one),
                wants_model: one.send_data_model == Some(true),
            })
        });
        taken.panels = panels.collect::<Result<_, _>>()?;
        Ok(taken)
    }

    fn read(&self, surface: &str, shown: &[Value], message: &Value) -> Result<Up, SeiError> {
        let said = from_client(message)?;
        let elsewhere = || invalid("this is about another panel than the one it names");
        if said.surface_id().is_some_and(|id| id != surface) {
            return Err(elsewhere());
        }
        match said.payload {
            RendererPayload::Action(done) => {
                let mut all = EMPTY.clone();
                (all.process_all(shown)).map_err(|e| invalid(e.error.to_string()))?;
                let there = all.surfaces().get(surface).ok_or_else(elsewhere)?;
                let part = there
                    .components
                    .iter()
                    .find(|p| p.id == done.source_component_id);
                let event = part.and_then(|part| part.prop("action"));
                if event.is_none_or(|event| event["event"]["name"] != done.name) {
                    return Err(invalid("there is nothing in this panel that does this"));
                }
                match done.name == PRESS {
                    true => press(done.context),
                    false => Ok(Up::Did { name: done.name }),
                }
            }
            RendererPayload::CallAgentFunction(call) => Ok(Up::Call {
                id: call.function_call_id,
                function: call.call_function.call,
            }),
            RendererPayload::RendererFunctionResponse(answer) => Ok(Up::Answer {
                id: answer.function_call_id,
            }),
            RendererPayload::Error(fault) => Ok(Up::Fault {
                code: fault.code,
                message: fault.message,
            }),
        }
    }

    fn unknown_function(&self, id: &str, function: &str) -> Value {
        json!({ "version": "1.0", "agentFunctionResponse": { "functionCallId": id, "error": {
            "code": "UNKNOWN_FUNCTION", "message": format!("nobody here has the function {function:?}") } } })
    }
}

fn from_client(message: &Value) -> Result<RendererMessage, SeiError> {
    let said = (FROM_CLIENTS.decode_message(message))
        .map_err(|e| invalid(format!("this is no message of A2UI 1.0: {e}")))?;
    match &said.payload {
        // Those are the client's own, and never asked of anybody.
        RendererPayload::CallAgentFunction(call)
            if !call
                .call_function
                .call
                .starts_with(|c: char| c.is_alphabetic() || c == '_') =>
        {
            Err(invalid("a function has a name of its own"))
        }
        _ => Ok(said),
    }
}

/// Every value, with `*` for each entry of a list.
fn leaves(of: &Value, at: String, all: &mut BTreeSet<String>) {
    match of {
        Value::Object(of) if !of.is_empty() => {
            for (key, value) in of {
                let key = key.replace('~', "~0").replace('/', "~1");
                leaves(value, format!("{at}/{key}"), all);
            }
        }
        Value::Array(of) if !of.is_empty() => {
            (of.iter()).for_each(|value| leaves(value, format!("{at}/*"), all));
        }
        _ => {
            all.insert(at);
        }
    }
}

/// Every place that a part of the panel names. One in a part made from a list is below that list,
/// which is named itself.
fn bindings(of: &Value, all: &mut BTreeSet<String>) {
    match of {
        Value::Object(of) => {
            let path = of.get("@path").and_then(Value::as_str);
            all.extend(path.filter(|path| path.starts_with('/')).map(str::to_owned));
            of.values().for_each(|value| bindings(value, all));
        }
        Value::Array(of) => of.iter().for_each(|value| bindings(value, all)),
        _ => {}
    }
}

/// So that a client that knows some Markdown shows it as it is.
fn fenced(text: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}diff\n{text}\n{fence}")
}

/// The one value of a choice comes back as a list, as A2UI has it.
fn press(context: Map<String, Value>) -> Result<Up, SeiError> {
    let mut button = None;
    let mut fields = Map::new();
    for (key, value) in context {
        if key == BUTTON {
            button = value.as_str().map(str::to_owned);
            continue;
        }
        let Some(name) = key.strip_prefix(FIELD) else {
            return Err(invalid(format!("this button takes no {key:?} along")));
        };
        let value = match value {
            Value::Array(mut chosen) if chosen.len() < 2 => chosen.pop(),
            Value::Array(_) => return Err(invalid(format!("only one can be chosen in {name:?}"))),
            value => Some(value),
        };
        if let Some(value) = value {
            fields.insert(name.to_owned(), value);
        }
    }
    let button = button.ok_or_else(|| invalid("this names no button"))?;
    Ok(Up::Press { button, fields })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    /// Every client can be held to the same file.
    #[test]
    fn panels_of_others_are_taken_or_refused_as_the_shared_cases_say() {
        let all = lines(include_str!("../../../conformance/a2ui-1.0/panels.json"));
        let cases = all["cases"].as_array().unwrap();
        assert!(cases.len() > 20);
        for case in cases {
            let name = &case["name"];
            match A2ui.take(case["operations"].as_array().unwrap()) {
                Ok(taken) => {
                    let shown = |one: &Made| {
                        // What it is rebuilt from alone is the same panel again.
                        let again = A2ui.take(&one.drawn.operations).unwrap();
                        assert_eq!(again.panels[0].drawn, one.drawn, "{name}");
                        json!({ "surface": one.surface, "catalog": one.drawn.catalog,
                            "summary": one.summary, "sendDataModel": one.wants_model })
                    };
                    let panels: Vec<_> = taken.panels.iter().map(shown).collect();
                    assert_eq!(json!(panels), case["panels"], "{name}");
                    let none = json!([]);
                    let gone = case.get("gone").unwrap_or(&none);
                    assert_eq!(json!(taken.gone), *gone, "{name}");
                }
                Err(refused) => {
                    let reply = refused.reply.unwrap();
                    let error = match &reply["error"] {
                        Value::Null => &reply["rendererFunctionResponse"]["error"],
                        error => error,
                    };
                    assert_eq!(
                        error["code"], case["error"],
                        "{name}: {}",
                        refused.error.message
                    );
                }
            }
        }
    }

    #[test]
    fn the_official_cases_hold_in_both_directions() {
        let bundle = SchemaBundle::for_version(A2uiVersion::V1_0).unwrap();
        let down = SchemaValidator::new(&bundle, &BTreeMap::new()).unwrap();
        let testing = include_str!("../../../conformance/a2ui-1.0/official/testing_catalog.json");
        let own = SchemaBundle {
            catalog: lines(testing),
            ..bundle
        };
        let own = SchemaValidator::new(&own, &BTreeMap::new()).unwrap();
        let mut checked = [0, 0];
        for file in [
            include_str!("../../../conformance/a2ui-1.0/official/button_checks.json"),
            include_str!("../../../conformance/a2ui-1.0/official/call_agent_function_message.json"),
            include_str!("../../../conformance/a2ui-1.0/official/call_function_message.json"),
            include_str!("../../../conformance/a2ui-1.0/official/checkable_components.json"),
            include_str!("../../../conformance/a2ui-1.0/official/dynamic_value_validation.json"),
            include_str!("../../../conformance/a2ui-1.0/official/function_response.json"),
            include_str!("../../../conformance/a2ui-1.0/official/icon_checks.json"),
            include_str!("../../../conformance/a2ui-1.0/official/initial_state_validation.json"),
            include_str!("../../../conformance/a2ui-1.0/official/renderer_messages.json"),
            include_str!("../../../conformance/a2ui-1.0/official/tabs_checks.json"),
            include_str!("../../../conformance/a2ui-1.0/official/text_variants.json"),
        ] {
            let suite = lines(file);
            let down = if suite["catalog"].is_null() {
                &down
            } else {
                &own
            };
            for case in suite["tests"].as_array().unwrap() {
                let (schema, data) = (&case["schema"], &case["data"]);
                let schema = schema.as_str().or(suite["schema"].as_str()).unwrap();
                let taken = match schema {
                    "agent_to_renderer.json" => {
                        checked[0] += 1;
                        down.validate_message(data).is_ok()
                    }
                    "renderer_to_agent.json" => {
                        checked[1] += 1;
                        from_client(data).is_ok()
                    }
                    _ => continue,
                };
                assert_eq!(json!(taken), case["valid"], "{}", case["description"]);
            }
        }
        assert!(checked[0] > 40 && checked[1] > 10, "{checked:?}");
        let form =
            include_str!("../../../conformance/a2ui-1.0/official/contact_form_example.jsonl");
        let mut form: Vec<Value> = form.lines().map(lines).collect();
        let over = form.pop().unwrap();
        assert!(!over["deleteSurface"].is_null());
        let made = A2ui.take(&form).unwrap().panels;
        assert!(made.len() == 1 && made[0].summary != NOTHING, "{made:?}");
        form.push(over);
        let taken = A2ui.take(&form).unwrap();
        assert!(taken.panels.is_empty() && taken.gone.len() == 1);
    }

    #[test]
    fn a_panel_of_others_has_an_end() {
        let make = |parts: Vec<Value>| {
            json!({ "version": "1.0", "createSurface": { "surfaceId": "s", "catalogId": BASIC,
                "components": parts } })
        };
        let text = |id: String, text: &str| json!({ "id": id, "component": "Text", "text": text });
        let many = |count: usize| {
            let ids: Vec<_> = (0..count).map(|n| format!("t{n}")).collect();
            let root = json!({ "id": "root", "component": "Column", "children": ids });
            let parts = ids.into_iter().map(|id| text(id, "x"));
            A2ui.take(&[make([root].into_iter().chain(parts).collect())])
        };
        assert!(many(PARTS - 1).is_ok());
        assert!(many(PARTS).is_err());

        let long = "é".repeat(SUMMARY * 2);
        let one = make(vec![text("root".into(), &long)]);
        let made = A2ui.take(std::slice::from_ref(&one)).unwrap().panels;
        assert_eq!(made[0].summary.chars().count(), SUMMARY + 1);

        let change = json!({ "version": "1.0", "updateDataModel": { "surfaceId": "s",
            "path": "/n", "value": 1 } });
        let with = |count: usize| {
            let changes = std::iter::repeat_n(change.clone(), count);
            let all: Vec<_> = [one.clone()].into_iter().chain(changes).collect();
            A2ui.take(&all)
        };
        assert!(with(OPERATIONS - 1).is_ok());
        assert!(with(OPERATIONS).is_err());
    }

    fn plugin_panel() -> Panel {
        let body = json!([
            { "kind": "text", "text": "2 failed", "tone": "bad" },
            { "kind": "facts", "facts": [["Branch", "main"]] },
            { "kind": "list", "items": [{ "title": "lint", "detail": "3 lines", "tone": "warn" }, { "title": "unit" }] },
            { "kind": "group", "title": "Again", "body": [
                { "kind": "field", "name": "why", "label": "Why", "takes": "text", "value": "it was flaky" },
                { "kind": "field", "name": "size", "label": "Size", "takes": "choice", "options": ["s", "l"], "value": "l" },
                { "kind": "field", "name": "where", "label": "Where", "takes": "choice", "options": ["here", "there"] },
                { "kind": "field", "name": "clean", "label": "Clean", "takes": "switch" },
                { "kind": "button", "label": "Build", "does": "ci.build", "input": { "secret-ish": 1 },
                  "with": ["why", "size", "where", "clean"] }] },
        ]);
        let panel = json!({ "summary": "2 of 9 failed", "body": body });
        serde_json::from_value(panel).unwrap()
    }

    fn pressed(context: Value) -> Value {
        json!({ "version": "1.0", "action": { "name": PRESS, "surfaceId": "sfc_1",
            "sourceComponentId": "part_3_4", "timestamp": "2026-12-23T12:00:00Z", "context": context } })
    }

    #[test]
    fn all_six_parts_of_a_plugins_panel_come_out_in_the_basic_catalog_and_back() {
        let panel = plugin_panel();
        let ids = ["btn_1".to_owned()];
        let scene = Scene::Panel {
            panel: &panel,
            buttons: &ids,
        };
        let drawn = A2ui.draw("sfc_1", &scene, &A2ui.catalogs()).unwrap();
        let create = &drawn.operations[0]["createSurface"];
        assert_eq!(
            (drawn.catalog.as_str(), &create["sendDataModel"]),
            (BASIC, &json!(false))
        );
        let golden = lines(include_str!(
            "../../../conformance/a2ui-1.0/plugin-panel.json"
        ));
        assert_eq!(golden["panel"], json!(panel));
        assert_eq!(
            golden["operations"],
            json!(drawn.operations),
            "{}",
            json!(drawn.operations)
        );
        // What the button does with is the plugin's and stays here.
        assert!(!json!(drawn.operations).to_string().contains("secret-ish"));

        WHOLE.clone().process_all(&drawn.operations).unwrap();

        let read = |context| A2ui.read("sfc_1", &drawn.operations, &pressed(context));
        let given = json!({ "button": "btn_1", "field.why": "[1]", "field.size": ["s"], "field.where": [],
            "field.clean": true });
        let Up::Press { button, fields } = read(given).unwrap() else {
            panic!("a press")
        };
        assert_eq!(button, "btn_1");
        assert_eq!(
            json!(fields),
            json!({ "why": "[1]", "size": "s", "clean": true })
        );
        for wrong in [
            json!({ "button": "btn_1", "field.size": ["s", "l"] }),
            json!({ "button": "btn_1", "input": "x" }),
            json!({ "field.size": ["s"] }),
        ] {
            assert!(read(wrong.clone()).is_err(), "{wrong}");
        }
        let mut other = pressed(json!({ "button": "btn_1" }));
        other["action"]["sourceComponentId"] = json!("part_0");
        assert!(A2ui.read("sfc_1", &drawn.operations, &other).is_err());
        let one = pressed(json!({ "button": "btn_1" }));
        assert!(A2ui.read("sfc_2", &drawn.operations, &one).is_err());
        let mut elsewhere = one.clone();
        elsewhere["action"]["surfaceId"] = json!("sfc_2");
        assert!(A2ui.read("sfc_1", &drawn.operations, &elsewhere).is_err());
        let mut old = one.clone();
        old["version"] = json!("v0.9");
        assert!(A2ui.read("sfc_1", &drawn.operations, &old).is_err());
    }

    #[test]
    fn a_client_gets_only_what_it_can_draw() {
        let mut panel = plugin_panel();
        let scene = |panel| Scene::Panel {
            panel,
            buttons: &[],
        };
        panel.body.push(json!({ "kind": "chart", "of": "later" }));
        let drawn = A2ui.draw("s", &scene(&panel), &[BASIC.to_owned()]).unwrap();
        let parts = &drawn.operations[0]["createSurface"]["components"];
        assert_eq!(parts.as_array().unwrap().len(), 2);
        assert_eq!(parts[0]["text"], "2 of 9 failed");

        let patch = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-```\n+b";
        let diff = Scene::Diff {
            title: "x",
            patch,
            truncated: true,
        };
        let details = ["to acme/api".to_owned()];
        let approval = Scene::Approval {
            gate: "gat_1",
            title: "Push it?",
            details: &details,
        };
        for (scene, part) in [(&diff, "Diff"), (&approval, APPROVAL)] {
            for (can, catalog) in [([SEI, BASIC].as_slice(), SEI), (&[BASIC], BASIC)] {
                let can: Vec<_> = can.iter().map(|&id| id.to_owned()).collect();
                let drawn = A2ui.draw("s", scene, &can).unwrap();
                assert_eq!(drawn.catalog, catalog);
                WHOLE.clone().process_all(&drawn.operations).unwrap();
                let text = json!(drawn.operations).to_string();
                assert_eq!(text.contains(part), catalog == SEI, "{text}");
                // Three of them in the text do not end what is around it.
                let fenced = part == "Diff" && catalog == BASIC;
                assert_eq!(text.contains("````diff"), fenced, "{text}");
                // Nothing in it can be used.
                assert!(!text.contains("\"action\""));
            }
            assert_eq!(A2ui.draw("s", scene, &[]), None);
        }
        let can = |given: Value| A2ui.understood(&given);
        let some =
            json!({ "1.0": { "supportedCatalogIds": ["https://example.com/c.json", BASIC] } });
        assert_eq!(can(some).unwrap(), [BASIC]);
        for old in [
            json!({ "v0.9": { "supportedCatalogIds": [BASIC] } }),
            json!([BASIC]),
        ] {
            assert!(can(old.clone()).is_err(), "{old}");
        }
    }
}
