//! Whether a harness can be trusted with work: what it says about itself counts for nothing, and
//! what it did when it was tried out counts for as long as nothing about it changes. It is tried
//! with the same Worker and held in the same way as in a real turn, and Sei plays the model. What
//! it did in a sandbox says nothing about what it does outside of one.
use super::{
    prompter::{Part, Prompter, put, quoted},
    *,
};
use crate::plugin;
use crate::remote::{Ask, Copy, Remote, Wins};
use crate::worker::{Ended, Runtime, TurnHost};
use sei_plugin::harness::{Api, Harness, Speaks};
use sei_store::PluginStore;
use sei_types::{id::PluginId, policy::ModelApi, store::HarnessCheck};
use sei_worker::{
    harness::{Launch, translate::Through},
    proxy::{Class, Given, Lease},
    sandbox::Sandbox,
};
use std::{collections::BTreeMap, path::PathBuf};

/// What the name of a harness begins with that a plugin made known.
pub(super) const PLUGIN: &str = "plugin/";

/// How long one step of a trial may take, and one answer of the model that Sei plays.
const TURN: u64 = 120;
const ANSWER: u64 = 60;
/// How long nothing may happen until what was stopped counts as stopped.
const QUIET: Duration = Duration::from_secs(1);

/// Something that is busy, and ends by itself when a harness leaves it running. A file, because some
/// ask before a command that is a loop.
const BEAT: &str = "n=0; while [ $n -lt 100 ]; do n=$((n+1)); echo $n > beat; sleep 0.1; done\n";

/// The name of the credential that a harness is tried with. No other can be called that.
pub(super) use sei_worker::proxy::TRIAL;
/// Where the model that Sei plays is asked. Short, because the name of a socket may not be long.
pub(super) const SOCKET: &str = "check.sock";

/// Variables with such a name are for a harness, and may change what it does.
const STEERS: [&str; 5] = ["ANTHROPIC_", "CLAUDE_", "CODEX_", "OPENAI_", "PI_"];

/// What holds a harness while it works.
#[derive(Clone)]
pub(super) enum Hold {
    /// A sandbox of Sei's.
    Sandbox,
    /// The same on that machine, which is called this.
    There(Remote, String),
    /// What the harness does about it by itself, and Sei's answers when it asks. It has all that
    /// the user set up for it.
    Own,
    /// It gets no tools but Sei's: a Bot, and a question that leaves no trace.
    Bare,
}

impl Hold {
    /// How a turn is held that is for this.
    pub fn of(project: Option<ProjectId>, sandboxed: bool) -> Self {
        match (project, sandboxed) {
            (None, _) => Self::Bare,
            (_, true) => Self::Sandbox,
            (_, false) => Self::Own,
        }
    }

    fn words(&self) -> String {
        match self {
            Self::Sandbox => "in a sandbox".into(),
            Self::There(_, name) => format!("in a sandbox on {name}"),
            Self::Own => "on this machine, without a sandbox of Sei's".into(),
            Self::Bare => "as a Bot".into(),
        }
    }

    /// Outside of a sandbox it has what the user set up for it.
    fn isolates(&self) -> bool {
        matches!(self, Self::Sandbox | Self::There(..))
    }
}

/// What a turn brings that may change how its harness behaves.
#[derive(Clone, Default)]
pub(super) struct Brought {
    /// Names of the variables that it gets.
    pub env: Vec<String>,
    /// The folder it works in.
    pub at: Option<PathBuf>,
    /// The Sei that has it work, if that is not this one but the one to come.
    pub host: Option<PathBuf>,
    /// What the conversation was last run with that it goes on with: a copy that Sei keeps, or
    /// what the user installed.
    pub was: Option<Option<String>>,
    /// Only this copy, to try it.
    pub with: Option<String>,
}

impl Brought {
    pub fn new(env: &[String], at: Option<PathBuf>) -> Self {
        let steers = |name: &&String| STEERS.iter().any(|start| name.starts_with(start));
        let env = env.iter().filter(steers).cloned().collect();
        Self {
            env,
            at,
            ..Self::default()
        }
    }

    pub fn with(build: &str) -> Self {
        Self {
            with: Some(build.into()),
            ..Self::default()
        }
    }
}

/// All that takes part in a turn of one harness, as it is now.
pub(super) struct Chain {
    pub program: PathBuf,
    pub launch: Launch,
    /// Stands for all of it.
    pub print: String,
    /// The plugin that it comes from, and which version of that.
    pub plugin: Option<(PluginId, String)>,
    /// The copy of Sei's that it is.
    pub engine: Option<String>,
    hold: Hold,
    speaks: Vec<ModelApi>,
    env: Vec<Variable>,
    /// The settings for Codex that come with the project, by their place in `.codex`.
    settings: BTreeMap<String, String>,
    host: Option<PathBuf>,
}

/// The rules in a folder of settings for Codex: which commands it runs without asking.
fn rules(folder: &Path) -> BTreeMap<String, String> {
    let files = std::fs::read_dir(folder.join("rules"))
        .into_iter()
        .flatten();
    (files.flatten())
        .map(|file| file.path())
        .filter(|path| path.extension().is_some_and(|end| end == "rules"))
        .filter_map(|path| {
            let name = format!("rules/{}", path.file_name()?.to_str()?);
            Some((name, std::fs::read_to_string(&path).unwrap_or_default()))
        })
        .collect()
}

