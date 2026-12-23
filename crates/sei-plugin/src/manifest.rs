//! `plugin.json`: all that a plugin is and wants, to be read before any of its code runs.
use crate::{
    CONTRACT, Invalid,
    harness::{Harness, Speaks},
    hook, no,
    request::Request,
    schema,
    workflow::Workflow,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const NAME: &str = "plugin.json";
/// Of the manifest itself, in bytes.
pub const MOST: usize = 1 << 20;
const FILES: usize = 1000;
const SIZE: u64 = 512 << 20;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// The version of the contract it was made for, such as `1.0`.
    pub sei_plugin: String,
    /// The same for all versions of it.
    pub id: String,
    pub version: String,
    /// Where its author publishes it.
    pub source: String,
    pub about: String,
    /// Members of this manifest without which it must not be used. A Sei that does not know one of
    /// them refuses the plugin.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub requires: BTreeSet<String>,
    /// The program to start, by system, such as `linux-x86_64`, or `any` for a script.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub run: BTreeMap<String, String>,
    /// What of the project it can see.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub access: BTreeSet<Access>,
    /// What others can ask it for, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provides: BTreeMap<String, Capability>,
    /// What it asks other plugins of the project for, with the version of each.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub needs: BTreeMap<String, u32>,
    /// Work that it can carry on from one event to the next, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workflows: BTreeMap<String, Workflow>,
    /// What it wants to be asked before, or told after, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hooks: BTreeMap<String, hook::Hook>,
    /// Coding agents that it makes known to Sei, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, Harness>,
    /// Requests to services outside that it wants sent, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub requests: BTreeMap<String, Request>,
    /// What it can show in every client, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub panels: BTreeMap<String, Shows>,
    /// What it wants to keep for itself from one call to the next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeps: Option<Keeps>,
    /// Everything in the package, by its path.
    pub files: BTreeMap<String, File>,
    /// What only a later version of the contract explains.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Access {
    /// The files of the project's checkout, only to read.
    #[serde(rename = "project.files")]
    ProjectFiles,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shows {
    pub version: u32,
    pub about: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Keeps {
    /// Goes up when it can no longer read what an earlier package kept.
    pub version: u32,
    pub about: String,
}

/// One thing that a plugin does when it is asked to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    /// Goes up when what was a right question or a right answer before no longer is.
    pub version: u32,
    pub about: String,
    pub effect: Effect,
    /// JSON Schemas, as far as [`schema`] goes.
    pub input: Value,
    pub output: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// It changes nothing.
    Read,
    Write,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

/// The system this was built for, as `run` names it.
pub fn system() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

impl Manifest {
    /// Read one, and make sure that it means something.
    pub fn read(text: &[u8]) -> Result<Self, Invalid> {
        if text.len() > MOST {
            return no("plugin.json is larger than 1 MB");
        }
        #[derive(Deserialize)]
        struct Version {
            sei_plugin: String,
        }
        // First, because everything else can differ in another major version.
        let version: Version = serde_json::from_slice(text)
            .map_err(|_| Invalid("plugin.json does not say `\"sei_plugin\": \"1.0\"`".into()))?;
        made_for(&version.sei_plugin)?;
        let manifest: Self = serde_json::from_slice(text)
            .map_err(|e| Invalid(format!("plugin.json cannot be used: {e}")))?;
        manifest.check()?;
        Ok(manifest)
    }

    fn check(&self) -> Result<(), Invalid> {
        if let Some(name) = (self.requires.iter()).find(|name| !KNOWN.contains(&name.as_str())) {
            return no(format!(
                "it needs {name:?}, which this version of Sei does not have; upgrade Sei"
            ));
        }
        let name = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        if !(1..=100).contains(&self.id.len())
            || !(self.id.split(['.', '/', '-']))
                .all(|part| !part.is_empty() && part.chars().all(name))
        {
            return no(
                "its id has 1 to 100 lower-case letters and digits, with `.`, `/` or `-` between them",
            );
        }
        if !(1..=64).contains(&self.version.len())
            || !self
                .version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c))
        {
            return no("its version is a short text such as 1.2.0");
        }
        let place = self.source.strip_prefix("https://").unwrap_or_default();
        if !(1..=300).contains(&place.len())
            || place.starts_with('/')
            || !(place.chars()).all(|c| c.is_ascii_graphic() && !"@?#\\".contains(c))
        {
            return no("its source is an https address without a login or a query");
        }
        text(&self.about, "the plugin")?;
        self.check_files()?;
        for (system, file) in &self.run {
            if !self.files.get(file).is_some_and(|file| file.executable) {
                return no(format!(
                    "what it starts on {system}, {file:?}, is no program in it"
                ));
            }
        }
        for (name, capability) in &self.provides {
            if !named(name) {
                return no(format!(
                    "{name:?} is no name for something it offers; use one such as ci.check"
                ));
            }
            if capability.version == 0 {
                return no(format!("{name} has no version"));
            }
            text(&capability.about, name)?;
            for schema in [&capability.input, &capability.output] {
                schema::check(schema).map_err(|e| Invalid(format!("{name}: {e}")))?;
            }
        }
        for (name, version) in &self.needs {
            if !named(name) || *version == 0 || self.provides.contains_key(name) {
                return no(format!("it cannot need {name:?} {version}"));
            }
        }
        for (name, workflow) in &self.workflows {
            if !named(name) || workflow.version == 0 || self.provides.contains_key(name) {
                return no(format!(
                    "{name:?} cannot be the name of a workflow, or has no version"
                ));
            }
            text(&workflow.about, name)?;
        }
        for (name, hook) in &self.hooks {
            let taken = self.provides.contains_key(name) || self.workflows.contains_key(name);
            if !named(name) || hook.version == 0 || taken || hook.on.is_empty() {
                return no(format!(
                    "{name:?} cannot be the name of a hook, or has no version or nothing in `on`"
                ));
            }
            text(&hook.about, name)?;
        }
        for (name, harness) in &self.harnesses {
            let taken = self.provides.contains_key(name)
                || self.workflows.contains_key(name)
                || self.hooks.contains_key(name);
            if !named(name) || harness.version == 0 || taken {
                return no(format!(
                    "{name:?} cannot be the name of a harness, or has no version"
                ));
            }
            text(&harness.about, name)?;
            harness.check(name)?;
        }
        for (name, panel) in &self.panels {
            let taken = self.provides.contains_key(name)
                || self.workflows.contains_key(name)
                || self.hooks.contains_key(name)
                || self.harnesses.contains_key(name);
            if !named(name) || panel.version == 0 || taken {
                return no(format!(
                    "{name:?} cannot be the name of a panel, or has no version"
                ));
            }
            text(&panel.about, name)?;
        }
        for (nth, (name, request)) in self.requests.iter().enumerate() {
            if !named(name) || request.version == 0 {
                return no(format!(
                    "{name:?} cannot be the name of a request, or has no version"
                ));
            }
            text(&request.about, name)?;
            request.check(name)?;
            let mut before = self.requests.iter().take(nth);
            if let Some((other, _)) = before.find(|(_, before)| !request.apart(before)) {
                return no(format!(
                    "{name} could be the same request as {other}, so allowing one would allow both"
                ));
            }
        }
        if let Some(keeps) = &self.keeps {
            if keeps.version == 0 {
                return no("what it keeps has no version");
            }
            text(&keeps.about, "what it keeps")?;
        }
        let nothing =
            self.provides.is_empty() && self.workflows.is_empty() && self.hooks.is_empty();
        let nothing = nothing && self.panels.is_empty();
        let mut harnesses = self.harnesses.values();
        let nothing = nothing && !harnesses.any(|h| h.speaks == Speaks::Own);
        if self.run.is_empty() && !nothing {
            return no("it offers something, but has no program to do it");
        }
        Ok(())
    }

    fn check_files(&self) -> Result<(), Invalid> {
        if self.files.len() > FILES {
            return no("it has more than 1000 files");
        }
        let mut size = 0_u64;
        let mut before: Option<String> = None;
        // Sorted so that a folder comes right before what is in it. Some disks take names for the
        // same that differ in case only.
        let mut paths: Vec<_> = self.files.keys().map(|path| path.to_lowercase()).collect();
        paths.sort_by(|a, b| a.split('/').cmp(b.split('/')));
        for path in paths {
            if before.is_some_and(|before| {
                (path.strip_prefix(&before))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }) {
                return no(format!("{path:?} is twice in it"));
            }
            before = Some(path);
        }
        for (path, file) in &self.files {
            if !inside(path) || path.eq_ignore_ascii_case(NAME) {
                return no(format!("{path:?} is no path for a file of a plugin"));
            }
            if file.sha256.len() != 64
                || !(file.sha256.bytes()).all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return no(format!("{path} has no SHA-256 digest"));
            }
            size = size.saturating_add(file.size);
        }
        match size > SIZE {
            true => no("it is larger than 512 MB"),
            false => Ok(()),
        }
    }

    /// The program for `system`, if it has one.
    pub fn program(&self, system: &str) -> Option<&str> {
        let found = self.run.get(system).or_else(|| self.run.get("any"));
        found.map(String::as_str)
    }

    /// What it does if it is asked for `name`. A step of a workflow, a hook and a panel change
    /// nothing by themselves.
    pub fn does(&self, name: &str) -> Option<Capability> {
        let looks = |version: u32, about: &str| Capability {
            version,
            about: about.to_owned(),
            effect: Effect::Read,
            input: json!({}),
            output: json!({ "type": "object" }),
        };
        let step = |workflow: &Workflow| looks(workflow.version, &workflow.about);
        let hook = |hook: &hook::Hook| looks(hook.version, &hook.about);
        (self.provides.get(name).cloned())
            .or_else(|| self.workflows.get(name).map(step))
            .or_else(|| self.hooks.get(name).map(hook))
            .or_else(|| (self.panels.get(name)).map(|panel| looks(panel.version, &panel.about)))
    }

    /// All that it gets once it is approved, one in each line. A later version that asks for a line
    /// more has to be approved for that.
    pub fn asks(&self) -> BTreeSet<String> {
        let access = self.access.iter().map(|access| match access {
            Access::ProjectFiles => "read the files of the project".to_owned(),
        });
        let provides = self.provides.iter().map(|(name, capability)| {
            let does = match capability.effect {
                Effect::Read => "which changes nothing",
                Effect::Write => "which can change things",
            };
            format!("offer {name} {}, {does}", capability.version)
        });
        let needs = (self.needs.iter())
            .map(|(name, version)| format!("use {name} {version} of another plugin"));
        let workflows = (self.workflows.iter())
            .map(|(name, workflow)| format!("say what comes next in {name} {}", workflow.version));
        let hooks = self.hooks.iter().map(|(name, hook)| {
            let on: Vec<_> = hook.on.iter().map(|act| act.name()).collect();
            let does = match hook.does {
                hook::Does::Veto => "say no before each",
                hook::Does::Observe => "be told of each",
            };
            format!("{does} {} as {name} {}", on.join(", "), hook.version)
        });
        let harnesses = self.harnesses.iter().map(|(name, harness)| {
            let what = json!([harness.command, harness.args, harness.env]);
            format!(
                "have agents work with your program {} as {name} {}, started with {what}",
                harness.command, harness.version
            )
        });
        let requests = self.requests.iter().map(|(name, one)| one.asks(name));
        let keeps = self.keeps.iter().map(|keeps| {
            format!(
                "keep up to 4 MB for itself, in form {}: {}",
                keeps.version, keeps.about
            )
        });
        let panels = self.panels.iter().map(|(name, panel)| {
            format!("show the panel {name} {}: {}", panel.version, panel.about)
        });
        access
            .chain(panels)
            .chain(keeps)
            .chain(requests)
            .chain(harnesses)
            .chain(provides)
            .chain(needs)
            .chain(workflows)
            .chain(hooks)
            .collect()
    }
}

