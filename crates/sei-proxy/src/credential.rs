//! A service that needs a credential, as the user's configuration names it.
use bytes::Bytes;
use data_encoding::BASE64;
use hyper::header::{AUTHORIZATION, HeaderName, HeaderValue};
use sei_types::policy::{AuthRef, ModelApi};
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};
use url::Url;

/// How long another program may take to hand over a secret, which may mean asking the user.
const ASKING: Duration = Duration::from_secs(60);
const MAX_SECRET: usize = 16 * 1024;
const HARNESSES: [&str; 4] = ["claude", "codex", "pi", "opencode"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The model provider of one harness.
    Llm,
    /// A Git host, over HTTPS.
    Git,
    /// Any other HTTP service: to read it, and for the requests of a plugin that the user allowed.
    Service,
    /// A bot of a chat service. The daemon alone uses it.
    Telegram,
    Slack,
    /// The secret with which GitHub, or any service that follows Standard Webhooks, signs what it
    /// tells. The daemon alone uses these as well.
    Github,
    Webhook,
    /// For a server of tools: with an address it is there, without one its program gets this.
    Mcp,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub name: String,
    pub kind: Kind,
    /// All but a webhook have one, and a server of tools may.
    #[serde(default = "nowhere")]
    pub url: Url,
    pub auth: AuthRef,
    /// The app-level token with which Slack hands over messages; `auth` is the bot's. For
    /// GitHub, the token that writes comments.
    #[serde(default)]
    pub app: Option<AuthRef>,
    /// The harness it is for, one of [`HARNESSES`] or of a plugin.
    #[serde(default)]
    pub harness: Option<String>,
    /// What a model provider speaks. Only for a harness that can speak more than one.
    #[serde(default)]
    pub api: Option<ModelApi>,
    /// The header that carries it as it is, such as `x-api-key`; a bearer token by default.
    #[serde(default)]
    pub header: Option<String>,
    /// For a model: only pay with it while the harness's own login is at its limit.
    #[serde(default)]
    pub fallback: bool,
}

fn nowhere() -> Url {
    "https://none.invalid".parse().expect("an address")
}

impl Credential {
    /// The second one that belongs to it, under a name that nobody can choose.
    pub fn second(&self) -> Option<Self> {
        Some(Self {
            name: format!("{}/app", self.name),
            auth: self.app.clone()?,
            app: None,
            ..self.clone()
        })
    }

    /// Whether it has an address.
    pub fn somewhere(&self) -> bool {
        self.url != nowhere()
    }

    /// What its address speaks, if it is a model provider's.
    pub fn api(&self) -> Option<ModelApi> {
        match self.harness.as_deref()? {
            "claude" => Some(ModelApi::Messages),
            "codex" => Some(ModelApi::Responses),
            _ => self.api,
        }
    }