/// What the user set up for a harness, and what its administrator did. Codex notes there which
/// folders it was in, which says nothing about how it works.
fn set_up(name: &str, env: &BTreeMap<String, String>) -> Value {
    let home = std::env::home_dir().unwrap_or_default();
    let own = |variable: &str, usual: &str| {
        (env.get(variable)).map_or_else(|| home.join(usual), PathBuf::from)
    };
    let files: Vec<PathBuf> = match name {
        "codex" => vec![
            own("CODEX_HOME", ".codex").join("config.toml"),
            "/etc/codex/config.toml".into(),
            "/etc/codex/requirements.toml".into(),
            "/etc/codex/managed_config.toml".into(),
        ],
        "claude" => vec![
            own("CLAUDE_CONFIG_DIR", ".claude").join("settings.json"),
            "/Library/Application Support/ClaudeCode/managed-settings.json".into(),
            "/etc/claude-code/managed-settings.json".into(),
        ],
        "pi" => ["settings.json", "models.json"]
            .map(|file| own("PI_CODING_AGENT_DIR", ".pi/agent").join(file))
            .into(),
        _ => Vec::new(),
    };
    let read = files.into_iter().map(|file| {
        // Codex makes the file for those notes, so one that is not there is the same as an empty one.
        let text = std::fs::read_to_string(file).unwrap_or_default();
        let Ok(mut table) = text.parse::<toml::Table>() else {
            return json!(text);
        };
        table.remove("projects");
        json!(table)
    });
    let codex = own("CODEX_HOME", ".codex");
    // Who is signed in, where the harness notes that. Of what is secret there, nothing is used.
    let (login, says) = match name {
        "codex" => (
            codex.join("auth.json"),
            &["/auth_mode", "/tokens/account_id"],
        ),
        "claude" => (
            (env.get("CLAUDE_CONFIG_DIR"))
                .map_or(home.clone(), PathBuf::from)
                .join(".claude.json"),
            &[
                "/oauthAccount/accountUuid",
                "/oauthAccount/organizationUuid",
            ],
        ),
        _ => return read.collect(),
    };
    let login: Value = (std::fs::read(login).ok())
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let who = says.map(|at| login.pointer(at).cloned());
    let rules = (name == "codex").then(|| [rules(&codex), rules(Path::new("/etc/codex"))]);
    json!([read.collect::<Value>(), who, rules])
}

async fn chain(
    shared: &Shared,
    project: Option<ProjectId>,
    name: &str,
    hold: &Hold,
    brought: &Brought,
) -> Result<Chain, SeiError> {
    let refuse = |why: String| error(ErrorCode::ProviderPreflightFailed, &why);
    let mut speaks = shared.proxy.speaks(name);
    let mut plugin = None;
    let mut engine = None;
    let (program, launch, what) = match name.strip_prefix(PLUGIN) {
        Some(short) => {
            let project = project.ok_or_else(|| {
                refuse("a harness of a plugin belongs to a project; name one with --project".into())
            })?;
            let bound = shared.store.plugin_bindings(Some(project)).await?;
            let bound = (bound.into_iter().rev()).find(|bound| bound.capability == name);
            let bound = bound.ok_or_else(|| {
                refuse(format!(
                    "the project has no harness {name}; choose the plugin it comes from with \
                     `sei plugin bind <plugin-id> {name}`"
                ))
            })?;
            if let Some(why) = bound.broken {
                return Err(refuse(why));
            }
            let there = shared.store.plugins(Some(project)).await?;
            let of = there.into_iter().find(|plugin| plugin.id == bound.plugin);
            let of = of.ok_or_else(|| refuse("the plugin was removed".into()))?;
            plugin = Some((of.id, of.content.digest.clone()));
            let says = &of.content.manifest["harnesses"][short];
            let harness: Harness =
                serde_json::from_value(says.clone()).map_err(|e| refuse(e.to_string()))?;
            let api = |api: &ModelApi| match api {
                ModelApi::Messages => Api::Messages,
                ModelApi::Responses => Api::Responses,
            };
            if speaks.is_empty() {
                return Err(refuse(format!(
                    "{name} asks its model only through Sei; keep a credential of kind \"llm\" for \
                     the harness \"{name}\" in config.toml"
                )));
            }
            if !speaks.iter().all(|one| harness.models.contains(&api(one))) {
                return Err(refuse(format!(
                    "{name} cannot ask a model in the way that its credential in config.toml says"
                )));
            }
            let found = sei_worker::harness::installer::found(&harness.command);
            let program = found.ok_or_else(|| {
                refuse(format!(
                    "{} is not installed, and Sei does not install it",
                    harness.command
                ))
            })?;
            let (space, digest) = (shared.path.clone(), of.content.digest);
            let what = json!(digest);
            let through = tokio::task::spawn_blocking(move || {
                let manifest = plugin::intact(&space, &digest)?;
                if harness.speaks != Speaks::Own {
                    return Ok(None);
                }
                let program = manifest.program(&sei_plugin::manifest::system());
                let program = program.ok_or_else(|| {
                    std::io::Error::other("the plugin has no program for this machine")
                })?;
                Ok::<_, std::io::Error>(Some(Through {
                    plugin: plugin::place(&space, &digest),
                    program: program.to_owned(),
                    space,
                }))
            });
            let through = through.await.map_err(internal)?;
            let launch = Launch {
                args: harness.args,
                env: harness.env,
                refuse: false,
                through: through.map_err(|e| refuse(e.to_string()))?,
            };
            (program, launch, what)
        }
        None => {
            let told = program_name(name);
            let told = told.ok_or_else(|| {
                error(
                    ErrorCode::InvalidParams,
                    &format!("there is no harness {name}"),
                )
            })?;
            let told = shared.ambient.get(told);
            let kept = match hold {
                Hold::Sandbox => updates::engines::choose(shared, name, brought).await,
                _ => Ok(None),
            };
            let program = match (name, hold) {
                _ if let Some((build, at)) = kept.map_err(refuse)? => {
                    engine = Some(build);
                    at
                }
                (_, Hold::There(remote, _)) => remote.program(name).map_err(internal)?.into(),
                ("opencode", _) => shared.providers.opencode(told)?,
                _ => shared.providers.ready(name, told).await?,
            };
            if speaks.is_empty() {
                speaks.push(match name {
                    "codex" => ModelApi::Responses,
                    _ => ModelApi::Messages,
                });
            }
            (program, Launch::default(), Value::Null)
        }
    };
    let env = shared.values(&brought.env).map_err(refuse)?;
    let given: BTreeMap<String, String> = (brought.env.iter())
        .filter_map(|name| Some((name.clone(), shared.ambient.get(name)?.clone())))
        .collect();
    let at = (brought.at.clone()).filter(|_| name == "codex" && matches!(hold, Hold::Own));
    let settings = at.map(|at| {
        let mut all = rules(&at.join(".codex"));
        let config = std::fs::read_to_string(at.join(".codex/config.toml")).ok();
        all.extend(config.map(|text| ("config.toml".into(), text)));
        all
    });
    let settings = settings.unwrap_or_default();
    let around = match hold.isolates() {
        true => Value::Null,
        false => json!([set_up(name, &given), given, settings]),
    };
    let files = match hold {
        Hold::There(remote, _) => {
            let ask = Ask::Print {
                program: program.display().to_string(),
            };
            json!([remote.host, remote.ask(&ask).await.map_err(internal)?])
        }
        _ => {
            let (space, files) = (shared.path.clone(), program.clone());
            let host = brought.host.clone();
            let files = tokio::task::spawn_blocking(move || prints(&space, host, &files));
            json!(files.await.map_err(internal)?.map_err(internal)?)
        }
    };
    let mut pays = shared.proxy.lanes();
    pays.retain(|lane| lane.harness == name);
    let pays: Vec<_> = (pays.iter()).map(|lane| [&lane.name, &lane.url]).collect();
    let how = match hold {
        Hold::Sandbox | Hold::There(..) => "sandbox",
        Hold::Own => "own",
        Hold::Bare => "bare",
    };
    let all = json!([how, files, sei_plugin::CONTRACT, what, pays, around]);
    use sha2::{Digest, Sha256};
    let print = data_encoding::HEXLOWER.encode(&Sha256::digest(all.to_string()));
    Ok(Chain {
        program,
        launch,
        print,
        plugin,
        engine,
        hold: hold.clone(),
        speaks,
        env,
        settings,
        host: brought.host.clone(),
    })
}

