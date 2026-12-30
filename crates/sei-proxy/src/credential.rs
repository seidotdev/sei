//! A service that needs a credential, as the user's configuration names it.
use bytes::Bytes;
use data_encoding::BASE64;
use hyper::header::{AUTHORIZATION, HeaderName, HeaderValue};
use sei_types::policy::{AuthRef, ModelApi};
use serde::Deserialize;
use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime},
};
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
    Discord,
    /// Feishu as well, which is the same service at another address.
    Lark,
    /// A mailbox: `url` is where its mail is read, and `auth` its password.
    Email,
    /// The secret with which GitHub, or any service that follows Standard Webhooks, signs what it
    /// tells. The daemon alone uses these as well.
    Github,
    Webhook,
    /// An agent that speaks AG-UI, for a Bot that stands for it.
    #[serde(rename = "ag-ui")]
    AgUi,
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
    /// The ID of the app at Lark, or the address of a mailbox, neither of which is a secret.
    #[serde(default)]
    pub id: Option<String>,
    /// Where a mailbox sends from. Without it, it only takes mail in.
    #[serde(default)]
    pub send: Option<Url>,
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
    /// For a model: where what it is told is worked on, and how long it is kept there. Sei cannot
    /// see either. Work that starts by itself goes only where both are as they were allowed.
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub retention: Option<String>,
    /// For a service that wants a token of its own for a while, which `auth` gets there.
    #[serde(default)]
    pub oauth: Option<Oauth>,
    /// For a service of AWS: `auth` signs each request and is never sent.
    #[serde(default)]
    pub aws: Option<Aws>,
}

