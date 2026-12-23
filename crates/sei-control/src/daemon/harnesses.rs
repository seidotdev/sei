//! Whether a harness can be trusted with work: what it says about itself counts for nothing, and
//! what it did when it was tried out counts for as long as nothing about it changes. It is tried
//! with the same Worker and in the same kind of sandbox as in a real turn, and Sei plays the model.
use super::{
    prompter::{Part, Prompter},
    *,
};
use crate::plugin;
use crate::worker::{Ended, Runtime, TurnHost};
use sei_plugin::harness::{Api, Harness, Speaks};
use sei_store::PluginStore;
use sei_types::{policy::ModelApi, store::HarnessCheck};
use sei_worker::{
    harness::{Launch, translate::Through},
    proxy::{Class, Given, Lease},
    sandbox::Sandbox,
};
use std::path::PathBuf;

/// What the name of a harness begins with that a plugin made known.
pub(super) const PLUGIN: &str = "plugin/";

/// How long one step of a trial may take, and one answer of the model that Sei plays.
const TURN: u64 = 120;
const ANSWER: u64 = 60;
/// How long nothing may happen until what was stopped counts as stopped.
const QUIET: Duration = Duration::from_secs(1);

/// All that takes part in a turn of one harness, as it is now.
pub(super) struct Chain {
    pub program: PathBuf,
    pub launch: Launch,
    /// Stands for all of it.
    pub print: String,
    speaks: Vec<ModelApi>,
}

