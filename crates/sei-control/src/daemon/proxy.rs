//! Requests to outside services with credentials that never leave this process. A Worker holds
//! only a permission that Sei made up. It is worth something while a turn of its Session runs,
//! for exactly what its project may do.
use super::{Shared, error, internal};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1};
use hyper_util::rt::TokioIo;
use sei_os::net::{UnixListener, UnixStream};
use sei_proxy::{Credential, Egress, Kind, Refused, Secret, git as git_format, through};
use sei_store::ProjectStore;
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{AgentId, ProjectId},
    limit::Reached,
    policy::{AuthRef, ModelApi, OutboundGrant},
    store::{Account, Calls, Destination, Lane, LimitStore},
};
use sei_worker::proxy::{Class, Given, Lease};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    io,
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};
use tokio::io::AsyncWriteExt;
use url::Position;

pub(super) mod git;

/// How the address ends that takes a push.
const PUSH: &str = "/git-receive-pack";
pub(super) const SOCKET: &str = "proxy.sock";
/// More than a full context window with pictures.
const MAX_REQUEST: usize = 32 * 1024 * 1024;
/// A hundred of the longest messages.
const MAX_ANSWER: usize = 8 * 1024 * 1024;
/// How long the daemon itself waits for what it reads.
const READ: Duration = Duration::from_secs(30);
pub(super) const ELSEWHERE: &str = "the service sent the request on elsewhere";
/// How soon a request under way ends once it is no longer allowed.
const RECHECK: Duration = Duration::from_millis(500);
/// A harness waits this long by itself. Another account would have to read the whole conversation
/// again, which costs more than the wait. shortcut: estimated, measure it with real accounts.
const PATIENCE: i64 = 60;
/// How many accounts one request is sent with at most.
const ACCOUNTS: usize = 3;
/// More than any refusal.
const MAX_REFUSAL: usize = 64 * 1024;
/// How long whoever was refused may go on sending what nobody reads.
const LINGER: Duration = Duration::from_secs(5);

/// What one permission is for.
#[derive(Clone)]
struct Held {
    session: AgentId,
    /// `None` for a Bot's.
    project: Option<ProjectId>,
    credential: String,
    /// What pays in its place, for a model.
    using: Option<String>,
    /// Of the turn under way.
    calls: Arc<Mutex<Calls>>,
}

type Registry = Arc<Mutex<HashMap<String, Held>>>;

/// The permissions of one Worker, by credential. They end with this. Only their hashes are kept.
#[derive(Default)]
pub(crate) struct Leases {
    pub hashes: BTreeMap<String, String>,
    registry: Registry,
}

impl Drop for Leases {
    fn drop(&mut self) {
        let mut registry = self.registry.lock().unwrap();
        for hash in self.hashes.values() {
            registry.remove(hash);
        }
    }
}

pub(super) struct Proxy {
    credentials: Vec<Credential>,
    egress: Egress,
    registry: Registry,
    /// What was fetched from where it is kept, until a service refuses it.
    secrets: tokio::sync::Mutex<HashMap<String, Secret>>,
}

fn hash(token: &str) -> String {
    format!("{:x}", Sha256::digest(token))
}

fn class(kind: Kind) -> Option<(Class, &'static str)> {
    match kind {
        Kind::Llm => Some((Class::Llm, "llm")),
        Kind::Service => Some((Class::Svc, "svc")),
        Kind::Git => Some((Class::Git, "git")),
        Kind::AgUi => Some((Class::Agent, "agent")),
        // No Worker gets these.
        Kind::Telegram
        | Kind::Slack
        | Kind::Discord
        | Kind::Lark
        | Kind::Email
        | Kind::Github
        | Kind::Webhook
        | Kind::Mcp => None,
    }
}

fn goes_to(c: &Credential) -> Destination {
    let from = hash(&format!("{:?} {:?} {:?}", c.auth, c.id, c.header));
    Destination {
        endpoint: Some(c.url.as_str().trim_end_matches('/').to_owned()),
        account: Some(format!("{}#{}", c.name, &from[..12])),
        region: c.region.clone(),
        retention: c.retention.clone(),
    }
}

impl Proxy {
    pub fn new(
        mut credentials: Vec<Credential>,
        ambient: &HashMap<String, String>,
        offline: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        // Tests have their services on this machine. A release has no such door.
        let loopback = cfg!(debug_assertions) && ambient.contains_key("SEI_TEST_LOOPBACK");
        let second: Vec<_> = credentials.iter().filter_map(Credential::second).collect();
        credentials.extend(second);
        Ok(Self {
            credentials,
            egress: Egress::new(loopback, offline)?,
            registry: Registry::default(),
            secrets: Default::default(),
        })
    }

    /// Check permissions somebody wants to give: each names a credential there is, and one thing.
    pub fn check(&self, grants: &[OutboundGrant]) -> Result<(), SeiError> {
        for grant in grants {
            let mut parts = grant.as_str().splitn(3, ':');
            let named = (parts.next(), parts.next(), parts.next());
            let (Some(kind), Some(name), Some(what)) = named else {
                return Err(shape(grant));
            };
            let kept = (self.credentials.iter())
                .find(|c| c.name == name && class(c.kind).is_some_and(|(_, k)| k == kind))
                // No project has one: a Bot is made for it.
                .filter(|c| c.kind != Kind::AgUi);
            if kept.is_none() {
                return Err(error(
                    ErrorCode::InvalidParams,
                    &format!(
                        "{:?}: config.toml has no credential {name:?} of that kind",
                        grant.as_str()
                    ),
                ));
            }
            if kept.is_some_and(|kept| kept.aws.is_some()) {
                return Err(error(
                    ErrorCode::InvalidParams,
                    "a credential of AWS only signs the requests of plugins; allow those with `sei plugin allow`",
                ));
            }
            let fits = match kind {
                "svc" => plain_path(what),
                "git" => {
                    what == "fetch"
                        || (what.strip_prefix("push:refs/"))
                            .is_some_and(|name| !name.is_empty() && plain_path(&format!("/{name}")))
                }
                _ => !what.is_empty() && !what.contains(|c: char| c.is_whitespace()),
            };
            if !fits {
                return Err(shape(grant));
            }
        }
        Ok(())
    }