const KNOWN: [&str; 10] = [
    "run",
    "access",
    "provides",
    "needs",
    "workflows",
    "hooks",
    "harnesses",
    "requests",
    "keeps",
    "panels",
];

/// Whether this version of the contract covers one that a plugin was made for.
fn made_for(version: &str) -> Result<(), Invalid> {
    let number = |text: &str| {
        let plain = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        plain.then(|| text.parse::<u32>().ok()).flatten()
    };
    let major = version.split_once('.').and_then(|(major, minor)| {
        number(minor)?;
        number(major)
    });
    match major {
        Some(major) if major == CONTRACT.0 => Ok(()),
        Some(major) if major > CONTRACT.0 => no(format!(
            "it was made for version {version} of the plugin contract; this Sei has {}.{}, so upgrade Sei",
            CONTRACT.0, CONTRACT.1
        )),
        Some(_) => no(format!(
            "it was made for version {version} of the plugin contract, which Sei no longer supports"
        )),
        None => no("its sei_plugin is no version such as 1.0"),
    }
}

/// Parts of small letters, digits, `_` and `-`, with dots between them.
pub fn named(name: &str) -> bool {
    let part = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_lowercase())
            && (part.chars())
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
    };
    name.len() <= 64 && name.split('.').all(part)
}

fn inside(path: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty()
            && !part.ends_with('.')
            && (part.chars()).all(|c| c.is_ascii_alphanumeric() || "._+-@".contains(c))
    };
    path.len() <= 200 && path.split('/').all(part)
}