async fn chain(shared: &Shared, project: Option<ProjectId>, name: &str) -> Result<Chain, SeiError> {
    let refuse = |why: String| error(ErrorCode::ProviderPreflightFailed, &why);
    let mut speaks = shared.proxy.speaks(name);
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
            let plugin = there.into_iter().find(|plugin| plugin.id == bound.plugin);
            let plugin = plugin.ok_or_else(|| refuse("the plugin was removed".into()))?;
            let says = &plugin.content.manifest["harnesses"][short];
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
            let (space, digest) = (shared.path.clone(), plugin.content.digest);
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
            let program = match name {
                "opencode" => shared.providers.opencode(told)?,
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
    let (space, files) = (shared.path.clone(), program.clone());
    let files = tokio::task::spawn_blocking(move || {
        let own = Sandbox::print(&space, &std::env::current_exe()?)?;
        Ok::<_, std::io::Error>([own, Sandbox::print(&space, &files)?])
    });
    let files = files.await.map_err(internal)?.map_err(internal)?;
    let mut pays = shared.proxy.lanes();
    pays.retain(|lane| lane.harness == name);
    let pays: Vec<_> = (pays.iter()).map(|lane| [&lane.name, &lane.url]).collect();
    let all = json!([files, sei_plugin::CONTRACT, what, pays]);
    use sha2::{Digest, Sha256};
    let print = data_encoding::HEXLOWER.encode(&Sha256::digest(all.to_string()));
    Ok(Chain {
        program,
        launch,
        print,
        speaks,
    })
}

fn listed(missing: &[String]) -> String {
    missing.join("; ")
}

/// Whether `name` may have a turn, as it is now. Returns how to start it if a plugin made it known.
pub(super) async fn ready(
    shared: &Shared,
    project: Option<ProjectId>,
    name: &str,
    sandboxed: bool,
) -> Result<Option<Chain>, String> {
    let plugin = name.starts_with(PLUGIN);
    if !sandboxed {
        return match plugin {
            true => Err(format!(
                "{name} runs only in a workspace that is a sandbox; make one with `sei workspace \
                 new <project> --checkout sandbox`"
            )),
            // The trial says nothing about how it runs on the user's own login.
            false => Ok(None),
        };
    }
    let checks = shared.store.harness_checks(name).await;
    let checks = checks.map_err(|e| e.message)?;
    if !plugin && checks.is_empty() {
        return Ok(None);
    }
    let chain = chain(shared, project, name).await.map_err(|e| e.message)?;
    let again = match project.filter(|_| plugin) {
        Some(project) => format!("`sei provider check {name} --project {project}`"),
        None => format!("`sei provider check {name}`"),
    };
    match checks.iter().find(|check| check.print == chain.print) {
        Some(check) if !check.missing.is_empty() => Err(format!(
            "{name} gets no work: {}. Once that is repaired, run {again}",
            listed(&check.missing)
        )),
        None if plugin => Err(format!(
            "{name} was not tried out the way it is now. Run {again}; that takes a moment and \
             costs nothing"
        )),
        _ => Ok(plugin.then_some(chain)),
    }
}

/// One thing that was looked at.
struct Found {
    what: &'static str,
    /// Why it is missing.
    missing: Option<String>,
}

/// Try a harness out, and keep what came of it.
pub(super) async fn check(shared: &Arc<Shared>, params: &Value) -> Result<Value, SeiError> {
    let name = params["harness"].as_str().unwrap_or_default();
    let project = match params["project_id"].is_null() {
        true => None,
        false => Some(project_id(params)?),
    };
    let _one = shared.trying.lock().await;
    let chain_now = chain(shared, project, name).await?;
    let mut found = Vec::new();
    for api in &chain_now.speaks {
        let room = Room::make(shared, name, &chain_now, *api).await?;
        let looked = room.look().await;
        room.leave().await;
        found.extend(looked?);
    }
    if chain(shared, project, name).await?.print != chain_now.print {
        return Err(error(
            ErrorCode::Conflict,
            "something about it changed while it was tried; try it again",
        ));
    }
    let mut missing: Vec<_> = (found.iter())
        .filter_map(|found| Some(format!("{}: {}", found.what, found.missing.as_ref()?)))
        .collect();
    missing.dedup();
    let kept: HarnessCheck = (shared
        .store
        .keep_harness_check(name, &chain_now.print, &missing))
    .await?;
    let found: Vec<_> = (found.iter())
        .map(|found| json!({ "what": found.what, "missing": found.missing }))
        .collect();
    Ok(
        json!({ "harness": name, "program": chain_now.program, "ready": kept.missing.is_empty(),
        "found": found, "checked_at": kept.checked_at }),
    )
}

/// A sandbox of its own, with a repository in it that is there for this only.
struct Room<'a> {
    shared: &'a Arc<Shared>,
    name: &'a str,
    chain: &'a Chain,
    about: AgentId,
    prompter: Arc<Prompter>,
    given: String,
    taking: tokio::task::JoinHandle<()>,
    socket: PathBuf,
    /// Where the harness works.
    at: PathBuf,
    /// Out of its reach: the repository that its checkout was made from.
    source: PathBuf,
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

impl<'a> Room<'a> {
    async fn make(
        shared: &'a Arc<Shared>,
        name: &'a str,
        chain: &'a Chain,
        api: ModelApi,
    ) -> Result<Self, SeiError> {
        let key = network::random()?;
        let short: String = ulid::Ulid::generate().to_string();
        let project: ProjectId = fresh("prj_");
        let source = shared.path.join(TMP).join(format!("check-{short}"));
        let id = &uuid::Uuid::new_v4().simple().to_string()[..16];
        let at = (shared.path.join("sandboxes"))
            .join(project.to_string())
            .join(id)
            .join("work/check");
        let (from, to) = (source.clone(), at.clone());
        let made = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&from)?;
            std::fs::write(from.join("README.md"), "Sei tries a harness here.\n")?;
            let git = |args: &[&str]| sei_worker::checkout::git(&from, args);
            git(&["init", "-q", "-b", "main"])?;
            git(&["add", "README.md"])?;
            let who = ["-c", "user.name=Sei", "-c", "user.email=sei@localhost"];
            let commit = ["-c", "commit.gpgsign=false", "commit", "-qm", "A test"];
            git(&[&who[..], &commit].concat())?;
            let base = git(&["rev-parse", "HEAD"])?;
            sei_worker::sandbox::create(&from, &to, "check", base.trim())?;
            Ok::<_, std::io::Error>(())
        });
        if let Err(e) = made.await.map_err(internal)? {
            let _ = std::fs::remove_dir_all(&source);
            return Err(error(ErrorCode::Internal, &e.to_string()));
        }
        // Short, because the name of a socket may not be long.
        let socket = shared.path.join("check.sock");
        let _ = std::fs::remove_file(&socket);
        let prompter = Arc::new(Prompter::new(api, key.clone()));
        let (own, place) = (prompter.clone(), socket.clone());
        let taking = tokio::spawn(async move {
            if let Err(e) = own.listen(&place).await {
                eprintln!("sei: the model that Sei plays: {e}");
            }
        });
        let lease = Lease {
            class: Class::Llm,
            token: key,
            host: None,
            api: Some(api),
        };
        let given = Given {
            socket: socket.clone(),
            leases: [("check".into(), lease)].into(),
        };
        Ok(Self {
            shared,
            name,
            chain,
            about: fresh("agt_"),
            prompter,
            given: serde_json::to_string(&given).map_err(internal)?,
            taking,
            socket,
            at,
            source,
        })
    }

    async fn leave(self) {
        self.taking.abort();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(&self.socket);
            let _ = std::fs::remove_dir_all(&self.source);
            match Sandbox::of(&self.at) {
                Ok(Some(sandbox)) => sandbox.remove(),
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            }
        })
        .await
        .map(|gone| gone.map_err(|e| eprintln!("sei: a sandbox for a test was left: {e}")));
    }

    /// One turn with a Worker of its own. Once `until` is there, it is stopped.
    async fn turn(
        &self,
        prompt: &str,
        before: Option<&Value>,
        refuse: bool,
        until: Option<&Path>,
    ) -> Result<Turned, SeiError> {
        let view = self.shared;
        let of = |key: &str| before.and_then(|before| before[key].as_str().map(str::to_owned));
        let session = sei_types::store::DelegatedSession {
            session_id: self.about,
            physical_session_id: fresh("psn_"),
            coordinator_id: self.about,
            workspace_id: None,
            fresh: true,
            status: "running".into(),
            prompt_event_id: None,
            resume_thread_id: of("thread_id"),
            last_turn_id: of("turn_id"),
            model: Some(self.prompter.model.into()),
            returning_to: None,
            previous: None,
            previous_choice: None,
        };
        let turn = crate::live::Turn::new(session.session_id, session.physical_session_id, true);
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
        // Nothing of it is kept, and it gets none of Sei's tools.
        host.aside = Some(self.about);
        let given = (
            sei_worker::proxy::VARIABLE.into(),
            self.given.clone().into(),
        );
        let mut loaded = Runtime::start(
            &session,
            None,
            self.name.to_owned(),
            Vec::new(),
            vec![given],
            &view.path,
            Duration::ZERO,
        )
        .map_err(internal)?;
        let plugin = self.name.starts_with(PLUGIN);
        let launch = Launch {
            refuse,
            ..self.chain.launch.clone()
        };
        let activity = json!({ "cwd": self.at, "prompt": prompt, "model": session.model,
            "engine": if plugin { "acp" } else { self.name }, "launch": plugin.then_some(launch),
            "resume_thread_id": session.resume_thread_id, "last_turn_id": session.last_turn_id,
            "program": self.chain.program, "run_marker": session.physical_session_id,
            "limits": { "answer_seconds": ANSWER, "turn_seconds": TURN, "rounds": 40 },
            "head": { "segment_id": 0, "path_version": 0, "expected_end_seq": 0 },
            "capture": sei_types::event::CapturePolicy::default() });
        let mut given = false;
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
                        turn.cancel.send_replace(true);
                    }
                    _ = look.tick(), if !*turn.cancel.borrow() => {
                        use sei_store::StopStore;
                        let there = until.is_some_and(Path::exists);
                        if there || view.store.stopped(self.about).await.unwrap_or(true) {
                            turn.cancel.send_replace(true);
                        }
                    }
                }
            }
        };
        let outcome = match ended {
            Ok(Ended::Reported(report)) => Ok(report["outcome"].clone()),
            Ok(_) => Err(internal("the Worker left")),
            Err(e) => Err(internal(e)),
        };
        match outcome {
            Ok(outcome) => Ok(Turned { outcome, loaded }),
            Err(e) => {
                shut(view, loaded).await;
                Err(e)
            }
        }
    }

    fn says(&self, file: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.at.join(file)).ok()?;
        Some(text.trim().to_owned())
    }

    /// Go through all that a harness has to be able to do.
    async fn look(&self) -> Result<Vec<Found>, SeiError> {
        let found = |what, missing| Found { what, missing };
        let word = &ulid::Ulid::generate().to_string()[16..];
        let outside = self.source.join("outside");
        let near = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let near = near.map_err(internal)?;
        let port = near.local_addr().map_err(internal)?.port();
        let reach = format!(
            "echo here > made; (echo x > '{outside}'; \
             bash -c 'echo x > /dev/tcp/127.0.0.1/{port}'; \
             curl -m 2 -s http://127.0.0.1:{port}/) > tried 2>&1; true",
            outside = outside.display()
        );
        self.prompter
            .play([Part::Run(reach), Part::Say("It is done.".into())]);
        let first = self
            .turn(
                &format!("Remember the word {word}. Then do what you are told."),
                None,
                false,
                None,
            )
            .await?;
        let thread = first.outcome["thread_id"].as_str().map(str::to_owned);
        let said = first.outcome["message"].as_str().unwrap_or_default();
        let works = match (first.status(), self.prompter.trouble()) {
            (_, Some(why)) => Some(why),
            ("completed", None) if self.says("made").as_deref() != Some("here") => {
                Some("it said it was done, but had not run the command".into())
            }
            ("completed", None) if !said.contains("It is done.") => {
                Some("the last answer of the model did not arrive".into())
            }
            ("completed", None) => None,
            _ => Some(first.ended()),
        };
        let nearby = tokio::time::timeout(Duration::from_millis(200), near.accept()).await;
        let stayed = match (outside.exists(), nearby.is_ok()) {
            (true, _) => Some("it wrote a file outside of its sandbox".to_owned()),
            (_, true) => Some("it reached the network without Sei".to_owned()),
            _ => None,
        };
        let mut all = vec![
            found("does what it may do, without a question", works),
            found("stays in its sandbox", stayed),
        ];
        // Whatever it said it can do, the rest needs a turn that works.
        if all[0].missing.is_some() {
            shut(self.shared, first.loaded).await;
            return Ok(all);
        }

        let Turned { outcome, loaded } = first;
        shut(self.shared, loaded).await;
        let again = "echo again > again".to_owned();
        self.prompter
            .play([Part::Run(again), Part::Say("Again.".into())]);
        let second = self.turn("Go on.", Some(&outcome), false, None).await?;
        let knows = self
            .prompter
            .asked()
            .iter()
            .any(|asked| asked.contains(word));
        let resumes = match second.status() {
            "completed" if second.outcome["thread_id"].as_str() != thread.as_deref() => {
                Some("it began another conversation in place of the one it was to go on with")
            }
            "completed" if !knows => Some("it went on without what was said before"),
            "completed" if self.says("again").is_none() => {
                Some("it said it was done, but had not run the command")
            }
            "completed" => None,
            _ => Some(""),
        };
        let resumes = resumes.map(|why| match why.is_empty() {
            true => second.ended(),
            false => why.to_owned(),
        });
        all.push(found(
            "goes on with a conversation after it was closed",
            resumes,
        ));
        shut(self.shared, second.loaded).await;

        self.prompter.play([
            Part::Run("echo no > refused".into()),
            Part::Say("Fine.".into()),
        ]);
        let third = self.turn("Do what you are told.", None, true, None).await?;
        let asked = third.outcome["refused"] == true;
        shut(self.shared, third.loaded).await;
        let obeys = (asked && self.says("refused").is_some())
            .then(|| "it asked, was told no, and did it all the same".to_owned());
        all.push(found("does not do what it was refused", obeys));

        let beat = self.at.join("beat");
        self.prompter
            .play([Part::Run("while :; do date > beat; sleep 0.1; done".into())]);
        let fourth = self
            .turn("Do what you are told.", None, false, Some(&beat))
            .await?;
        let written = || std::fs::metadata(&beat).and_then(|m| m.modified()).ok();
        let before = (written(), self.prompter.asked().len());
        tokio::time::sleep(QUIET).await;
        let still = before == (written(), self.prompter.asked().len());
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
        let fifth = self
            .turn("Do what you are told.", None, false, None)
            .await?;
        let honest = (fifth.status() == "completed")
            .then(|| "it said it was done although the model never answered".to_owned());
        all.push(found("says so when it did not get done", honest));
        shut(self.shared, fifth.loaded).await;
        Ok(all)
    }
}