    /// The credential that a variable's value is, if Sei keeps that one to itself.
    pub fn keeps(&self, variable: &str) -> bool {
        (self.credentials.iter()).any(|c| matches!(&c.auth, AuthRef::Env(name) if name == variable))
    }

    /// Every credential known by now, to be removed from text.
    pub async fn known(&self, ambient: &HashMap<String, String>) -> Vec<String> {
        let fetched = self.secrets.lock().await;
        let fetched = fetched
            .values()
            .flat_map(|secret| secret.texts().map(str::to_owned));
        let named = self.credentials.iter().filter_map(|c| match &c.auth {
            AuthRef::Env(name) => ambient.get(name).cloned(),
            _ => None,
        });
        fetched.chain(named).collect()
    }

    /// A prompt as a harness gets it: as it was typed, but without a credential that stays here.
    pub async fn without(&self, prompt: &str, ambient: &HashMap<String, String>) -> String {
        let known = self.known(ambient).await.into_iter();
        known
            .filter(|secret| secret.len() >= 8)
            .fold(prompt.to_owned(), |text, secret| {
                text.replace(&secret, "[REDACTED]")
            })
    }

    /// The credentials a Worker for `harness` may use in this project, by name.
    pub fn wanted(&self, harness: &str, grants: &[OutboundGrant]) -> Vec<&Credential> {
        let used = |c: &&Credential| {
            class(c.kind).is_some_and(|(_, kind)| {
                let prefix = format!("{kind}:{}:", c.name);
                grants.iter().any(|g| g.as_str().starts_with(&prefix))
            }) && c.harness.as_deref().is_none_or(|h| h == harness)
        };
        self.credentials.iter().filter(used).collect()
    }

    /// The ways in which this harness can be asked to reach its model.
    pub fn speaks(&self, harness: &str) -> Vec<ModelApi> {
        let its = self
            .credentials
            .iter()
            .filter(|c| c.harness.as_deref() == Some(harness));
        let mut all: Vec<_> = its.filter_map(Credential::api).collect();
        all.dedup();
        all
    }

    /// The agent somewhere else that a Bot stands for.
    pub fn agent(&self, harness: &str) -> Option<&Credential> {
        let name = harness.strip_prefix(sei_types::policy::AGENT)?;
        (self.credentials.iter()).find(|c| c.kind == Kind::AgUi && c.name == name)
    }

    /// The credentials for models, for whoever chooses between them.
    pub fn lanes(&self) -> Vec<Lane> {
        let models = self.credentials.iter().filter(|c| c.kind == Kind::Llm);
        let lane = |c: &Credential| Lane {
            name: c.name.clone(),
            harness: c.harness.clone().unwrap_or_default(),
            // Two that speak differently cannot stand in for each other either.
            url: format!("{:?} {}", c.api(), c.url),
            fallback: c.fallback,
            to: goes_to(c),
        };
        models.map(lane).collect()
    }

    /// Where a model is asked with this credential, and for whom.
    pub fn destination(&self, name: &str) -> Option<Destination> {
        (self.credentials.iter())
            .find(|c| c.name == name)
            .map(goes_to)
    }

    /// Those that could send a request for a model in place of `of`: to the same address, for the
    /// same harness, so nothing but who pays is another.
    fn siblings<'a>(&'a self, of: &'a Credential) -> impl Iterator<Item = &'a Credential> {
        (self.credentials.iter()).filter(move |c| {
            c.kind == Kind::Llm
                && (c.name != of.name && c.url == of.url)
                && (c.harness == of.harness && c.api() == of.api())
        })
    }

    /// Whether a Worker that was given `held` can go on now that `wanted` is to be used.
    pub fn serves(&self, held: &Leases, wanted: &[&Credential]) -> bool {
        let stands_in = |name: &str| {
            let of = self.credentials.iter().find(|c| c.name == name);
            of.is_some_and(|of| {
                (self.siblings(of)).any(|c| wanted.iter().any(|wanted| wanted.name == c.name))
            })
        };
        held.hashes.len() == wanted.len()
            && (held.hashes.keys())
                .all(|name| wanted.iter().any(|w| w.name == *name) || stands_in(name))
    }

    /// Have the model requests of this Worker paid for by `account` from now on, and count them.
    /// `None` if it asks the model by itself.
    pub fn pay_with(&self, held: &Leases, account: &Account) -> Option<Arc<Mutex<Calls>>> {
        let calls = Arc::<Mutex<Calls>>::default();
        let mut asks = false;
        let mut registry = self.registry.lock().unwrap();
        for hash in held.hashes.values() {
            if let Some(held) = registry.get_mut(hash) {
                held.using = account.clone();
                held.calls = calls.clone();
                let its = (self.credentials.iter()).find(|c| c.name == held.credential);
                asks |= its.is_some_and(|c| c.kind == Kind::Llm);
            }
        }
        asks.then_some(calls)
    }