/// Where a login service hands out tokens, and who asks.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oauth {
    pub url: Url,
    pub client: String,
    /// What `auth` is: a refresh token, or the secret of the client.
    pub grant: OauthGrant,
    /// All that a token may be good for. One that is good for more is not used.
    #[serde(default)]
    pub scope: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OauthGrant {
    RefreshToken,
    ClientCredentials,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Aws {
    /// The ID of the access key, which is no secret.
    pub key: String,
    pub region: String,
    pub service: String,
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
            // The secret of a client is only for its login service, so nobody can ask for it.
            kind: match self.oauth {
                Some(_) => Kind::Webhook,
                None => self.kind,
            },
            oauth: None,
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
        let mail = self.kind == Kind::Email;
        let (safe, plain) = if mail {
            ("imaps", "imap")
        } else {
            ("https", "http")
        };
        if url.scheme() != safe && !(test && url.scheme() == plain) {
            return Err(match mail {
                true => "the url of a mailbox starts with imaps://",
                false => "url starts with https://",
            });
        }
        if let Some(send) = &self.send {
            let known = send.scheme() == "smtps" || (test && send.scheme() == "smtp");
            let bare = send.host_str().is_some_and(|host| !host.is_empty())
                && send.username().is_empty()
                && send.password().is_none()
                && ["", "/"].contains(&send.path())
                && send.query().or(send.fragment()).is_none();
            if !mail || !known || !bare {
                return Err("send is only for kind = \"email\", and is smtps:// with a host");
            }
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("url has only a host and a path");
        }
        if mail && (url.host_str().is_none_or(str::is_empty) || !["", "/"].contains(&url.path())) {
            return Err("the url of a mailbox has only a host");
        }
        if self.kind == Kind::Git && url.path() != "/" {
            return Err("the url of a Git host has no path");
        }
        // Beside a refresh token, a client may have a secret as well.
        let refreshes = |o: &Oauth| o.grant == OauthGrant::RefreshToken;
        let may = self.kind == Kind::Github || self.oauth.as_ref().is_some_and(refreshes);
        if (self.kind == Kind::Slack) != self.app.is_some() && !may {
            return Err(
                "app is set for kind = \"slack\", and may be for \"github\" and beside a refresh token",
            );
        }
        let word = |id: &String| {
            !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        // It becomes a line of a mail, so nothing in it may end one.
        let address = |id: &String| {
            let plain = |c: char| c.is_ascii_graphic() && !"<>\"(),:;\\[]".contains(c);
            id.split_once('@').is_some_and(|(who, at)| {
                !who.is_empty() && at.contains('.') && !at.contains('@') && id.chars().all(plain)
            })
        };
        if mail && self.id.as_ref().map(address) != Some(true) {
            return Err("id is set for kind = \"email\": the address of the mailbox");
        }
        if !mail && self.id.as_ref().map(word) != (self.kind == Kind::Lark).then_some(true) {
            return Err("id is set for kind = \"lark\", and only there: the ID of your app, cli_…");
        }
        if (self.oauth.is_some() || self.aws.is_some()) && self.kind != Kind::Service {
            return Err("oauth and aws are set only for kind = \"service\"");
        }
        if self.aws.is_some() && (self.oauth.is_some() || self.header.is_some()) {
            return Err("aws needs no oauth and no header");
        }
        if let Some(Oauth { url, client, .. }) = &self.oauth {
            if url.scheme() != "https" && !(test && url.scheme() == "http") {
                return Err("the url of oauth starts with https://");
            }
            if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
                return Err("the url of oauth has only a host, a path and a query");
            }
            if client.is_empty() {
                return Err("the client of oauth is not empty");
            }
        }
        if let Some(Aws {
            key,
            region,
            service,
        }) = &self.aws
        {
            let word = |of: &String| {
                !of.is_empty() && of.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            };
            if ![key, region, service].into_iter().all(word) {
                return Err("aws has the ID of an access key, a region and a service");
            }
            if service == "s3" {
                return Err("aws does not cover s3, which signs in another way");
            }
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
            && (!matches!(
                self.kind,
                Kind::Llm | Kind::Service | Kind::Mcp | Kind::AgUi
            ) || header.parse::<HeaderName>().is_err())
        {
            return Err(
                "header names the HTTP header of a model provider, a service, an agent or a server of tools",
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
        self.carried(kept)
    }

    /// What goes into a request so that it carries `kept`.
    pub fn carried(&self, kept: &str) -> Result<Secret, String> {
        let (name, value) = match (&self.header, self.kind) {
            // What signs is never sent, and unsigned a request is good for nothing.
            _ if self.aws.is_some() => (Some(AUTHORIZATION), "unsigned".into()),
            (Some(header), _) => (header.parse().ok(), kept.to_owned()),
            (None, Kind::Git) => {
                // Every Git host takes a token under this name or ignores the name.
                (Some(AUTHORIZATION), basic("x-access-token", kept))
            }
            (None, Kind::Discord) => (Some(AUTHORIZATION), format!("Bot {kept}")),
            (None, _) => (Some(AUTHORIZATION), format!("Bearer {kept}")),
        };
        let value = HeaderValue::from_str(&value)
            .map_err(|_| format!("the credential {} is no key", self.name))?;
        Ok(Secret::new(
            name.ok_or("the header is not one")?,
            value,
            kept,
        ))
    }
}

fn basic(name: &str, secret: &str) -> String {
    format!(
        "Basic {}",
        BASE64.encode(format!("{name}:{secret}").as_bytes())
    )
}

/// A credential in memory. It has no `Debug`, so that it cannot end up in a log.
#[derive(Clone)]
pub struct Secret {
    pub header: HeaderName,
    pub value: HeaderValue,
    shown: String,
    /// What it was made from.
    from: Vec<String>,
    until: Option<Instant>,
}

impl Secret {
    pub fn new(header: HeaderName, mut value: HeaderValue, shown: &str) -> Self {
        value.set_sensitive(true);
        Self {
            header,
            value,
            shown: shown.to_owned(),
            from: Vec::new(),
            until: None,
        }
    }

    /// A token that a login service gave for `from`, for as long as it is good.
    pub fn lasting(mut self, from: &[&Secret], until: Option<Instant>) -> Self {
        self.from = from.iter().map(|one| one.shown.clone()).collect();
        self.until = until;
        self
    }

    /// The same for a request that has it in its body, and not in a header as well.
    pub fn quiet(&self) -> Self {
        let plain = HeaderValue::from_static("application/json");
        Self::new(hyper::header::ACCEPT, plain, &self.shown)
    }

    pub fn fresh(&self) -> bool {
        self.until.is_none_or(|until| until > Instant::now())
    }

    /// With this and the text of a form, a client asks its login service for a token.
    pub fn asks(&self, of: &Oauth, client: Option<&Secret>) -> Result<(Self, String), String> {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        let secret = match of.grant {
            OauthGrant::RefreshToken => {
                form.append_pair("grant_type", "refresh_token");
                form.append_pair("refresh_token", &self.shown);
                client
            }
            OauthGrant::ClientCredentials => {
                form.append_pair("grant_type", "client_credentials");
                Some(self)
            }
        };
        if !of.scope.is_empty() {
            form.append_pair("scope", &of.scope);
        }
        let plain = |text: &str| url::form_urlencoded::byte_serialize(text.as_bytes()).collect();
        let (header, value) = match secret {
            Some(secret) => {
                let (name, secret): (String, String) = (plain(&of.client), plain(&secret.shown));
                (AUTHORIZATION, basic(&name, &secret))
            }
            // Without a secret, a client only says who it is.
            None => {
                form.append_pair("client_id", &of.client);
                (hyper::header::ACCEPT, "application/json".into())
            }
        };
        let value = HeaderValue::from_str(&value).map_err(|_| "the client is not one")?;
        let with = Self::new(header, value, &self.shown);
        Ok((
            with.lasting(&client.into_iter().collect::<Vec<_>>(), None),
            form.finish(),
        ))
    }

    /// The signature of exactly this request, and the headers that belong to it.
    pub fn signs(
        &self,
        aws: &Aws,
        method: &str,
        url: &Url,
        headers: &[(String, String)],
        body: &[u8],
        now: SystemTime,
    ) -> Result<(Self, Vec<(String, String)>), String> {
        use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
        let no = |e: &dyn std::fmt::Display| format!("it cannot be signed: {e}");
        let identity = aws_credential_types::Credentials::builder()
            .access_key_id(&aws.key)
            .secret_access_key(&self.shown)
            .provider_name("sei")
            .build()
            .into();
        let with = aws_sigv4::sign::v4::SigningParams::builder()
            .identity(&identity)
            .region(&aws.region)
            .name(&aws.service)
            .time(now)
            .settings(SigningSettings::default())
            .build()
            .map_err(|e| no(&e))?
            .into();
        let named = headers.iter().map(|(n, v)| (n.as_str(), v.as_str()));
        let what = SignableRequest::new(method, url.as_str(), named, SignableBody::Bytes(body));
        let signed = sign(what.map_err(|e| no(&e))?, &with).map_err(|e| no(&e))?;
        let (made, signature) = signed.into_parts();
        let (made, _) = made.into_parts();
        let made = made.into_iter();
        let (own, also): (Vec<_>, Vec<_>) = made
            .map(|one| (one.name().to_owned(), one.value().to_owned()))
            .partition(|(name, _)| name == "authorization");
        let [(_, value)] = &own[..] else {
            return Err("it cannot be signed".into());
        };
        let value = HeaderValue::from_str(value).map_err(|e| no(&e))?;
        // Whoever has the signature can send the same once more, for a while.
        let own = Self::new(AUTHORIZATION, value, &signature);
        Ok((own.lasting(&[self], None), also))
    }

    /// Every form in which an answer could repeat it.
    pub fn forms(&self) -> Vec<Bytes> {
        let value = self.value.as_bytes();
        let sent = value.strip_prefix(b"Basic ").unwrap_or_default();
        self.texts()
            .map(str::as_bytes)
            .chain([sent])
            .filter(|form| !form.is_empty())
            .map(Bytes::copy_from_slice)
            .collect()
    }

    /// The credential as it is kept, for whoever removes it from text.
    pub fn text(&self) -> &str {
        &self.shown
    }

    /// The same, and what it was made from.
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.shown)
            .chain(&self.from)
            .map(String::as_str)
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
