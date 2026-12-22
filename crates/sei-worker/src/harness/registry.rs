//! The public list of engines that speak the Agent Client Protocol. Being on it is no approval:
//! it says what exists, and nothing here starts or downloads an engine.
use super::installer::{download, error};
use sei_types::error::{ErrorCode, SeiError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const URL: &str = "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Engine {
    pub name: String,
    pub title: String,
    pub latest_version: String,
}

/// The engines in a registry file. An entry that cannot be read is left out, not guessed at.
pub fn read(file: &[u8]) -> Result<Vec<Engine>, String> {
    let file: Value = serde_json::from_slice(file).map_err(|e| e.to_string())?;
    let agents = file["agents"].as_array().ok_or("it lists no agents")?;
    let text = |agent: &Value, key: &str| {
        let text = agent[key].as_str()?;
        let shown = text.len() <= 100 && !text.is_empty() && !text.chars().any(char::is_control);
        shown.then(|| text.to_owned())
    };
    let engine = |agent: &Value| {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "-._".contains(c);
        Some(Engine {
            name: text(agent, "id").filter(|id| id.chars().all(plain))?,
            title: text(agent, "name")?,
            latest_version: text(agent, "version")?,
        })
    };
    Ok(agents.iter().filter_map(engine).collect())
}

/// The registry as published now, asked for only when the user asks.
pub async fn fetch() -> Result<Vec<Engine>, SeiError> {
    let file = download(URL).await?;
    read(&file).map_err(|why| error(ErrorCode::HostUnreachable, format!("{URL}: {why}")))
}