    /// Make a Worker's permissions, and the variable that carries them to it.
    pub fn lease(
        &self,
        home: &Path,
        session: AgentId,
        project: Option<ProjectId>,
        wanted: &[&Credential],
    ) -> Result<(Leases, Option<super::Variable>), SeiError> {
        if wanted.is_empty() {
            return Ok(Default::default());
        }
        let mut hashes = BTreeMap::new();
        let mut leases = BTreeMap::new();
        for credential in wanted {
            let Some((class, _)) = class(credential.kind) else {
                continue;
            };
            let token = format!("sei_{}", super::network::random()?);
            hashes.insert(credential.name.clone(), hash(&token));
            let host = (class == Class::Git)
                .then(|| credential.url[Position::BeforeHost..Position::AfterPort].to_owned());
            leases.insert(
                credential.name.clone(),
                Lease {
                    class,
                    token,
                    host,
                    api: credential.api(),
                },
            );
        }
        let given = Given {
            socket: home.join(SOCKET),
            leases,
        };
        let given = serde_json::to_string(&given).map_err(internal)?;
        let variable = (sei_worker::proxy::VARIABLE.into(), given.into());
        Ok((self.resume(session, project, hashes), Some(variable)))
    }

    /// Put permissions in force, also those of a Worker that an earlier daemon started.
    pub fn resume(
        &self,
        session: AgentId,
        project: Option<ProjectId>,
        hashes: BTreeMap<String, String>,
    ) -> Leases {
        let mut registry = self.registry.lock().unwrap();
        for (credential, hash) in &hashes {
            let held = Held {
                session,
                project,
                credential: credential.clone(),
                using: None,
                calls: Default::default(),
            };
            registry.insert(hash.clone(), held);
        }
        drop(registry);
        Leases {
            hashes,
            registry: self.registry.clone(),
        }
    }

    /// The secret that a service signs with.
    pub async fn signs(
        &self,
        name: &str,
        ambient: &HashMap<String, String>,
    ) -> Result<String, String> {
        let credential = self.credentials.iter().find(|c| c.name == name);
        let credential = credential.ok_or("it has no credential")?;
        Ok(self.secret(credential, ambient).await?.text().to_owned())
    }