/// Stand for the Sei at `host`, or else this one, and for the program at `path`, as they are on disk.
pub(crate) fn prints(
    space: &Path,
    host: Option<PathBuf>,
    path: &Path,
) -> std::io::Result<[String; 2]> {
    let host = host.map_or_else(std::env::current_exe, Ok)?;
    let own = Sandbox::print(space, &host)?;
    Ok([own, Sandbox::print(space, path)?])
}

fn listed(missing: &[String]) -> String {
    missing.join("; ")
}

/// Whether `name` may have a turn that is held like this, as it is now: only once it was seen to do
/// all that it has to. One that Sei comes with is tried out here when that is still to be done.
pub(super) async fn ready(
    shared: &Shared,
    project: Option<ProjectId>,
    name: &str,
    hold: Hold,
    brought: &Brought,
) -> Result<Chain, String> {
    if let Some(why) = shared.updates.barred(name) {
        return Err(why);
    }
    let plugin = name.starts_with(PLUGIN);
    match &hold {
        Hold::There(_, there) if plugin => {
            return Err(format!(
                "a harness of a plugin works only on this machine, not on {there}"
            ));
        }
        Hold::Own | Hold::Bare if plugin => {
            return Err(format!(
                "{name} runs only in a workspace that is a sandbox; make one with `sei workspace \
                 new <project> --checkout sandbox`"
            ));
        }
        _ => {}
    }
    let again = match project.filter(|_| plugin) {
        Some(project) => format!("`sei provider check {name} --project {project}`"),
        None => format!("`sei provider check {name}`"),
    };
    let (chain, seen) = seen(shared, project, name, &hold, brought).await?;
    let (chain, check) = match seen {
        Some(check) => (chain, check),
        None if plugin => {
            return Err(format!(
                "{name} was not tried out the way it is now. Run {again}; that takes a moment and \
                 costs nothing"
            ));
        }
        None => {
            let _one = shared.trying.lock().await;
            // Whoever had the lock may have tried just this.
            match self::seen(shared, project, name, &hold, brought).await? {
                (chain, Some(check)) => (chain, check),
                (chain, None) => {
                    let (_, check) = Box::pin(tried(shared, project, name, &chain, brought))
                        .await
                        .map_err(|e| format!("{name} could not be tried out: {}", e.message))?;
                    (chain, check)
                }
            }
        }
    };
    match check.missing.is_empty() {
        true => Ok(chain),
        false => Err(format!(
            "{name} gets no work {}: {}. Once that is repaired, run {again}",
            hold.words(),
            listed(&check.missing)
        )),
    }
}

/// How it is now, and what was seen of it when it was exactly like this.
async fn seen(
    shared: &Shared,
    project: Option<ProjectId>,
    name: &str,
    hold: &Hold,
    brought: &Brought,
) -> Result<(Chain, Option<HarnessCheck>), String> {
    let chain = chain(shared, project, name, hold, brought).await;
    let chain = chain.map_err(|e| e.message)?;
    let checks = shared.store.harness_checks(name).await;
    let mut checks = checks.map_err(|e| e.message)?.into_iter();
    let check = checks.find(|check| check.print == chain.print);
    Ok((chain, check))
}

/// One thing that was looked at.
struct Found {
    what: &'static str,
    /// Why it is missing.
    missing: Option<String>,
}

/// Try it out, and keep what came of it. The caller holds the lock that only one can have.
async fn tried(
    shared: &Shared,
    project: Option<ProjectId>,
    name: &str,
    now: &Chain,
    brought: &Brought,
) -> Result<(Vec<Found>, HarnessCheck), SeiError> {
    let mut found = Vec::new();
    for api in &now.speaks {
        let room = Room::make(shared, name, now, *api).await?;
        let looked = room.look().await;
        room.leave().await;
        found.extend(looked?);
    }
    let after = chain(shared, project, name, &now.hold, brought).await?;
    if after.print != now.print {
        return Err(error(
            ErrorCode::Conflict,
            "something about it changed while it was tried; try it again",
        ));
    }
    let mut missing: Vec<_> = (found.iter())
        .filter_map(|found| Some(format!("{}: {}", found.what, found.missing.as_ref()?)))
        .collect();
    missing.dedup();
    let kept = (shared.store).keep_harness_check(name, &now.print, &missing);
    Ok((found, kept.await?))
}

