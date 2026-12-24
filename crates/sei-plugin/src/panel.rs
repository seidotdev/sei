//! A panel: what a plugin has to show, in a few plain parts that each client draws in its own way.
//! A button has the plugin do something it offers. It cannot approve anything, and it reaches
//! nothing else in Sei.
use crate::{Invalid, manifest::Manifest, manifest::named, no};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// Of all that a panel says, in bytes.
const MOST: usize = 256 << 10;
const PARTS: usize = 200;
pub const BUTTONS: usize = 50;
const DEPTH: usize = 4;
/// Of what is typed into a field, in characters.
const TYPED: usize = 4000;

/// What a plugin answers when its panel is opened.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Panel {
    /// All that matters, for a client that cannot draw the rest.
    pub summary: String,
    /// Changes when what the buttons are about does. Without it, any change of the panel counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Parts, see [`Part`]. A later version of the contract can have more kinds of them.
    #[serde(default)]
    pub body: Vec<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tone: Option<Tone>,
    },
    /// Names and what they are.
    Facts {
        facts: Vec<(String, String)>,
    },
    List {
        items: Vec<Item>,
    },
    /// Something to type or choose. A button takes it along if it names it.
    Field(Field),
    Button(Button),
    Group {
        title: String,
        body: Vec<Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub label: String,
    pub takes: Takes,
    /// What there is to choose from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Takes {
    Text,
    Choice,
    Switch,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Button {
    pub label: String,
    /// One of the things in `provides` of the same plugin.
    pub does: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub input: Map<String, Value>,
    /// The fields that it adds to that, by their names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
}

/// The part, or nothing if this version of the contract has none of its kind.
pub fn part(of: &Value) -> Result<Option<Part>, Invalid> {
    const KNOWN: [&str; 6] = ["text", "facts", "list", "field", "button", "group"];
    match of["kind"].as_str() {
        None => no("a part of the panel has no kind"),
        Some(kind) if !KNOWN.contains(&kind) => Ok(None),
        Some(kind) => (serde_json::from_value(of.clone()).map(Some))
            .map_err(|e| Invalid(format!("a part of the panel, {kind}, cannot be used: {e}"))),
    }
}

/// Whether all parts are of kinds that this version of the contract has. If not, show the summary
/// and nothing else.
pub fn known(body: &[Value]) -> bool {
    body.iter().all(|one| match part(one) {
        Ok(Some(Part::Group { body, .. })) => known(&body),
        Ok(Some(_)) => true,
        _ => false,
    })
}

/// What can be done in a panel.
#[derive(Debug, Default, PartialEq)]
pub struct Controls {
    pub fields: BTreeMap<String, Field>,
    /// In the order of the panel.
    pub buttons: Vec<Button>,
}

impl Panel {
    /// Read what the plugin answered, and make sure that it stays inside of what it is.
    pub fn read(said: &Value, of: &Manifest) -> Result<(Self, Controls), Invalid> {
        if said.to_string().len() > MOST {
            return no("the panel is larger than 256 KB");
        }
        let panel: Self = serde_json::from_value(said.clone())
            .map_err(|e| Invalid(format!("this is no panel: {e}")))?;
        if !(1..=2000).contains(&panel.summary.chars().count()) {
            return no("a panel has a summary of 1 to 2000 characters");
        }
        let mut found = Controls::default();
        let mut parts = 0;
        look(&panel.body, 1, &mut parts, &mut found)?;
        for button in &found.buttons {
            if !of.provides.contains_key(&button.does) {
                return no(format!(
                    "the button {:?} wants {:?}, which the plugin does not offer",
                    button.label, button.does
                ));
            }
            let mut with = button.with.iter();
            if let Some(name) = with
                .find(|name| !found.fields.contains_key(*name) || button.input.contains_key(*name))
            {
                return no(format!(
                    "the button {:?} cannot take {name:?} along",
                    button.label
                ));
            }
        }
        Ok((panel, found))
    }
}

fn look(
    body: &[Value],
    depth: usize,
    parts: &mut usize,
    found: &mut Controls,
) -> Result<(), Invalid> {
    *parts += body.len();
    if depth > DEPTH || *parts > PARTS {
        return no("a panel has at most 200 parts, in groups that are at most 3 deep");
    }
    for one in body {
        match part(one)? {
            Some(Part::Group { body, .. }) => look(&body, depth + 1, parts, found)?,
            Some(Part::Field(field)) => {
                let (name, takes) = (field.name.clone(), field.takes);
                if !named(&name) || (takes == Takes::Choice) == field.options.is_empty() {
                    return no(format!("the field {name:?} cannot be used"));
                }
                if found.fields.insert(name.clone(), field).is_some() {
                    return no(format!("the field {name:?} is there twice"));
                }
            }
            Some(Part::Button(button)) => found.buttons.push(button),
            _ => {}
        }
    }
    match found.buttons.len() > BUTTONS {
        true => no("a panel has at most 50 buttons"),
        false => Ok(()),
    }
}

impl Controls {
    /// What the button asks for, with what the user gave in the fields that it takes along.
    pub fn input(&self, button: &Button, given: &Map<String, Value>) -> Result<Value, Invalid> {
        if let Some(name) = given.keys().find(|name| !button.with.contains(name)) {
            return no(format!("this button takes no {name:?} along"));
        }
        let mut input = button.input.clone();
        for name in &button.with {
            let Some(field) = self.fields.get(name) else {
                return no(format!("there is no field {name:?}"));
            };
            let value = given.get(name).or(field.value.as_ref());
            let good = match (field.takes, value) {
                (Takes::Text, Some(Value::String(text))) => text.chars().count() <= TYPED,
                (Takes::Choice, Some(Value::String(text))) => field.options.contains(text),
                (Takes::Switch, Some(Value::Bool(_))) => true,
                _ => false,
            };
            match value {
                Some(value) if good => input.insert(name.clone(), value.clone()),
                _ => return no(format!("{name:?} has nothing that fits there")),
            };
        }
        Ok(json!(input))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin() -> Manifest {
        let offer =
            json!({ "version": 1, "about": "a", "effect": "write", "input": {}, "output": {} });
        let text = json!({ "sei_plugin": "1.0", "id": "a/b", "version": "1", "source": "https://example.com/b",
            "about": "a", "run": { "any": "r" }, "provides": { "ci.build": offer },
            "files": { "r": { "sha256": "0".repeat(64), "size": 1, "executable": true } } });
        Manifest::read(text.to_string().as_bytes()).unwrap()
    }

    fn read(body: Value) -> Result<(Panel, Controls), Invalid> {
        Panel::read(&json!({ "summary": "2 failed", "body": body }), &plugin())
    }

    #[test]
    fn a_button_only_does_what_its_own_plugin_offers_with_what_the_user_can_see() {
        let button = |more: Value| {
            let mut one = json!({ "kind": "button", "label": "Build", "does": "ci.build", "input": { "on": "main" }, "with": ["why", "size"] });
            (one.as_object_mut().unwrap()).extend(more.as_object().unwrap().clone());
            json!([
                { "kind": "group", "title": "Again", "body": [
                    { "kind": "field", "name": "why", "label": "Why", "takes": "text", "value": "" },
                    { "kind": "field", "name": "size", "label": "Size", "takes": "choice", "options": ["s", "l"] }] },
                one])
        };
        let (_, controls) = read(button(json!({}))).unwrap();
        let input = |given: Value| {
            controls
                .input(&controls.buttons[0], given.as_object().unwrap())
                .ok()
        };
        assert_eq!(
            input(json!({ "size": "l" })),
            Some(json!({ "on": "main", "why": "", "size": "l" }))
        );
        for given in [
            json!({}),
            json!({ "size": "xl" }),
            json!({ "size": true }),
            json!({ "size": "s", "on": "release" }),
            json!({ "size": "s", "why": "x".repeat(4001) }),
        ] {
            assert_eq!(input(given.clone()), None, "{given}");
        }
        for wrong in [
            json!({ "does": "gate.resolve" }),
            json!({ "with": ["other"] }),
            json!({ "input": { "why": "hidden" } }),
            json!({ "input": "all" }),
        ] {
            assert!(read(button(wrong.clone())).is_err(), "{wrong}");
        }
    }

    #[test]
    fn what_a_later_contract_adds_is_no_fault_and_leaves_the_summary() {
        let chart =
            json!({ "kind": "chart", "does": "ci.build", "body": [{ "kind": "button" }], "x": 1 });
        for body in [
            json!([chart]),
            json!([{ "kind": "group", "title": "a", "body": [chart] }]),
        ] {
            let (panel, controls) = read(body).unwrap();
            assert!(!known(&panel.body) && controls == Controls::default());
        }
        let (panel, _) = read(json!([{ "kind": "text", "text": "a", "later": 1 }])).unwrap();
        assert!(known(&panel.body));
        for body in [
            json!([{ "text": "a" }]),
            json!([{ "kind": "text" }]),
            json!([{ "kind": "text", "text": "x".repeat(256 << 10) }]),
            json!(vec![json!({ "kind": "text", "text": "a" }); 201]),
            json!(vec![
                json!({ "kind": "button", "label": "a", "does": "ci.build" });
                51
            ]),
            json!([{ "kind": "field", "name": "a", "label": "a", "takes": "choice" }]),
            json!(vec![
                json!({ "kind": "field", "name": "a", "label": "a", "takes": "text" });
                2
            ]),
        ] {
            assert!(read(body).is_err());
        }
        let deep = |n| {
            (0..n).fold(
                json!([]),
                |body, _| json!([{ "kind": "group", "title": "a", "body": body }]),
            )
        };
        assert!(read(deep(3)).is_ok() && read(deep(4)).is_err());
        assert!(Panel::read(&json!({ "body": [] }), &plugin()).is_err());
    }
}