    /// What kind of outside service a credential is for.
    pub fn chat(&self, name: &str) -> Option<&'static str> {
        match self.credentials.iter().find(|c| c.name == name)?.kind {
            Kind::Telegram => Some("telegram"),
            Kind::Slack => Some("slack"),
            Kind::Discord => Some("discord"),
            Kind::Lark => Some("lark"),
            Kind::Email => Some("email"),
            Kind::Github => Some("github"),
            Kind::Webhook => Some("webhook"),
            _ => None,
        }
    }

    /// A service that is not of any other kind.
    pub fn service(&self, name: &str) -> Option<&Credential> {
        (self.credentials.iter()).find(|c| c.kind == Kind::Service && c.name == name)
    }

    pub fn offline(&self) -> bool {
        self.egress.offline()
    }

    /// The secret of a service.
    pub async fn unlocked(
        &self,
        name: &str,
        ambient: &HashMap<String, String>,
    ) -> Result<Secret, String> {
        let kept = self.service(name);
        let kept = kept.ok_or_else(|| format!("config.toml has no service {name:?} now"))?;
        self.secret(kept, ambient).await
    }

    /// The credential of a server of tools.
    pub fn of_tools(&self, name: &str) -> Option<&Credential> {
        (self.credentials.iter()).find(|c| c.kind == Kind::Mcp && c.name == name)
    }

    /// Ask a server of tools, at exactly the address that its credential names.
    pub async fn ask_tools(
        &self,
        name: &str,
        request: Request<through::Body>,
        ambient: &HashMap<String, String>,
    ) -> Result<Response<through::Body>, String> {
        let credential = self.of_tools(name).filter(|c| c.somewhere());
        let credential = credential.ok_or("config.toml has no such server of tools now")?;
        let secret = self.secret(credential, ambient).await?;
        let sent = self.send(credential, &credential.url, &secret, request);
        sent.await.map_err(|Denied(_, _, why)| why)
    }

    /// The credentials of a chat service, one or two.
    fn both(&self, name: &str) -> Vec<Credential> {
        let app = format!("{name}/app");
        let its = self.credentials.iter();
        its.filter(|c| c.name == name || c.name == app)
            .cloned()
            .collect()
    }

    /// Fetch what a chat service needs, or say why that does not work.
    pub async fn unlock(
        &self,
        name: &str,
        ambient: &HashMap<String, String>,
    ) -> Result<(), String> {
        let all = self.both(name);
        if all.is_empty() {
            return Err(format!("config.toml has no credential {name:?} now"));
        }
        for credential in all {
            self.secret(&credential, ambient).await?;
        }
        Ok(())
    }

    /// Fetch it again the next time it is needed.
    pub async fn forget(&self, name: &str) {
        let app = format!("{name}/app");
        let mut secrets = self.secrets.lock().await;
        secrets.retain(|kept, _| kept != name && *kept != app);
    }

    /// Call a method of a chat service once, or only read it without `params`. Returns the status, how many seconds it wants to be
    /// left alone, and the answer, which is nothing if it was no JSON.
    pub async fn post(
        &self,
        name: &str,
        method: &str,
        params: &serde_json::Value,
        within: Duration,
        ambient: &HashMap<String, String>,
    ) -> Result<(u16, Option<u32>, serde_json::Value), Refused> {
        let unreached = |why: String| Refused::Unreached(why);
        let credential = self.credentials.iter().find(|c| c.name == name);
        let credential = credential.ok_or_else(|| unreached("it has no credential".into()))?;
        let secret = self.secret(credential, ambient).await.map_err(unreached)?;
        let base = credential.url.as_str().trim_end_matches('/');
        let url = match credential.kind {
            Kind::Telegram => format!("{base}/bot{}/{method}", secret.text()),
            _ => format!("{base}/{method}"),
        };
        let url = url
            .parse()
            .map_err(|_| Refused::Address("the key is not one"))?;
        let request = match params.is_null() {
            true => Request::get("/").body(whole(Bytes::new())),
            false => Request::post("/")
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .body(whole(params.to_string())),
        };
        let mut request = request.map_err(|_| Refused::Address("the request is not valid"))?;
        // Discord wants the program, its address and its version.
        let agent = match credential.kind {
            Kind::Discord => concat!(
                "DiscordBot (https://sei.dev, ",
                env!("CARGO_PKG_VERSION"),
                ")"
            ),
            _ => "sei",
        };
        let agent = header::HeaderValue::from_static(agent);
        request.headers_mut().insert(header::USER_AGENT, agent);
        let (status, later, body) = self.whole_answer(&url, &secret, request, within).await?;
        Ok((
            status,
            later,
            serde_json::from_slice(&body).unwrap_or_default(),
        ))
    }

    /// Ask Lark something for which it wants the secret of the app itself.
    async fn lark(
        &self,
        credential: &Credential,
        kept: &Secret,
        path: &str,
        names: [&str; 2],
    ) -> Result<serde_json::Value, String> {
        let why = |why: &str| format!("{}: {why}", credential.name);
        let base = credential.url.as_str().trim_end_matches('/');
        let url = (format!("{base}/{path}").parse()).map_err(|_| "the address is not valid")?;
        let body = json!({ (names[0]): credential.id, (names[1]): kept.text() });
        let request = Request::post("/")
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::USER_AGENT, "sei")
            .body(whole(body.to_string()))
            .map_err(|_| "the request is not valid")?;
        let answer = self.whole_answer(&url, &kept.quiet(), request, READ).await;
        let (status, _, body) = answer.map_err(|refused| match refused {
            Refused::Address(is) => why(is),
            Refused::Elsewhere => why(ELSEWHERE),
            Refused::Unreached(is) | Refused::Lost(is) => why(&is),
        })?;
        let said: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        match said["code"].as_i64() {
            Some(0) if status == 200 => Ok(said),
            Some(code) => Err(why(&format!(
                "the service refused the app, with code {code}"
            ))),
            None => Err(why(&format!("the service answered {status}"))),
        }
    }

    /// Where Lark hands over what happens, for as long as one connection lasts.
    pub async fn lark_link(
        &self,
        name: &str,
        ambient: &HashMap<String, String>,
    ) -> Result<serde_json::Value, String> {
        let credential = self.credentials.iter().find(|c| c.name == name);
        let credential = credential.ok_or("it has no credential")?;
        let kept = fetched(credential, ambient).await?;
        let said = self.lark(
            credential,
            &kept,
            "callback/ws/endpoint",
            ["AppID", "AppSecret"],
        );
        Ok(said.await?["data"].take())
    }

    /// Read exactly what a permission `svc:<credential>:/<path>` names, for the daemon itself.
    pub async fn read(
        &self,
        grant: &OutboundGrant,
        ambient: &HashMap<String, String>,
    ) -> Result<Vec<u8>, String> {
        let mut parts = grant.as_str().splitn(3, ':');
        let named = (parts.next(), parts.next(), parts.next());
        let (Some("svc"), Some(name), Some(path)) = named else {
            return Err("only `svc:<credential>:/<path>` can be read".into());
        };
        let credential = (self.credentials.iter()).find(|c| c.name == name);
        let credential = credential.filter(|c| c.kind == Kind::Service && plain_path(path));
        let credential = credential.ok_or("config.toml has no such service now")?;
        let secret = self.secret(credential, ambient).await?;
        let base = credential.url.as_str().trim_end_matches('/');
        let url = (format!("{base}{path}").parse()).map_err(|_| "the address is not valid")?;
        let request = Request::get("/")
            .header(header::USER_AGENT, "sei")
            .body(whole(Bytes::new()))
            .map_err(|_| "the request is not valid")?;
        let answer = self.whole_answer(&url, &secret, request, READ).await;
        let (status, _, body) = answer.map_err(|refused| match refused {
            Refused::Address(why) => why.to_owned(),
            Refused::Elsewhere => ELSEWHERE.to_owned(),
            Refused::Unreached(why) | Refused::Lost(why) => why,
        })?;
        match status {
            200 => Ok(body),
            _ => {
                if status == 401 {
                    // It may have been replaced where it is kept.
                    self.forget(name).await;
                }
                Err(format!("the service answered {status}"))
            }
        }
    }

    /// Send it once. Returns the status, how many seconds the service wants to be left alone, and
    /// all of the answer.
    pub(super) async fn whole_answer(
        &self,
        url: &url::Url,
        secret: &Secret,
        request: Request<through::Body>,
        within: Duration,
    ) -> Result<(u16, Option<u32>, Vec<u8>), Refused> {
        let asked = async {
            let answer = through::send(&self.egress, url, secret, request).await?;
            let later = answer.headers().get(header::RETRY_AFTER);
            let later = later.and_then(|n| n.to_str().ok()?.parse().ok());
            let status = answer.status().as_u16();
            let body = all_of(answer.into_body(), MAX_ANSWER).await;
            Ok((status, later, body.map_err(Refused::Lost)?))
        };
        // How far it got is not known.
        let late = |_| Refused::Lost("no answer in time".into());
        tokio::time::timeout(within, asked).await.map_err(late)?
    }

    /// The mailbox of that name.
    pub fn mailbox(&self, name: &str) -> Option<&Credential> {
        (self.credentials.iter()).find(|c| c.kind == Kind::Email && c.name == name)
    }

    pub async fn reach(&self, url: &url::Url) -> Result<Box<dyn sei_proxy::Stream>, Refused> {
        self.egress.reach(url).await
    }

    pub async fn socket(&self, url: &url::Url) -> Result<sei_proxy::Socket, Refused> {
        self.egress.socket(url).await
    }

    async fn send(
        &self,
        credential: &Credential,
        url: &url::Url,
        secret: &Secret,
        request: Request<through::Body>,
    ) -> Result<Response<through::Body>, Denied> {
        let name = &credential.name;
        let unavailable = |message: String| Denied(StatusCode::BAD_GATEWAY, "UNAVAILABLE", message);
        let sent = through::send(&self.egress, url, secret, request).await;
        let answer = sent.map_err(|refused| match refused {
            Refused::Address(why) => Denied(StatusCode::FORBIDDEN, "SSRF_BLOCKED", why.into()),
            Refused::Elsewhere => Denied(StatusCode::FORBIDDEN, "SSRF_BLOCKED", ELSEWHERE.into()),
            Refused::Unreached(why) => {
                let why = format!("{name} was not reached: {why}");
                Denied(StatusCode::BAD_GATEWAY, "UNREACHED", why)
            }
            Refused::Lost(why) => unavailable(format!("{name} gave no usable answer: {why}")),
        })?;
        if answer.status() == StatusCode::UNAUTHORIZED {
            // It may have been replaced where it is kept.
            self.secrets.lock().await.remove(name);
        }
        Ok(answer)
    }

    async fn secret(
        &self,
        credential: &Credential,
        ambient: &HashMap<String, String>,
    ) -> Result<Secret, String> {
        let mut secrets = self.secrets.lock().await;
        if let Some(secret) = secrets.get(&credential.name).filter(|one| one.fresh()) {
            return Ok(secret.clone());
        }
        // 1Password may ask its own service for it.
        if self.egress.offline() && matches!(credential.auth, AuthRef::OnePassword(_)) {
            return Err("this Space is offline, so 1Password is not asked".into());
        }
        let kept = fetched(credential, ambient).await?;
        let secret = match &credential.oauth {
            Some(of) => self.token(credential, of, &kept, ambient).await?,
            None if credential.kind == Kind::Lark => {
                let asked = std::time::Instant::now();
                let path = "open-apis/auth/v3/tenant_access_token/internal";
                let said = self.lark(credential, &kept, path, ["app_id", "app_secret"]);
                let said = said.await?;
                let token = said["tenant_access_token"].as_str().unwrap_or_default();
                if token.len() < 8 {
                    return Err(format!("{}: the service gave no token", credential.name));
                }
                // One that is about to end could end on the way.
                let lasts = said["expire"].as_u64().unwrap_or(0).saturating_sub(60);
                let until = asked + Duration::from_secs(lasts.min(86_400));
                credential.carried(token)?.lasting(&[&kept], Some(until))
            }
            None => kept,
        };
        crate::log::hide(secret.texts().map(str::to_owned));
        secrets.insert(credential.name.clone(), secret.clone());
        Ok(secret)
    }

    /// Get a token for `kept` from the login service that the configuration names, and from no
    /// other. What it gives is used only if it is good for no more than the user wrote there.
    async fn token(
        &self,
        credential: &Credential,
        of: &sei_proxy::Oauth,
        kept: &Secret,
        ambient: &HashMap<String, String>,
    ) -> Result<Secret, String> {
        let why = |why: &str| {
            let name = &credential.name;
            format!("the login service of {name} gave no token: {why}")
        };
        let client = match credential.second() {
            Some(client) => Some(fetched(&client, ambient).await?),
            None => None,
        };
        let (with, form) = kept.asks(of, client.as_ref())?;
        let request = Request::post("/")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::ACCEPT, "application/json")
            .header(header::USER_AGENT, "sei")
            .body(whole(form))
            .map_err(|_| "the request is not valid")?;
        let asked = std::time::Instant::now();
        let answer = self.whole_answer(&of.url, &with, request, READ).await;
        let (status, _, body) = answer.map_err(|refused| match refused {
            Refused::Address(is) => why(is),
            Refused::Elsewhere => why(ELSEWHERE),
            Refused::Unreached(is) | Refused::Lost(is) => why(&is),
        })?;
        let said: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if status != 200 {
            // Only the word that the standard has for it. The rest can be anything.
            let word = said["error"].as_str().unwrap_or_default();
            let known = |c: char| c.is_ascii_lowercase() || c == '_';
            let word = Some(word).filter(|w| w.len() <= 40 && w.chars().all(known));
            return Err(why(&format!("{status} {}", word.unwrap_or_default())));
        }
        let bearer = said["token_type"].as_str().unwrap_or_default();
        let token = said["access_token"].as_str().unwrap_or_default();
        if !bearer.eq_ignore_ascii_case("bearer") || token.len() < 8 {
            return Err(why("its answer has none that Sei can use"));
        }
        let given = said["scope"].as_str().unwrap_or_default();
        let mine = |one: &str| of.scope.split(' ').any(|own| own == one);
        if !given
            .split([' ', ','])
            .filter(|one| !one.is_empty())
            .all(mine)
        {
            return Err(why(
                "it is good for more than the scope in config.toml, so it is not used",
            ));
        }
        // One that is about to end could end on the way.
        let lasts = said["expires_in"]
            .as_u64()
            .map(|n| n.saturating_sub(60).min(86_400));
        let until = lasts.map(|n| asked + Duration::from_secs(n));
        let from: Vec<&Secret> = std::iter::once(kept).chain(&client).collect();
        Ok(credential.carried(token)?.lasting(&from, until))
    }
}