    /// What is wrong with it, for the person who wrote it. `test` allows plain HTTP.
    pub fn check(&self, test: bool) -> Result<(), &'static str> {
        let named = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if !(1..=32).contains(&self.name.len()) || !self.name.chars().all(named) {
            return Err("name has 1 to 32 lower-case letters, digits and hyphens");
        }
        let url = &self.url;
        if self.kind != Kind::Mcp && (self.kind == Kind::Webhook) == self.somewhere() {
            return Err("url is set for every kind but webhook");
        }
        if url.scheme() != "https" && !(test && url.scheme() == "http") {
            return Err("url starts with https://");
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("url has only a host and a path");
        }
        if self.kind == Kind::Git && url.path() != "/" {
            return Err("the url of a Git host has no path");
        }
        if (self.kind == Kind::Slack) != self.app.is_some() && self.kind != Kind::Github {
            return Err(
                "app is set for kind = \"slack\" and may be for \"github\", and only there",
            );
        }
        if (self.kind == Kind::Llm) != self.harness.is_some() {
            return Err("harness is set for kind = \"llm\", and only there");
        }
        if self.fallback && self.kind != Kind::Llm {
            return Err("fallback is set only for kind = \"llm\"");
        }
        if let Some(harness) = self.harness.as_deref() {
            let plugin = harness.strip_prefix("plugin/");
            if !HARNESSES.contains(&harness) && !plugin.is_some_and(|name| name.chars().all(named))
            {
                return Err("harness is claude, codex, pi, opencode or plugin/<name>");
            }
            if self.api().is_none() {
                return Err("api is messages or responses for any harness but claude and codex");
            }
        }
        if self.api.is_some() && self.api != self.api() {
            return Err("api is not set for the harness claude or codex");
        }
        if let Some(header) = &self.header
            && (!matches!(self.kind, Kind::Llm | Kind::Service | Kind::Mcp)
                || header.parse::<HeaderName>().is_err())
        {
            return Err(
                "header names the HTTP header of a model provider, a service or a server of tools",
            );
        }
        Ok(())
    }

    /// Fetch it from where it is kept. `ambient` is the environment that `env://` means.
    pub async fn secret(&self, ambient: &HashMap<String, String>) -> Result<Secret, String> {
        let kept = match &self.auth {
            AuthRef::Env(name) => ambient.get(name).cloned().ok_or_else(|| {
                format!(
                    "the running daemon was started without {name}. Run `sei daemon stop`, then \
                     try again from where that is set"
                )
            })?,
            AuthRef::OnePassword(at) => ask("op", &["read", "--no-newline", at], ambient).await?,
            AuthRef::Keychain { service, account } if cfg!(target_os = "macos") => {
                let args = ["find-generic-password", "-w", "-s", service, "-a", account];
                ask("security", &args, ambient).await?
            }
            AuthRef::Keychain { service, account } => {
                let args = ["lookup", "service", service, "account", account];
                ask("secret-tool", &args, ambient).await?
            }
        };
        let kept = kept.trim_end_matches(['\r', '\n']);
        // Shorter ones would be found all over an answer; none of these services issues any.
        if kept.len() < 8 || kept.len() > MAX_SECRET {
            return Err(format!("the credential {} is empty or no key", self.name));
        }
        let (name, value) = match (&self.header, self.kind) {
            (Some(header), _) => (header.parse().ok(), kept.to_owned()),
            (None, Kind::Git) => {
                // Every Git host takes a token under this name or ignores the name.
                let pair = format!("x-access-token:{kept}");
                (
                    Some(AUTHORIZATION),
                    format!("Basic {}", BASE64.encode(pair.as_bytes())),
                )
            }
            (None, _) => (Some(AUTHORIZATION), format!("Bearer {kept}")),
        };
        let mut value = HeaderValue::from_str(&value)
            .map_err(|_| format!("the credential {} is no key", self.name))?;
        value.set_sensitive(true);
        Ok(Secret {
            header: name.ok_or("the header is not one")?,
            value,
            shown: kept.to_owned(),
        })
    }
}

/// A credential in memory. It has no `Debug`, so that it cannot end up in a log.
#[derive(Clone)]
pub struct Secret {
    pub header: HeaderName,
    pub value: HeaderValue,
    shown: String,
}

impl Secret {
    /// Every form in which an answer could repeat it.
    pub fn forms(&self) -> Vec<Bytes> {
        let value = self.value.as_bytes();
        let sent = value.strip_prefix(b"Basic ").unwrap_or_default();
        [self.shown.as_bytes(), sent]
            .into_iter()
            .filter(|form| !form.is_empty())
            .map(Bytes::copy_from_slice)
            .collect()
    }

    /// The credential as it is kept, for whoever removes it from text.
    pub fn text(&self) -> &str {
        &self.shown
    }
}

/// Have the program that keeps it print it. Nothing it says otherwise is repeated.
async fn ask(
    program: &str,
    args: &[&str],
    ambient: &HashMap<String, String>,
) -> Result<String, String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).kill_on_drop(true);
    command.env_clear().envs(ambient);
    command.stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(ASKING, command.output())
        .await
        .map_err(|_| format!("`{program}` did not answer"))?
        .map_err(|e| format!("`{program}` could not be started: {}", e.kind()))?;
    if !output.status.success() {
        return Err(format!("`{program}` did not give the credential"));
    }
    String::from_utf8(output.stdout).map_err(|_| format!("`{program}` gave no text"))
}