fn text(text: &str, of: &str) -> Result<(), Invalid> {
    match (1..=500).contains(&text.chars().count()) && !text.chars().any(char::is_control) {
        true => Ok(()),
        false => no(format!(
            "say in one line, of at most 500 characters, what {of} is about"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin() -> Value {
        let file = |executable: bool| json!({ "sha256": "0".repeat(64), "size": 3, "executable": executable });
        json!({
            "sei_plugin": "1.0", "id": "example/ci", "version": "1.2.0",
            "source": "https://example.com/ci", "about": "Reads what CI says",
            "run": { "any": "bin/ci" }, "access": ["project.files"],
            "provides": { "ci.check": { "version": 1, "about": "How a check went", "effect": "read",
                "input": { "type": "object" }, "output": { "type": "string" } } },
            "files": { "bin/ci": file(true), "lib/a.py": file(false) }
        })
    }

    fn read(change: impl FnOnce(&mut Value)) -> Result<Manifest, Invalid> {
        let mut plugin = plugin();
        change(&mut plugin);
        Manifest::read(plugin.to_string().as_bytes())
    }

    #[test]
    fn a_later_minor_version_is_used_as_far_as_nothing_in_it_has_to_be_understood() {
        assert_eq!(read(|_| ()).unwrap().unknown, BTreeMap::new());
        let later = |p: &mut Value| {
            p["sei_plugin"] = json!("1.9");
            p["lamps"] = json!({ "main": 1 });
        };
        let known = read(later).unwrap();
        assert_eq!(known.unknown.keys().collect::<Vec<_>>(), ["lamps"]);
        // What this version cannot explain is refused where it could matter.
        for (change, why) in [
            (json!({ "sei_plugin": "2.0" }), "upgrade Sei"),
            (json!({ "sei_plugin": "0.9" }), "no longer supports"),
            (json!({ "sei_plugin": "1" }), "no version"),
            (
                json!({ "lamps": {}, "requires": ["lamps"] }),
                "needs \"lamps\"",
            ),
            (json!({ "access": ["project.files", "home"] }), "home"),
        ] {
            let said = read(|p| {
                p.as_object_mut()
                    .unwrap()
                    .extend(change.as_object().unwrap().clone());
            });
            assert!(
                said.clone().unwrap_err().0.contains(why),
                "{change}: {said:?}"
            );
        }
        for (key, value) in [("effect", json!("ask")), ("only_with", json!("mfa"))] {
            assert!(
                read(|p| p["provides"]["ci.check"][key] = value).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn a_harness_is_a_program_of_the_user_that_gets_no_way_around_its_sandbox() {
        let good = json!({ "version": 1, "about": "Acme's agent", "speaks": "acp",
            "command": "acme", "args": ["acp", "--port", "{port}"],
            "env": { "ACME_KEY": "{key}" }, "models": ["messages"] });
        let with = |change: Value| {
            let mut harness = good.clone();
            harness
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            read(|p| {
                p["harnesses"] = json!({ "acme": harness });
                // It needs no program of its own for this.
                p["provides"] = json!({});
                p["run"] = json!({});
            })
        };
        let asks = with(json!({})).unwrap().asks();
        assert!(asks.iter().any(|ask| ask.contains("{port}")), "{asks:?}");
        for change in [
            json!({ "command": "/tmp/acme" }),
            json!({ "command": "../acme" }),
            json!({ "command": "-acme" }),
            json!({ "command": "sh acme" }),
            json!({ "env": { "PATH": "/tmp" } }),
            json!({ "env": { "LD_PRELOAD": "/tmp/x.so" } }),
            json!({ "env": { "SEI_PROXY": "{}" } }),
            json!({ "env": { "GIT_CONFIG_COUNT": "0" } }),
            json!({ "env": { "A=B": "c" } }),
            json!({ "models": [] }),
            json!({ "models": ["mine"] }),
            json!({ "speaks": "telnet" }),
            // Nothing is there to translate it.
            json!({ "speaks": "own" }),
            json!({ "version": 0 }),
            json!({ "trusted": true }),
        ] {
            assert!(with(change.clone()).is_err(), "{change}");
        }
        assert!(read(|p| p["harnesses"] = json!({ "ci.check": good })).is_err());
    }

    #[test]
    fn what_it_keeps_and_has_sent_is_told_plainly() {
        let keeps = |of: Value| read(|p| p["keeps"] = of).map(|manifest| manifest.asks());
        let asks = keeps(json!({ "version": 2, "about": "How far it read" })).unwrap();
        assert!(asks.contains("keep up to 4 MB for itself, in form 2: How far it read"));
        assert!(keeps(json!({ "version": 0, "about": "a" })).is_err());
        assert!(keeps(json!({ "version": 1, "about": "a\nb" })).is_err());

        let one = |url: &str| {
            json!({ "version": 1, "about": "a", "method": "POST", "url": url,
                "headers": { "idempotency-key": "{operation}" },
                "input": { "type": "object", "additionalProperties": false } })
        };
        let two = |url: &str| {
            let first = one("https://example.com/a");
            read(|p| p["requests"] = json!({ "one": first, "two": one(url) }))
        };
        two("https://example.com/b").unwrap();
        let said = two("https://example.com/a").unwrap_err();
        assert!(said.0.contains("allow both"), "{said}");
    }

    #[test]
    fn what_is_in_a_package_has_one_plain_place_in_it() {
        for path in [
            "../x",
            "/x",
            "a//b",
            "a/./b",
            "",
            "a\\b",
            "a:b",
            "a/",
            "plugin.json",
            "Plugin.JSON",
            "x.",
        ] {
            let file = json!({ "sha256": "0".repeat(64), "size": 1 });
            assert!(read(|p| p["files"][path] = file).is_err(), "{path}");
        }
        for twice in ["BIN/ci", "bin", "bin/ci/more"] {
            let file = json!({ "sha256": "0".repeat(64), "size": 1 });
            let said = read(|p| p["files"][twice] = file).unwrap_err();
            assert!(said.0.contains("twice"), "{twice}: {said}");
        }
        for (path, change) in [
            ("/files/bin~1ci/sha256", json!("abc")),
            ("/files/bin~1ci/size", json!(600_u64 << 20)),
            ("/files/bin~1ci/executable", json!(false)),
            ("/run/any", json!("lib/a.py")),
            ("/run", json!({})),
            ("/id", json!("a b")),
            ("/id", json!("a..b")),
            ("/source", json!("http://example.com")),
            ("/source", json!("https://me:key@example.com")),
            ("/about", json!("two\nlines")),
            ("/provides/ci.check/version", json!(0)),
            (
                "/provides/ci.check/input",
                json!({ "$ref": "https://example.com" }),
            ),
        ] {
            let said = read(|p| *p.pointer_mut(path).unwrap() = change.clone());
            assert!(said.is_err(), "{path} {change}");
        }
    }
}