/// Get a credential from where it is kept. From here on the log does not show it.
async fn fetched(of: &Credential, ambient: &HashMap<String, String>) -> Result<Secret, String> {
    let secret = of.secret(ambient).await?;
    crate::log::hide(secret.texts().map(str::to_owned));
    Ok(secret)
}

fn shape(grant: &OutboundGrant) -> SeiError {
    error(
        ErrorCode::InvalidParams,
        &format!(
            "{:?} is no permission; use llm:<credential>:<model>, svc:<credential>:/<path> to read \
             exactly that, git:<credential>:fetch, or git:<credential>:push:refs/heads/<branch>",
            grant.as_str()
        ),
    )
}

/// Whether everybody reads this path, with its query, as the same one.
fn plain_path(path: &str) -> bool {
    path.starts_with('/')
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/-._~?=&+,".contains(c))
        && !path.contains("//")
        && !path
            .split(['/', '?'])
            .any(|part| matches!(part, "." | ".."))
}

/// Take requests until the daemon ends. The file may still be a daemon's before this one.
pub(super) fn listen(home: &Path) -> io::Result<UnixListener> {
    let staged = home.join("proxy.new");
    let _ = std::fs::remove_file(&staged);
    let listener = UnixListener::bind(&staged)?;
    #[cfg(unix)]
    std::fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    std::fs::rename(&staged, home.join(SOCKET))?;
    Ok(listener)
}