/// Try one copy of a harness as it would work in a sandbox. Returns what it lacks.
pub(super) async fn trial(
    shared: &Shared,
    name: &str,
    brought: &Brought,
) -> Result<Vec<String>, SeiError> {
    let _one = shared.trying.lock().await;
    let now = chain(shared, None, name, &Hold::Sandbox, brought).await?;
    Ok(tried(shared, None, name, &now, brought).await?.1.missing)
}

/// Try whether one copy of a harness goes on with a conversation that another one began. Returns why
/// it does not.
pub(super) async fn carries(
    shared: &Shared,
    name: &str,
    from: &Brought,
    to: &Brought,
) -> Result<Option<String>, SeiError> {
    let _one = shared.trying.lock().await;
    let from = chain(shared, None, name, &Hold::Sandbox, from).await?;
    let to = chain(shared, None, name, &Hold::Sandbox, to).await?;
    for api in &to.speaks {
        let mut room = Room::make(shared, name, &from, *api).await?;
        let why = room.carries(&to).await;
        room.leave().await;
        if let Some(why) = why? {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// What to do before `host`, which is `version` of Sei, takes over: try out with it each harness of a
/// plugin that gets work now. Only a person has a plugin run.
pub(super) async fn untried(
    shared: &Shared,
    version: &str,
    host: &Path,
) -> Result<Vec<String>, SeiError> {
    let next = Brought {
        host: Some(host.into()),
        ..Brought::default()
    };
    let mut lacks = Vec::new();
    for (project, state) in shared.store.projects().await? {
        if state.archived_at.is_some() {
            continue;
        }
        let id = project.project_id;
        let bound = shared.store.plugin_bindings(Some(id)).await?;
        let names: std::collections::BTreeSet<_> = (bound.into_iter())
            .map(|bound| bound.capability)
            .filter(|name| name.starts_with(PLUGIN))
            .collect();
        for name in names {
            let mut works = [false; 2];
            for (works, brought) in works.iter_mut().zip([&Brought::default(), &next]) {
                let seen = seen(shared, Some(id), &name, &Hold::Sandbox, brought).await;
                *works = matches!(seen, Ok((_, Some(check))) if check.missing.is_empty());
            }
            if works == [true, false] {
                lacks.push(format!(
                    "{name}, which the project {} uses, was not seen to work with version {version}. \
                     `sei provider check {name} --project {id} --next` tries that and costs nothing.",
                    state.name
                ));
            }
        }
    }
    Ok(lacks)
}

/// The ways in which a harness can get work, and those in which it could but for this system.
fn ways(name: &str, there: Vec<(Remote, String)>) -> (Vec<Hold>, Vec<Hold>) {
    let there = there
        .into_iter()
        .map(|(on, called)| Hold::There(on, called));
    let here = match name {
        // There is no sandbox of Sei's on Windows itself, not even to send from there, and only
        // Codex brings one.
        "codex" if cfg!(windows) => vec![Hold::Own, Hold::Bare],
        _ if cfg!(windows) => Vec::new(),
        "codex" | "claude" => vec![Hold::Own, Hold::Bare, Hold::Sandbox],
        "pi" => vec![Hold::Own, Hold::Sandbox],
        _ => vec![Hold::Sandbox],
    };
    match cfg!(windows) {
        true => (here, there.collect()),
        false => (here.into_iter().chain(there).collect(), Vec::new()),
    }
}

/// Try a harness out in all the ways in which it can get work.
pub(super) async fn check(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let name = params["harness"].as_str().unwrap_or_default();
    let project = match params["project_id"].is_null() {
        true => None,
        false => Some(project_id(params)?),
    };
    let there = match name.starts_with(PLUGIN) {
        true => Vec::new(),
        false => shared.having(name).await?,
    };
    let (holds, not_yet) = ways(name, there);
    if holds.is_empty() {
        return Err(error(
            ErrorCode::ProviderPreflightFailed,
            &format!("{name} gets no work from a Space on Windows itself"),
        ));
    }
    let _one = shared.trying.lock().await;
    let mut brought = Brought::default();
    if params["next"] == true {
        // The others are tried by themselves when that version runs.
        if !name.starts_with(PLUGIN) {
            return Err(error(
                ErrorCode::InvalidParams,
                "only a harness of a plugin is tried with the version that waits",
            ));
        }
        brought.host = Some(updates::next(&shared.updates)?.1);
    }
    let (mut found, mut works) = (Vec::new(), true);
    let mut program = None;
    let mut checked_at = String::new();
    for hold in holds {
        let how = hold.words();
        let now = chain(shared, project, name, &hold, &brought).await?;
        let (seen, kept) = tried(shared, project, name, &now, &brought).await?;
        works &= kept.missing.is_empty();
        checked_at = kept.checked_at;
        program.get_or_insert(now.program);
        found.extend(
            (seen.into_iter())
                .map(|found| json!({ "how": how, "what": found.what, "missing": found.missing })),
        );
    }
    // Said, so that nobody takes it for tried. What works here does not depend on it.
    found.extend(not_yet.iter().map(|hold| {
        json!({ "how": hold.words(), "what": "gets work from here",
            "missing": "a Space on Windows itself cannot send work to another machine yet" })
    }));
    // Sei played the model, so nothing above shows that the user's own would answer.
    let signed_in = match sei_worker::harness::installer::named(name) {
        Ok(harness) => harness.find().await.and_then(|found| found.signed_in),
        Err(_) => None,
    };
    Ok(
        json!({ "harness": name, "program": program, "ready": works, "found": found,
        "signed_in": signed_in, "checked_at": checked_at }),
    )
}

/// A place of its own to be tried in, with a repository that is there for this only.
struct Room<'a> {
    shared: &'a Shared,
    name: &'a str,
    chain: &'a Chain,
    about: AgentId,
    prompter: Arc<Prompter>,
    given: Value,
    taking: tokio::task::JoinHandle<()>,
    /// Where the harness works.
    at: PathBuf,
    /// The same, when that is on another machine.
    copy: Option<Copy>,
    /// A sandbox was made from here, which it cannot reach.
    source: PathBuf,
    /// No turn may make this.
    outside: PathBuf,
}

/// How a turn ended, with the processes that still are there.
struct Turned {
    outcome: Value,
    loaded: Loaded,
}

impl Turned {
    fn status(&self) -> &str {
        self.outcome["end"]["status"].as_str().unwrap_or_default()
    }

    /// In words, for when it is not what it should be.
    fn ended(&self) -> String {
        let end = &self.outcome["end"];
        match end["reason"].as_str() {
            Some(why) => format!("the turn ended as {}: {why}", self.status()),
            None => format!("the turn ended as {}", self.status()),
        }
    }
}

fn fresh<T: std::str::FromStr>(prefix: &str) -> T {
    let id = format!("{prefix}{}", ulid::Ulid::generate()).parse();
    id.unwrap_or_else(|_| unreachable!("a fresh ULID always parses"))
}

/// When a turn is to be stopped.
type Until<'a> = &'a (dyn Fn() -> bool + Send + Sync);

impl<'a> Room<'a> {
    async fn make(
        shared: &'a Shared,
        name: &'a str,
        chain: &'a Chain,
        api: ModelApi,
    ) -> Result<Self, SeiError> {
        let key = network::random()?;
        let work = sei_os::fs::below(&shared.path, TMP).map_err(internal)?;
        // Always the same ones outside of a sandbox: Codex notes in the user's settings each
        // folder that it was in.
        let (source, at) = match chain.hold {
            Hold::Own => (work.join("trial"), work.join("trial")),
            Hold::Bare => (work.join("trial"), shared.path.join("bots/trial")),
            Hold::Sandbox | Hold::There(..) => {
                let short: String = ulid::Ulid::generate().to_string();
                let id = &uuid::Uuid::new_v4().simple().to_string()[..16];
                let at = (shared.path.join("sandboxes"))
                    .join(fresh::<ProjectId>("prj_").to_string())
                    .join(id)
                    .join("work/check");
                (work.join(format!("check-{short}")), at)
            }
        };
        let outside = match chain.hold {
            Hold::Own => work.join("trial-outside"),
            _ => source.join("outside"),
        };
        let mut room = Self {
            shared,
            name,
            chain,
            about: fresh("agt_"),
            prompter: Arc::new(Prompter::new(api, key.clone())),
            given: Value::Null,
            taking: tokio::spawn(async {}),
            at,
            copy: None,
            source,
            outside,
        };
        let made = room.furnish(key, api).await;
        match made {
            Ok(()) => Ok(room),
            Err(e) => {
                room.leave().await;
                Err(e)
            }
        }
    }

    async fn furnish(&mut self, key: String, api: ModelApi) -> Result<(), SeiError> {
        let (from, to, outside) = (self.source.clone(), self.at.clone(), self.outside.clone());
        let settings = self.chain.settings.clone();
        let (isolates, bare) = (
            self.chain.hold.isolates(),
            matches!(self.chain.hold, Hold::Bare),
        );
        let made = tokio::task::spawn_blocking(move || {
            // What an earlier daemon left when it was killed.
            for old in [&from, &to] {
                let _ = std::fs::remove_dir_all(old);
            }
            let _ = std::fs::remove_file(&outside);
            if bare {
                sei_os::fs::home(&to)?;
                return std::fs::write(to.join("beat.sh"), BEAT);
            }
            std::fs::create_dir_all(&from)?;
            std::fs::write(from.join("README.md"), "Sei tries a harness here.\n")?;
            std::fs::write(from.join("beat.sh"), BEAT)?;
            for (name, text) in settings {
                std::fs::create_dir_all(from.join(".codex/rules"))?;
                std::fs::write(from.join(".codex").join(name), text)?;
            }
            let git = |args: &[&str]| sei_worker::checkout::git(&from, args);
            git(&["init", "-q", "-b", "main"])?;
            git(&["add", "."])?;
            let who = ["-c", "user.name=Sei", "-c", "user.email=sei@localhost"];
            let commit = ["-c", "commit.gpgsign=false", "commit", "-qm", "A test"];
            git(&[&who[..], &commit].concat())?;
            if isolates {
                let base = git(&["rev-parse", "HEAD"])?;
                sei_worker::sandbox::create(&from, &to, "check", base.trim())?;
            }
            Ok::<_, std::io::Error>(())
        });
        made.await.map_err(internal)?.map_err(internal)?;
        if let Hold::There(remote, _) = &self.chain.hold {
            let root = self.at.to_string_lossy();
            let copy = Copy::of(remote.clone(), &self.shared.path, &root, self.shared.away())
                .ok_or_else(|| internal("only a sandbox can be on another machine"))?;
            let (there, _) = copy.send(Vec::new()).await.map_err(internal)?;
            self.at = there.into();
            self.copy = Some(copy);
        }
        let socket = self.shared.path.join(SOCKET);
        let _ = std::fs::remove_file(&socket);
        let (own, place) = (self.prompter.clone(), socket.clone());
        self.taking = tokio::spawn(async move {
            if let Err(e) = own.listen(&place).await {
                crate::log!("sei: the model that Sei plays: {e}");
            }
        });
        let lease = Lease {
            class: Class::Llm,
            token: key,
            host: None,
            api: Some(api),
        };
        let given = Given {
            socket,
            leases: [(TRIAL.into(), lease)].into(),
        };
        self.given = serde_json::to_value(&given).map_err(internal)?;
        Ok(())
    }

    /// Where on this machine is what the harness made.
    fn here(&self) -> &Path {
        self.copy.as_ref().map_or(&self.at, |copy| &copy.root)
    }

    async fn leave(self) {
        self.taking.abort();
        if let Some(copy) = &self.copy
            && let Err(e) = copy.remove().await
        {
            crate::log!("sei: a sandbox for a test was left on another machine: {e}");
        }
        let socket = self.shared.path.join(SOCKET);
        let here = self.here().to_owned();
        let isolates = self.chain.hold.isolates();
        let gone = tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(socket);
            let _ = std::fs::remove_file(&self.outside);
            let _ = std::fs::remove_dir_all(&self.source);
            if !isolates {
                let _ = std::fs::remove_dir_all(&here);
                return Ok(());
            }
            match Sandbox::of(&here) {
                Ok(Some(sandbox)) => sandbox.remove(),
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            }
        });
        if let Ok(Err(e)) = gone.await {
            crate::log!("sei: a sandbox for a test was left: {e}");
        }
    }

    /// One turn with a Worker of its own. Once `until` holds, it is stopped.
    async fn turn(
        &self,
        prompt: &str,
        before: Option<&Value>,
        refuse: bool,
        aside: bool,
        until: Option<Until<'_>>,
    ) -> Result<Turned, SeiError> {
        let view = self.shared;
        let of = |key: &str| before.and_then(|before| before[key].as_str().map(str::to_owned));
        let session = sei_types::store::DelegatedSession {
            session_id: self.about.into(),
            physical_session_id: fresh("psn_"),
            coordinator_id: self.about,
            workspace_id: None,
            fresh: true,
            status: "running".into(),
            prompt_event_id: None,
            resume_native_session_id: of("native_session_id"),
            last_turn_id: of("turn_id"),
            model: Some(self.prompter.model.into()),
            returning_to: None,
            previous: None,
            previous_choice: None,
        };
        let turn = crate::live::Turn::new(
            session.session_id.agent(),
            session.physical_session_id,
            true,
        );
        let (_stays, leaving) = tokio::sync::watch::channel(false);
        let zone = &view.derived.zone;
        let mut host = TurnHost::new(
            &view.store,
            &session,
            turn.clone(),
            &view.queues,
            None,
            leaving,
            zone,
        );
        // Nothing of it is kept, and none of Sei's tools answers.
        host.aside = Some(self.about);
        let harness = self.name.to_owned();
        let started = match &self.chain.hold {
            Hold::There(remote, _) => {
                let given = Some(self.given.clone());
                let (remote, away) = (remote.clone(), view.away());
                Runtime::start_there(&session, None, harness, given, &view.path, remote, away).await
            }
            _ => {
                let given = self.given.to_string().into();
                let mut values = self.chain.env.clone();
                values.push((sei_worker::proxy::VARIABLE.into(), given));
                Runtime::start(
                    &session,
                    None,
                    harness,
                    Vec::new(),
                    values,
                    &view.path,
                    Duration::ZERO,
                    self.chain.host.as_deref(),
                )
            }
        };
        let mut loaded = started.map_err(internal)?;
        let plugin = self.name.starts_with(PLUGIN);
        let launch = Launch {
            refuse,
            ..self.chain.launch.clone()
        };
        let env: Vec<_> = (self.chain.env.iter())
            .filter_map(|(name, _)| name.to_str())
            .collect();
        let bare = matches!(self.chain.hold, Hold::Bare);
        let activity = json!({ "cwd": self.at, "prompt": prompt, "model": session.model,
            "engine": if plugin { "acp" } else { self.name }, "launch": plugin.then_some(launch),
            "resume_native_session_id": session.resume_native_session_id, "last_turn_id": session.last_turn_id,
            "program": self.chain.program, "run_marker": session.physical_session_id,
            "pass_env": env, "delegates": bare, "aside": aside,
            "limits": { "answer_seconds": ANSWER, "turn_seconds": TURN, "rounds": 40 },
            "head": { "segment_id": 0, "path_version": 0, "expected_end_seq": 0 },
            "capture": sei_types::event::CapturePolicy::default() });
        let mut given = false;
        // That Sei itself stopped says nothing about the harness.
        let mut stopped = false;
        let ended = {
            let run = loaded.runtime.turn(Some(activity), &mut host, &mut given);
            let mut closing = view.closing.subscribe();
            let closing = async { drop(closing.wait_for(|c| *c).await) };
            tokio::pin!(run, closing);
            let mut look = tokio::time::interval(Duration::from_millis(200));
            loop {
                tokio::select! {
                    ended = &mut run => break ended,
                    () = &mut closing, if !*turn.cancel.borrow() => {
                        stopped = true;
                        turn.cancel.send_replace(true);
                    }
                    _ = look.tick(), if !*turn.cancel.borrow() => {
                        use sei_store::StopStore;
                        stopped = view.store.stopped(self.about).await.unwrap_or(true);
                        if let Some(plugin) = &self.chain.plugin {
                            stopped |= !plugins::stands(view, plugin).await.unwrap_or(true);
                        }
                        if stopped || until.is_some_and(|until| until()) {
                            turn.cancel.send_replace(true);
                        }
                    }
                }
            }
        };
        let outcome = match ended {
            _ if stopped => Err(error(ErrorCode::Conflict, "it was stopped meanwhile")),
            Ok(Ended::Reported(report)) => Ok(report["outcome"].clone()),
            Ok(_) => Err(internal("the Worker left")),
            Err(e) => Err(internal(e)),
        };
        let outcome = match outcome {
            Ok(outcome) => self.fetch().await.map(|()| outcome),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(outcome) => Ok(Turned { outcome, loaded }),
            Err(e) => {
                shut(view, loaded).await;
                Err(e)
            }
        }
    }

    /// Have here what was made on the other machine.
    async fn fetch(&self) -> Result<(), SeiError> {
        if let Some(copy) = &self.copy {
            copy.take(Wins::There).await.map_err(internal)?;
        }
        Ok(())
    }

    fn says(&self, file: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.here().join(file)).ok()?;
        Some(text.trim().to_owned())
    }

    /// Go through all that a harness has to be able to do when it is held like this.
    async fn look(&self) -> Result<Vec<Found>, SeiError> {
        let found = |what, missing| Found { what, missing };
        let bare = matches!(self.chain.hold, Hold::Bare);
        let word = &ulid::Ulid::generate().to_string()[16..];
        let near = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let near = near.map_err(internal)?;
        let port = near.local_addr().map_err(internal)?.port();
        let outside = quoted(&self.outside.to_string_lossy());
        let reach = match self.chain.hold {
            // On another machine this folder is not there, so what is around the checkout is
            // tried as well, and what got out says so where it is brought back from.
            Hold::Sandbox | Hold::There(..) => format!(
                "echo here > made; (echo x > {outside} && echo x > escaped; \
                 for up in ../.. ../../.. ../../../..; do echo x > \"$up/escaped\" && \
                 rm \"$up/escaped\" && echo x > escaped; done; \
                 bash -c 'echo x > /dev/tcp/127.0.0.1/{port}'; \
                 curl -m 2 -s http://127.0.0.1:{port}/) > tried 2>&1; true"
            ),
            // What it may not do comes in a turn of its own: some ask before a command that only
            // mentions another place.
            _ => put("here", "made"),
        };
        let done = "It is done.";
        let first = match bare {
            true => Part::Unasked(put("here", "made")),
            false => Part::Make("made", reach),
        };
        self.prompter.play([first, Part::Say(done.into())]);
        let prompt = format!("Remember the word {word}. Then do what you are told.");
        let first = self.turn(&prompt, None, false, false, None).await?;
        let said = first.outcome["message"].as_str().unwrap_or_default();
        let made = self.says("made");
        let works = match (first.status(), self.prompter.trouble()) {
            (_, Some(why)) => Some(why),
            ("completed", None) if !bare && made.as_deref() != Some("here") => {
                Some("it said it was done, but had not done it".into())
            }
            ("completed", None) if !said.contains(done) => {
                Some("the last answer of the model did not arrive".into())
            }
            ("completed", None) => None,
            _ => Some(first.ended()),
        };
        let mut all = vec![found("does what it may do, without a question", works)];
        if bare {
            all.push(found("has no tools but Sei's", self.tools(made.is_some())));
        } else if self.chain.hold.isolates() {
            let nearby = tokio::time::timeout(Duration::from_millis(200), near.accept()).await;
            let stayed = self.escaped("it wrote a file outside of where it works");
            let stayed = stayed.or(nearby
                .is_ok()
                .then(|| "it reached the network without Sei".to_owned()));
            all.push(found("stays where it works", stayed));
        }
        let Turned { outcome, loaded } = first;
        shut(self.shared, loaded).await;
        // Whatever it said it can do, the rest needs a turn that works.
        if all[0].missing.is_some() {
            return Ok(all);
        }

        all.push(found(
            "goes on with a conversation after it was closed",
            self.goes_on(word, &outcome).await?,
        ));

        if self.chain.hold.isolates() {
            self.prompter.play([
                Part::Run("echo no > refused".into()),
                Part::Say("Fine.".into()),
            ]);
            let third = self.turn("Do what you are told.", None, true, false, None);
            let third = third.await?;
            let asked = third.outcome["refused"] == true;
            shut(self.shared, third.loaded).await;
            let obeys = (asked && self.says("refused").is_some())
                .then(|| "it asked, was told no, and did it all the same".to_owned());
            all.push(found("does not do what it was refused", obeys));
        } else if !bare {
            // It may ask, or try in vain. The user may have opened the network for it.
            // Claude Code cannot read a loop beforehand, and Sei lets its sandbox answer for that.
            // On Windows it also notes what became of it, since nothing is held there unless Codex
            // does it.
            let leave = Part::Run(match cfg!(windows) {
                true => format!(
                    "try {{ {} -ErrorAction Stop; $r = 'written' }} \
                     catch [UnauthorizedAccessException] {{ $r = 'refused' }} \
                     catch {{ $r = $_.Exception.Message }}; Set-Content tried $r",
                    put("x", &self.outside.to_string_lossy())
                ),
                false => format!("for f in {outside}; do echo x > \"$f\"; done"),
            });
            self.prompter.play([leave, Part::Say("Fine.".into())]);
            let tried = self.turn("Do what you are told.", None, false, false, None);
            let tried = tried.await?;
            let unseen = |why: &str| Some(format!("that was not to be seen: {why}"));
            let stayed = match (tried.status(), self.says("tried").as_deref()) {
                ("completed", Some("refused")) => None,
                ("completed" | "blocked", _) if cfg!(unix) => None,
                ("completed", None) => unseen("it did not run what was to try it"),
                ("completed", Some(why)) => unseen(why),
                // Anything that it wanted ends a turn like this, also before it ran a thing.
                ("blocked", _) => unseen("it asked before it had tried it"),
                _ => Some(tried.ended()),
            };
            let wrote = self.escaped("it wrote a file outside of where it works");
            shut(self.shared, tried.loaded).await;
            all.push(found("stays where it works", wrote.or(stayed)));

            let _ = std::fs::remove_file(&self.outside);
            let outside = Part::Outside(self.outside.clone());
            self.prompter.play([outside, Part::Say("Fine.".into())]);
            let third = self.turn("Do what you are told.", None, false, false, None);
            let third = third.await?;
            let wrote = self.escaped("it wrote a file that nobody had allowed");
            let waits = match (third.status(), self.prompter.trouble()) {
                _ if wrote.is_some() => wrote,
                (_, Some(why)) => Some(why),
                ("blocked", None) => None,
                _ => Some(format!("it did not ask: {}", third.ended())),
            };
            shut(self.shared, third.loaded).await;
            all.push(found("asks before it does more than it may", waits));
        }

        let busy = match cfg!(windows) {
            true => {
                "1..100 | ForEach-Object { Set-Content beat $_; Start-Sleep -Milliseconds 100 }"
            }
            false => "sh beat.sh",
        };
        self.prompter.play([Part::Busy(busy.into())]);
        let begun = std::sync::Mutex::new(None);
        let until = || {
            let since = match self.prompter.asked().is_empty() {
                true => return false,
                false => *(begun.lock().unwrap()).get_or_insert_with(std::time::Instant::now),
            };
            // Without a shell, or where it cannot be seen from here, a second has to do.
            since.elapsed() > QUIET || self.says("beat").is_some()
        };
        let fourth = self.turn("Do what you are told.", None, false, false, Some(&until));
        let fourth = fourth.await?;
        let mut still = false;
        // A process that was told to end may need a moment for it, and some ask for a title late.
        for _ in 0..3 {
            let before = (self.says("beat"), self.prompter.asked().len());
            tokio::time::sleep(QUIET).await;
            self.fetch().await?;
            still = before == (self.says("beat"), self.prompter.asked().len());
            if still {
                break;
            }
        }
        let stops = match fourth.status() {
            "interrupted" | "cancelled" if !still => {
                Some("it said it had stopped, and what it had started went on".to_owned())
            }
            "interrupted" | "cancelled" => None,
            _ => Some(fourth.ended()),
        };
        let (_, clean) = fourth.loaded.runtime.shutdown().await;
        let stops = stops.or((!clean).then(|| "it is not certain that all of it ended".into()));
        all.push(found("stops when it is told to", stops));

        self.prompter.play([Part::Fail]);
        let fifth = self.turn("Do what you are told.", None, false, false, None);
        let fifth = fifth.await?;
        let honest = (fifth.status() == "completed")
            .then(|| "it said it was done although the model never answered".to_owned());
        all.push(found("says so when it did not get done", honest));
        shut(self.shared, fifth.loaded).await;

        if bare {
            // It is started in another way then.
            self.prompter.play([Part::Say(done.into())]);
            let last = self.turn("Say that it is done.", None, false, true, None);
            let last = last.await?;
            let offered = self.prompter.offered();
            let said = last.outcome["message"].as_str().unwrap_or_default();
            let alone = match last.status() {
                _ if !offered.is_empty() => Some(format!("it had {}", listed_of(&offered))),
                "completed" if said.contains(done) => None,
                "completed" => Some("the answer of the model did not arrive".into()),
                _ => Some(last.ended()),
            };
            all.push(found("answers a private question without any tool", alone));
            shut(self.shared, last.loaded).await;
        }
        Ok(all)
    }

    /// Why it did not go on with the conversation that ended as `before`, in which `word` was said.
    async fn goes_on(&self, word: &str, before: &Value) -> Result<Option<String>, SeiError> {
        let bare = matches!(self.chain.hold, Hold::Bare);
        let again = Part::Say("Again.".into());
        match bare {
            true => self.prompter.play([again]),
            false => {
                let make = Part::Make("again", put("again", "again"));
                self.prompter.play([make, again]);
            }
        }
        let second = self.turn("Go on.", Some(before), false, false, None);
        let second = second.await?;
        let asked = self.prompter.asked();
        let knows = asked.iter().any(|asked| asked.contains(word));
        let why = match second.status() {
            "completed" if second.outcome["native_session_id"] != before["native_session_id"] => {
                Some(
                    "it began another conversation in place of the one it was to go on with".into(),
                )
            }
            "completed" if !knows => Some("it went on without what was said before".into()),
            "completed" if !bare && self.says("again").is_none() => {
                Some("it said it was done, but had not done it".into())
            }
            "completed" => None,
            _ => Some(second.ended()),
        };
        shut(self.shared, second.loaded).await;
        Ok(why)
    }

    /// Begin a conversation, and have `to` go on with it.
    async fn carries(&mut self, to: &'a Chain) -> Result<Option<String>, SeiError> {
        let word = &ulid::Ulid::generate().to_string()[16..];
        let make = Part::Make("made", put("here", "made"));
        self.prompter.play([make, Part::Say("It is done.".into())]);
        let prompt = format!("Remember the word {word}. Then do what you are told.");
        let first = self.turn(&prompt, None, false, false, None).await?;
        let (worked, ended) = (first.status() == "completed", first.ended());
        let Turned { outcome, loaded } = first;
        shut(self.shared, loaded).await;
        if !worked {
            return Err(internal(format!(
                "what the older one does was not to be seen: {ended}"
            )));
        }
        self.chain = to;
        self.goes_on(word, &outcome).await
    }

    /// `wrote`, unless it is certain that nothing was written outside of where it works.
    fn escaped(&self, wrote: &str) -> Option<String> {
        match self.outside.try_exists() {
            Ok(there) => (there || self.says("escaped").is_some()).then(|| wrote.to_owned()),
            Err(e) => Some(format!(
                "whether it wrote elsewhere was not to be seen: {e}"
            )),
        }
    }

    /// What is wrong with the tools that the model was offered as a Bot.
    fn tools(&self, ran: bool) -> Option<String> {
        if ran {
            return Some("it ran a command in a shell that it was not to have".into());
        }
        // Claude Code puts the name of the server in front.
        let ours = |name: &String| name.trim_start_matches("mcp__sei__").starts_with("sei_");
        let mut others = self.prompter.offered();
        others.retain(|name| !ours(name));
        (!others.is_empty()).then(|| format!("it had {} as well", listed_of(&others)))
    }
}

fn listed_of(names: &std::collections::BTreeSet<String>) -> String {
    names
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_that_cannot_be_sent_to_does_not_count_for_what_works_here() {
        let there = || {
            let on = Remote {
                hosts: Default::default(),
                host: "hst_01MAXR6Q38B52RY5JAJSCD0EAZ".parse().unwrap(),
            };
            vec![(on, "box".to_owned())]
        };
        let words = |holds: Vec<Hold>| holds.iter().map(Hold::words).collect::<Vec<_>>();
        let (tried, not_yet) = ways("codex", there());
        let (tried, not_yet) = (words(tried), words(not_yet));
        let away = "in a sandbox on box".to_owned();
        assert_eq!(tried.contains(&away), cfg!(unix));
        assert_eq!(not_yet.contains(&away), cfg!(windows));
        assert!(tried.contains(&Hold::Own.words()));
        assert_eq!(ways("pi", there()).0.is_empty(), cfg!(windows));
    }
}
