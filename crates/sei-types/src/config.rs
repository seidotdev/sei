//! Untrusted repository declarations. Approval is kept outside the repository.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectConfig {
    pub worktree: Worktree,
    pub hooks: Hooks,
    pub services: Vec<Service>,
    pub automations: Vec<Automation>,
    pub relay: Option<RelayConfig>,
}

/// Nothing reads it. A file that was approved with it must still be one.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    pub enabled: Option<bool>,
    pub endpoint: Option<String>,
    pub public_endpoint: Option<String>,
    pub use_tls: Option<bool>,
    pub public_use_tls: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Worktree {
    pub shared_paths: Vec<ProjectPath>,
    pub copy_include: Vec<ProjectPath>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ProjectPath(String);

impl ProjectPath {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ProjectPath {
    type Error = &'static str;
    fn try_from(path: String) -> Result<Self, Self::Error> {
        // Config paths are portable slash-separated paths relative to the checkout.
        if path.contains(['\\', ':', '\0'])
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err("expected a relative project path");
        }
        Ok(Self(path))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Hooks {
    pub setup: Vec<Hook>,
    pub on_settle: Vec<Hook>,
    pub teardown: Vec<Hook>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub cmd: String,
    #[serde(rename = "async", default)]
    pub asynchronous: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Service {
    pub name: String,
    pub cmd: String,
    pub preview_url: Option<String>,
    #[serde(default)]
    pub auto_open_preview: bool,
    #[serde(default)]
    pub stop_on_settle: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Automation {
    pub title: String,
    pub trigger: Map<String, Value>,
    pub execution_mode: String,
    pub prompt: String,
}