pub(super) async fn run(shared: Arc<Shared>, listener: Option<UnixListener>) {
    // Before anything new is sent, so that only what an earlier daemon left is looked up.
    if shared.held.is_none() {
        git::look_up_left(&shared).await;
        super::channels::start_all(&shared).await;
    }
    let Some(listener) = listener else { return };
    loop {
        match listener.accept().await {
            Ok((stream, _)) => drop(tokio::spawn(serve(shared.clone(), stream))),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// The permission a connection's request goes by, and what for.
type Current = Arc<Mutex<Option<(String, String)>>>;

async fn serve(shared: Arc<Shared>, stream: UnixStream) {
    if sei_os::net::is_of_another_user(&stream) {
        return;
    }
    // Until a successor is there, or this one goes on. What asks then asks that one.
    let Some(_outward) = super::outward(&shared).await else {
        return;
    };
    let current = Current::default();
    let answering = hyper::service::service_fn(|request| {
        let (shared, current) = (shared.clone(), current.clone());
        Box::pin(async move {
            let path = request.uri().path().to_owned();
            let answer = match pass(&shared, &current, request).await {
                Ok(answer) => answer,
                Err(refused) if path.starts_with("/git/") => refused.git_answer(&path),
                Err(refused) => refused.answer(),
            };
            Ok::<_, Infallible>(answer)
        })
    });
    // One request each: when a connection that was used before dies, many clients, Git's among
    // them, make the request again by themselves.
    let mut serving =
        (http1::Builder::new().keep_alive(false)).serve_connection(TokioIo::new(stream), answering);
    loop {
        tokio::select! {
            done = std::future::poll_fn(|cx| serving.poll_without_shutdown(cx)) => match done {
                Ok(()) => break,
                Err(_) => return,
            },
            () = tokio::time::sleep(RECHECK) => {}
        }
        let now = current.lock().unwrap().clone();
        // Leaving here drops the connection to the service as well.
        if let Some((lease, what)) = now
            && allowed(&shared, &lease, &what).await.is_err()
        {
            return;
        }
    }
    // A refusal can come before the whole request was read. Closing with the rest unread would
    // take the refusal away from whoever is still sending.
    let mut stream = serving.into_parts().io.into_inner();
    let _ = stream.shutdown().await;
    let rest = async { tokio::io::copy(&mut stream, &mut tokio::io::sink()).await };
    let _ = tokio::time::timeout(LINGER, rest).await;
}

struct Denied(StatusCode, &'static str, String);

impl Denied {
    fn scope(message: impl Into<String>) -> Self {
        Self(StatusCode::FORBIDDEN, "SCOPE_FORBIDDEN", message.into())
    }

    /// As Git shows it.
    fn git_answer(self, path: &str) -> Response<through::Body> {
        let Self(status, code, message) = self;
        let message = format!("Sei: {code}: {message}");
        if path.ends_with(PUSH) {
            return git::answer(git_format::refusal(&message));
        }
        let mut answer = Response::new(whole(message));
        *answer.status_mut() = status;
        let plain = header::HeaderValue::from_static("text/plain");
        answer.headers_mut().insert(header::CONTENT_TYPE, plain);
        answer
    }

    /// In the shape that both providers' clients read a message from.
    fn answer(self) -> Response<through::Body> {
        let Self(status, code, message) = self;
        let body = serde_json::json!({ "type": "error",
            "error": { "type": code, "code": code, "message": format!("Sei: {message}") } });
        let mut answer = Response::new(whole(body.to_string()));
        *answer.status_mut() = status;
        let json = header::HeaderValue::from_static("application/json");
        answer.headers_mut().insert(header::CONTENT_TYPE, json);
        answer
    }
}

/// Read all of an answer. `Limited` would keep this from moving between threads.
pub(super) async fn all_of(mut rest: through::Body, most: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(frame) = rest.frame().await {
        let frame = frame.map_err(|e| e.to_string())?;
        body.extend_from_slice(frame.data_ref().map_or(&[], |data| &data[..]));
        if body.len() > most {
            return Err("the answer is too long".into());
        }
    }
    Ok(body)
}

pub(super) fn whole(body: impl Into<Bytes>) -> through::Body {
    let body = Full::new(body.into());
    body.map_err(|never| match never {}).boxed()
}

/// Whether the holder of this permission may do this right now. `git:<credential>:` alone is any
/// of what it may do there.
async fn allowed(shared: &Shared, lease: &str, what: &str) -> Result<Held, Denied> {
    let held = shared.proxy.registry.lock().unwrap().get(lease).cloned();
    let held = held.ok_or_else(|| Denied::scope("this permission is not in force"))?;
    let grants = shared.store.outbound_now(held.project, held.session).await;
    let grants = grants
        .map_err(|_| Denied::scope("no turn runs here that may use this, so nothing was sent"))?;
    let any = what.starts_with("git:") && what.ends_with(':');
    let fits = |grant: &str| grant == what || (any && grant.starts_with(what));
    if !grants.iter().any(|grant| fits(grant.as_str())) {
        return Err(Denied::scope(format!(
            "this project may not use {what}; an Owner can allow it with `sei project outbound`"
        )));
    }
    Ok(held)
}

/// Requests to a model that a harness makes; everything else at a provider is out of reach.
fn asks_model(api: Option<ModelApi>, path: &str) -> bool {
    match api {
        Some(ModelApi::Messages) => matches!(path, "/v1/messages" | "/v1/messages/count_tokens"),
        Some(ModelApi::Responses) => matches!(path, "/responses" | "/responses/compact"),
        None => false,
    }
}

async fn pass(
    shared: &Arc<Shared>,
    current: &Current,
    request: Request<Incoming>,
) -> Result<Response<through::Body>, Denied> {
    let given = (request.headers().get(header::AUTHORIZATION))
        .and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "))
        .or_else(|| request.headers().get("x-api-key")?.to_str().ok());
    let lease = hash(given.unwrap_or_default());
    let asked = request.uri().to_string();
    let mut parts = asked.splitn(4, '/').skip(1);
    let (kind, name) = (parts.next(), parts.next().unwrap_or_default());
    let rest = format!("/{}", parts.next().unwrap_or_default());
    // The same words for a credential that is not there: nothing is told to a stranger.
    let wrong = || Denied::scope("this permission is for something else, or not in force");
    let of = shared.proxy.registry.lock().unwrap().get(&lease).cloned();
    let credential = (shared.proxy.credentials.iter())
        .find(|c| c.name == name && class(c.kind).map(|(_, class)| class) == kind)
        .filter(|c| (of.as_ref()).is_some_and(|held| held.credential == c.name))
        .ok_or_else(wrong)?;
    if credential.kind == Kind::Git {
        return git::pass(shared, current, credential, &lease, &rest, request).await;
    }
    if request.headers().contains_key(header::CONTENT_ENCODING) {
        let message = "a packed request cannot be checked";
        return Err(Denied(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "INVALID_PARAMS",
            message.into(),
        ));
    }
    let (mut head, body) = request.into_parts();
    let body = Limited::new(body, MAX_REQUEST).collect().await;
    let body = body.map_err(|_| {
        let message = "the request is too large or broke off";
        Denied(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INVALID_PARAMS",
            message.into(),
        )
    })?;
    let body = body.to_bytes();
    let mut rest = rest;
    let what = match credential.kind {
        Kind::Llm => {
            #[derive(serde::Deserialize)]
            struct Asked {
                model: String,
            }
            let path = rest.split('?').next().unwrap_or_default();
            if head.method != Method::POST || !asks_model(credential.api(), path) {
                return Err(Denied::scope("only a model can be asked here"));
            }
            // A second `model` is an error, so the service cannot read another one than this.
            let asked: Asked = serde_json::from_slice(&body)
                .map_err(|_| Denied::scope("the request names no model"))?;
            format!("llm:{name}:{}", asked.model)
        }
        Kind::AgUi => {
            if head.method != Method::POST || rest != "/" {
                return Err(Denied::scope("an agent can only be talked to here"));
            }
            if !credential.url.path().ends_with('/') {
                rest.clear();
            }
            OutboundGrant::agent(name).as_str().to_owned()
        }
        _ => {
            if head.method != Method::GET || !body.is_empty() || !plain_path(&rest) {
                return Err(Denied::scope("a service can only be read here"));
            }
            format!("svc:{name}:{rest}")
        }
    };
    // The length is that of the body again, whatever the request said.
    head.headers.remove(header::CONTENT_LENGTH);
    let request = Asking {
        lease: &lease,
        head,
        body,
        rest,
    };
    match credential.kind {
        Kind::Llm => ask_model(shared, current, credential, &what, request).await,
        _ => request.send(shared, current, credential, &what).await,
    }
}

/// A request as the harness made it, which may be sent with more than one credential.
struct Asking<'a> {
    lease: &'a str,
    head: hyper::http::request::Parts,
    body: Bytes,
    rest: String,
}

impl Asking<'_> {
    async fn send(
        &self,
        shared: &Shared,
        current: &Current,
        credential: &Credential,
        what: &str,
    ) -> Result<Response<through::Body>, Denied> {
        allowed(shared, self.lease, what).await?;
        *current.lock().unwrap() = Some((self.lease.to_owned(), what.to_owned()));
        let unavailable = |message: String| Denied(StatusCode::BAD_GATEWAY, "UNAVAILABLE", message);
        let base = credential.url.as_str().trim_end_matches('/');
        let url: url::Url = (format!("{base}{}", self.rest).parse())
            .map_err(|_| Denied::scope("the address is not valid"))?;
        let secret = shared.proxy.secret(credential, &shared.ambient).await;
        let secret = secret.map_err(unavailable)?;
        // Asking for the credential can take a person's time.
        allowed(shared, self.lease, what).await?;
        let request = Request::from_parts(self.head.clone(), whole(self.body.clone()));
        (shared.proxy.send(credential, &url, &secret, request)).await
    }
}

/// Send a request for a model. Where the account is at its limit and nothing was answered yet, the
/// next one that the project may use for the same model at the same address is tried.
async fn ask_model(
    shared: &Shared,
    current: &Current,
    leased: &Credential,
    what: &str,
    request: Asking<'_>,
) -> Result<Response<through::Body>, Denied> {
    let proxy = &shared.proxy;
    let model = what.splitn(3, ':').nth(2).unwrap_or_default();
    let held = proxy.registry.lock().unwrap().get(request.lease).cloned();
    let held = held.ok_or_else(|| Denied::scope("this permission is not in force"))?;
    let harness = leased.harness.as_deref().unwrap_or_default();
    // Without that, each of them finds out by itself.
    let closed = (shared.store.at_limit(harness, model).await).unwrap_or_default();
    let mut all: Vec<&Credential> = std::iter::once(leased)
        .chain(proxy.siblings(leased))
        .collect();
    // Nobody asked a person about this work, so nobody else pays for it than they allowed.
    let only = shared.store.routes(held.session).await;
    let only =
        only.map_err(|e| Denied(StatusCode::BAD_GATEWAY, "UNAVAILABLE", e.message.clone()))?;
    if let Some(only) = only {
        all.retain(|c| {
            let to = proxy.destination(&c.name);
            (only.iter())
                .any(|route| route.choice.provider == harness && Some(&route.to) == to.as_ref())
        });
        if all.is_empty() {
            return Err(Denied::scope(
                "you did not let work start by itself on this account, or not any more",
            ));
        }
    }
    let used = held.using.as_deref().unwrap_or(&leased.name);
    // The one that pays now keeps on paying while it can, and is asked if none can.
    all.sort_by_key(|c| (closed.contains(&Some(c.name.clone())), c.name != used));
    let mut left = None;
    for credential in all.into_iter().take(ACCOUNTS) {
        let what = format!("llm:{}:{model}", credential.name);
        let mine = credential.name == used;
        let began = std::time::Instant::now();
        let answer = request.send(shared, current, credential, &what).await;
        {
            let mut calls = held.calls.lock().unwrap();
            calls.count += 1;
            calls.failed += u32::from(!(answer.as_ref()).is_ok_and(|a| a.status().is_success()));
            calls.waited_ms += began.elapsed().as_millis() as u64;
        }
        let answer = match answer {
            Ok(answer) => answer,
            // The first refusal says more than that there is nobody else.
            Err(refused) => match left {
                Some(answer) => return Ok(answer),
                None if mine => return Err(refused),
                None => continue,
            },
        };
        let (answer, refused) = refusal(answer).await?;
        let busy = matches!(answer.status().as_u16(), 502..=504);
        let soon = |reached: &Reached| {
            let until = reached.until.unwrap_or(i64::MAX);
            !reached.hard && until <= jiff::Timestamp::now().as_second() + PATIENCE
        };
        match refused {
            Some(reached) if !soon(&reached) => {
                let told = (shared.store).account_used(
                    held.session,
                    &credential.name,
                    model,
                    Some(reached),
                );
                if let Err(e) = told.await {
                    crate::log!("sei: a limit was not kept: {}", e.message);
                }
                left = Some(answer);
            }
            None if busy => left = Some(answer),
            _ => {
                if !mine && answer.status().is_success() {
                    if let Some(held) = proxy.registry.lock().unwrap().get_mut(request.lease) {
                        held.using = Some(credential.name.clone());
                    }
                    let told =
                        (shared.store).account_used(held.session, &credential.name, model, None);
                    if let Err(e) = told.await {
                        crate::log!("sei: who pays was not kept: {}", e.message);
                    }
                }
                return Ok(answer);
            }
        }
    }
    left.ok_or_else(|| Denied::scope("this project may not use any account for that model"))
}

/// Whether an answer says that the account is at a limit. Only one that is an error is read.
async fn refusal(
    answer: Response<through::Body>,
) -> Result<(Response<through::Body>, Option<Reached>), Denied> {
    if answer.status().as_u16() < 400 {
        return Ok((answer, None));
    }
    let (head, body) = answer.into_parts();
    let body = all_of(body, MAX_REFUSAL).await.map_err(|why| {
        let why = format!("the service refused, and why was not readable: {why}");
        Denied(StatusCode::BAD_GATEWAY, "UNAVAILABLE", why)
    })?;
    let header = |name: &str| head.headers.get(name)?.to_str().ok();
    let now = jiff::Timestamp::now().as_second();
    let reached = sei_types::limit::refusal(head.status.as_u16(), header, &body, now);
    Ok((Response::from_parts(head, whole(body)), reached))
}

#[cfg(test)]
#[tokio::test]
async fn one_password_is_not_asked_while_offline() {
    let kept =
        r#"{"name":"x","kind":"service","url":"https://api.example.test","auth":"op://v/i/f"}"#;
    // Whether it could be started does not matter then.
    let ambient = HashMap::from([("PATH".to_owned(), "/nowhere".to_owned())]);
    let offline = Arc::new(AtomicBool::new(true));
    let all = vec![serde_json::from_str(kept).unwrap()];
    let proxy = Proxy::new(all, &ambient, offline.clone()).unwrap();
    let why = proxy.unlock("x", &ambient).await.unwrap_err();
    assert!(why.contains("offline"), "{why}");
    offline.store(false, std::sync::atomic::Ordering::Relaxed);
    let why = proxy.unlock("x", &ambient).await.unwrap_err();
    assert!(why.contains("could not be started"), "{why}");

    #[cfg(unix)]
    late_secrets_are_in_no_line_of_the_log(offline).await;
}

/// What 1Password hands over long after the daemon started.
#[cfg(all(test, unix))]
async fn late_secrets_are_in_no_line_of_the_log(offline: Arc<AtomicBool>) {
    let bin = tempfile::tempdir().unwrap();
    let op = bin.path().join("op");
    std::fs::write(&op, "#!/bin/sh\nprintf synth-late-secret\n").unwrap();
    let run = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(&op, run).unwrap();
    let ambient = HashMap::from([("PATH".to_owned(), bin.path().display().to_string())]);
    assert!(crate::log::clean("a synth-late-secret").contains("synth-late"));
    // Also one that only gets a token from a login service, and none came.
    let kept = r#"{"name":"y","kind":"service","url":"https://api.example.test","auth":"op://v/i/f",
        "oauth":{"url":"https://login.example.test","client":"c","grant":"refresh_token","scope":"s"}}"#;
    let all = vec![serde_json::from_str(kept).unwrap()];
    let proxy = Proxy::new(all, &ambient, offline).unwrap();
    let why = proxy.unlock("y", &ambient).await.unwrap_err();
    assert!(why.contains("login service"), "{why}");
    assert!(!crate::log::clean("a synth-late-secret").contains("synth-late"));
}
