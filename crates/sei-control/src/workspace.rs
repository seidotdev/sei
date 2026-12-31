//! Workspaces: create a checkout, run approved repository hooks, settle and archive.
use crate::trust;
use sei_store::{ProjectStore, WorkspaceStore, sqlite::StorePool};
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{ProjectId, WorkspaceId},
    schema::CheckoutKind,
    store::{RegisteredProject, Repository, StoreCaller, WorkspaceCreate, WorkspaceView},
};
use sei_worker::{
    checkout::{self, Created, Member},
    hooks::{HookRun, RepoConfig, Running},
    loss::{self, Loss},
    sandbox::{self, Sandbox},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) const HOOK_TIMEOUT: Duration = Duration::from_secs(600);

fn error(code: ErrorCode, message: impl Into<String>) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

fn io_error(e: io::Error) -> SeiError {
    match e.kind() {
        io::ErrorKind::PermissionDenied => error(ErrorCode::ScopeForbidden, e.to_string()),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
            error(ErrorCode::InvalidParams, e.to_string())
        }
        _ => error(ErrorCode::Internal, e.to_string()),
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, SeiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| error(ErrorCode::Internal, e.to_string()))?
        .map_err(io_error)
}

/// How many checkouts are made at once. More at a time take as long in all, and each one longer:
/// 16 of 10,000 files each took 16 s one by one, 6 s with 4 at a time and 6 s with 16.
static MAKING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Make a checkout once there is room. It keeps its place to the end, also if nobody waits for it.
async fn making<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, SeiError> {
    let place = MAKING.acquire().await.expect("it is never closed");
    blocking(move || {
        let _place = place;
        f()
    })
    .await
}

/// What the repository's configuration allows in a checkout.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HookState {
    /// The repository declares no hooks, services, MCP servers or skills.
    None,
    /// Declared but not approved for this exact content.
    NeedsApproval { config_sha256: String },
    Ran {
        hooks: Vec<HookRun>,
        services: Vec<String>,
        /// Loopback preview addresses of the services that started, for the Deck to open.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        previews: Vec<Value>,
    },
}

#[derive(Debug, Serialize)]
pub struct Opened {
    pub workspace: WorkspaceView,
    pub checkouts: Vec<Created>,
    /// What happened to each approved `sharedPaths` and `copyInclude` entry.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<checkout::Linked>,
    pub hooks: HookState,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disk {
    Deleted,
    /// Kept: a user's own directory, another live workspace uses it, or nothing owns it.
    Kept {
        why: &'static str,
    },
    /// Kept and listed for a person to handle: Sei could not prove it made this directory.
    Quarantined {
        why: String,
    },
}

#[derive(Debug, Serialize)]
pub struct Archived {
    pub workspace: WorkspaceView,
    pub disk: Disk,
    /// What the directory holds that is not saved elsewhere, when it was kept.
    pub losses: Vec<Loss>,
}

/// How the directories of trials begin, beside those of workspaces.
const TRIAL: &str = "check-";
/// The same for one in a sandbox, whose name has to be 16 hexadecimal digits.
const TRIAL_SANDBOX: &str = "00000000";

/// See [`Workspaces::trial`].
pub struct Trial {
    project: RegisteredProject,
    branch: String,
    pub root: PathBuf,
}

/// A repository that a workspace gets a copy of.
#[derive(Clone)]
pub struct Source {
    name: String,
    repo: PathBuf,
    template: PathBuf,
    /// It is the project's own folder.
    own: bool,
}

pub struct Workspaces {
    home: PathBuf,
    store: StorePool,
    pub running: Running,
    pub terminals: crate::terminal::Terminals,
    /// Serializes appends to the audit and quarantine files.
    files: tokio::sync::Mutex<()>,
}

fn key_hash(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))[..16].to_owned()
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        "work".into()
    } else {
        out.chars().take(40).collect()
    }
}

fn repo_name(root: &str) -> String {
    Path::new(root)
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned())
}

fn previews_of(services: &[sei_worker::hooks::Service], running: &[String]) -> Vec<Value> {
    let running = services.iter().filter(|s| running.contains(&s.name));
    running
        .filter_map(|s| {
            let (url, port) = s.preview()?;
            Some(json!({ "service": s.name, "url": url, "port": port,
                "auto_open": s.auto_open_preview }))
        })
        .collect()
}

impl Workspaces {
    pub fn new(home: PathBuf, store: StorePool) -> Self {
        Self {
            terminals: crate::terminal::Terminals::new(home.clone(), store.clone()),
            home,
            store,
            running: Running::default(),
            files: tokio::sync::Mutex::new(()),
        }
    }

    fn managed_root(&self) -> PathBuf {
        self.home.join("worktrees")
    }

    fn sandboxes(&self) -> PathBuf {
        self.home.join("sandboxes")
    }

    /// What a sandbox workspace can reach, and whether this machine keeps it in right now.
    pub async fn sandbox(&self, id: WorkspaceId) -> Result<Value, SeiError> {
        let root = PathBuf::from(self.store.workspace(id).await?.root_path);
        blocking(move || {
            let sandbox = Sandbox::of(&root)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "this workspace is not a sandbox; `sei workspace new <project> --checkout \
                     sandbox` makes one",
                )
            })?;
            sandbox.check()?;
            Ok(sandbox.describe())
        })
        .await
    }

    /// The project as its checkout at `root` sees it: approval is per project and content.
    async fn config_at(
        &self,
        project: &RegisteredProject,
        root: &str,
    ) -> Result<(trust::Review, Option<trust::Approved>), SeiError> {
        let (home, mut at) = (self.home.clone(), project.clone());
        at.root_path = root.to_owned();
        blocking(move || {
            Ok((
                trust::review(Path::new(&at.root_path))?,
                trust::approved(&home, &at)?,
            ))
        })
        .await
    }

    /// The approved `sei.json`, or why hooks may not run.
    async fn hooks_for(
        &self,
        project: &RegisteredProject,
        root: &str,
    ) -> Result<Result<RepoConfig, HookState>, SeiError> {
        let (review, approved) = self.config_at(project, root).await?;
        if review.sources.is_empty() {
            return Ok(Err(HookState::None));
        }
        let Some(approved) = approved else {
            return Ok(Err(HookState::NeedsApproval {
                config_sha256: review.config_sha256,
            }));
        };
        let mut config = match approved.file("sei.json") {
            Some(bytes) => RepoConfig::parse(bytes).map_err(io_error)?,
            None => RepoConfig::default(),
        };
        // Only the approved bytes of each include list, never the file on disk now.
        for list in &config.worktree.copy_include {
            for path in trust::include_paths(approved.file(list).unwrap_or_default()) {
                if !config.include.contains(&path) {
                    config.include.push(path);
                }
            }
        }
        Ok(Ok(config))
    }

    /// The approved commands that prepare a checkout, for one that another machine makes.
    pub async fn setup_of(
        &self,
        id: WorkspaceId,
    ) -> Result<Vec<sei_worker::hooks::Hook>, SeiError> {
        let workspace = self.store.workspace(id).await?;
        let project = self.store.project(workspace.project_id).await?;
        let config = self.hooks_for(&project, &workspace.root_path).await?;
        Ok(config.map_or(Vec::new(), |config| config.hooks.setup))
    }

    /// A project's own folder.
    pub fn own(&self, project: &RegisteredProject) -> Source {
        let id = project.project_id.to_string();
        Source {
            name: repo_name(&project.root_path),
            repo: PathBuf::from(&project.root_path),
            template: self.home.join("templates").join(id),
            own: true,
        }
    }

    /// One of the repositories of `project`.
    pub fn source(&self, project: &RegisteredProject, repository: &Repository) -> Source {
        match repository.path == project.root_path {
            true => self.own(project),
            false => Source {
                name: repository.name.clone(),
                repo: PathBuf::from(&repository.path),
                template: (self.home.join("templates")).join(key_hash(&repository.path)),
                own: false,
            },
        }
    }

    /// Put a copy of one more repository beside those of a workspace. One that is there already,
    /// from an attempt that did not get further, is taken as it is.
    pub async fn beside(&self, view: &WorkspaceView, source: Source) -> Result<Member, SeiError> {
        let root = PathBuf::from(&view.root_path);
        let dir = match view.kind {
            CheckoutKind::TaskFolder => root,
            _ => root.parent().unwrap_or(&root).to_owned(),
        };
        let member = Member {
            worktree_path: (dir.join(&source.name).join(&source.name))
                .to_string_lossy()
                .into_owned(),
            repo_path: source.repo.to_string_lossy().into_owned(),
            branch: view.branch.clone().unwrap_or_default(),
            name: source.name,
        };
        let (made, template) = (member.clone(), source.template);
        making(move || {
            let (repo, at) = (Path::new(&made.repo_path), Path::new(&made.worktree_path));
            checkout::create_worktree(repo, &template, at, &made.branch, "HEAD")
        })
        .await?;
        Ok(member)
    }

    #[allow(clippy::too_many_arguments)] // one argument per `workspace.create` field
    pub async fn create(
        &self,
        caller: &StoreCaller,
        project_id: ProjectId,
        title: Option<String>,
        kind: CheckoutKind,
        sandbox: bool,
        base: Option<String>,
        sources: Vec<Source>,
        key: String,
    ) -> Result<Opened, SeiError> {
        let project = self.store.project(project_id).await?;
        let hash = key_hash(&key);
        let title = title.unwrap_or_else(|| repo_name(&project.root_path));
        let branch = format!("sei/{}-{}", slug(&title), &hash[..8]);
        let base = base.unwrap_or_else(|| "HEAD".into());
        let dir = self.managed_root().join(project_id.to_string()).join(&hash);
        let only = match (kind, &sources[..]) {
            (CheckoutKind::Worktree, [one]) => one.clone(),
            _ => self.own(&project),
        };
        let (root, branch_field, base_field, managed, repos) = match kind {
            CheckoutKind::LocalCheckout | CheckoutKind::Directory => {
                (project.root_path.clone(), None, None, false, None)
            }
            CheckoutKind::Worktree => {
                let name = &only.name;
                let wt = match sandbox {
                    true => (self.sandboxes().join(project_id.to_string()))
                        .join(&hash)
                        .join("work")
                        .join(name),
                    false => dir.join(name),
                };
                let root = wt.to_string_lossy().into_owned();
                let member = (!only.own).then(|| Member {
                    name: only.name.clone(),
                    repo_path: only.repo.to_string_lossy().into_owned(),
                    worktree_path: root.clone(),
                    branch: branch.clone(),
                });
                (
                    root,
                    Some(branch.clone()),
                    Some(base.clone()),
                    true,
                    member.map(|member| json!([member])),
                )
            }
            CheckoutKind::TaskFolder => {
                if sources.is_empty() {
                    return Err(error(
                        ErrorCode::InvalidParams,
                        "a task folder needs at least one repository",
                    ));
                }
                let planned: Vec<Member> = sources
                    .iter()
                    .map(|Source { name, repo, .. }| Member {
                        name: name.clone(),
                        repo_path: repo.to_string_lossy().into_owned(),
                        worktree_path: dir.join(name).join(name).to_string_lossy().into_owned(),
                        branch: branch.clone(),
                    })
                    .collect();
                let repos = serde_json::to_value(planned)
                    .map_err(|e| error(ErrorCode::Internal, e.to_string()))?;
                (
                    dir.to_string_lossy().into_owned(),
                    Some(branch.clone()),
                    Some(base.clone()),
                    true,
                    Some(repos),
                )
            }
        };
        let request = WorkspaceCreate {
            idempotency_key: key,
            project_id,
            title,
            kind,
            root_path: root.clone(),
            branch: branch_field,
            base_ref: base_field,
            managed,
            repos,
        };
        if let Some(workspace) = self.store.workspace_replay(caller, &request).await? {
            return Ok(Opened {
                workspace,
                checkouts: Vec::new(),
                paths: Vec::new(),
                hooks: HookState::None,
            });
        }
        // Disk first; a crash before the record is written leaves a worktree the retry adopts.
        let from = only.repo.clone();
        let (repo, wt, b, bs) = (
            only.repo.clone(),
            PathBuf::from(&root),
            branch.clone(),
            base.clone(),
        );
        let checkouts = match kind {
            CheckoutKind::Worktree if sandbox => {
                let made = making(move || match only.own {
                    true => sandbox::create(&repo, &wt, &b, &bs),
                    false => sandbox::create_apart(&repo, &wt, &b, &bs),
                });
                vec![made.await?]
            }
            CheckoutKind::Worktree => {
                let made =
                    making(move || checkout::create_worktree(&repo, &only.template, &wt, &b, &bs));
                vec![made.await?]
            }
            CheckoutKind::TaskFolder => {
                let sources: Vec<_> = (sources.into_iter())
                    .map(|one| (one.name, one.repo, one.template))
                    .collect();
                let made =
                    making(move || checkout::create_task_folder(&wt, &sources, &b, &bs)).await?;
                made.into_iter().map(|(_, created)| created).collect()
            }
            _ => Vec::new(),
        };
        let workspace = match self.store.create_workspace(caller, &request).await {
            Ok(workspace) => workspace,
            Err(e) => {
                if managed && !checkouts.contains(&Created::Adopted) {
                    self.remove_disk(
                        &project,
                        &request.root_path,
                        &branch,
                        request.repos.as_ref(),
                    )
                    .await;
                }
                return Err(e);
            }
        };
        let (paths, hooks) = (self)
            .furnish(
                (&project, from),
                &workspace.root_path,
                &workspace.workspace_id.to_string(),
                (kind == CheckoutKind::Worktree, !sandbox),
            )
            .await?;
        Ok(Opened {
            workspace,
            checkouts,
            paths,
            hooks,
        })
    }

    /// Prepare a checkout that was just made of `source` as the approved `sei.json` says.
    async fn furnish(
        &self,
        (project, source): (&RegisteredProject, PathBuf),
        root: &str,
        id: &str,
        (worktree, services): (bool, bool),
    ) -> Result<(Vec<checkout::Linked>, HookState), SeiError> {
        let mut paths = Vec::new();
        let hooks = match self.hooks_for(project, root).await? {
            Err(state) => state,
            Ok(config) => {
                let cwd = PathBuf::from(root);
                // Before setup, which may need the shared or copied files.
                if worktree {
                    let wt = cwd.clone();
                    let (shared, include) =
                        (config.worktree.shared_paths.clone(), config.include.clone());
                    paths = blocking(move || checkout::link_paths(&source, &wt, &shared, &include))
                        .await?;
                }
                let hooks = self
                    .running
                    .run_hooks(id, &config.hooks.setup, &cwd, HOOK_TIMEOUT)
                    .await
                    .map_err(io_error)?;
                let mut started = Vec::new();
                let mut previews = Vec::new();
                // Nothing outside a sandbox could reach a service in it.
                if services
                    && hooks
                        .iter()
                        .all(|h| h.code.is_none_or(|c| c == 0) && !h.timed_out)
                {
                    self.running
                        .start_services(id, &config.services, &cwd)
                        .await
                        .map_err(io_error)?;
                    started = config.services.iter().map(|s| s.name.clone()).collect();
                    previews = previews_of(&config.services, &started);
                }
                HookState::Ran {
                    hooks,
                    services: started,
                    previews,
                }
            }
        };
        Ok((paths, hooks))
    }

    /// The previews of the approved services that run in a workspace.
    pub async fn previews(&self, id: WorkspaceId) -> Result<Vec<Value>, SeiError> {
        let workspace = self.store.workspace(id).await?;
        let running = self.running.names(&id.to_string()).await;
        if running.is_empty() {
            return Ok(Vec::new());
        }
        let project = self.store.project(workspace.project_id).await?;
        let config = self.hooks_for(&project, &workspace.root_path).await?;
        Ok(config.map_or(Vec::new(), |config| previews_of(&config.services, &running)))
    }

    /// A checkout of the repository at `repo` with nothing but `commit` in it, to try something
    /// out. No Session ever works there, and it is gone after [`Self::end_trial`].
    pub async fn trial(
        &self,
        project_id: ProjectId,
        repo: String,
        sandbox: bool,
        commit: String,
    ) -> Result<Trial, SeiError> {
        let mut project = self.store.project(project_id).await?;
        let from = self.source(
            &project,
            &Repository {
                name: repo_name(&repo),
                path: repo.clone(),
            },
        );
        project.root_path = repo;
        let of = ulid::Ulid::generate();
        let key = match sandbox {
            true => format!("{TRIAL_SANDBOX}{:08x}", of.random() as u32),
            false => format!("{TRIAL}{of}"),
        };
        let name = &from.name;
        let all = match sandbox {
            true => self.sandboxes(),
            false => self.managed_root(),
        };
        let dir = all.join(project_id.to_string()).join(&key);
        let root = match sandbox {
            true => dir.join("work").join(name),
            false => dir.join(name),
        };
        let trial = Trial {
            branch: format!("sei/{key}"),
            root,
            project,
        };
        let source = from.repo.clone();
        let (at, branch) = (trial.root.clone(), trial.branch.clone());
        let made = making(move || match (sandbox, from.own) {
            // It may be what one of several made that do not know of each other.
            (true, own) => sandbox::create_alone(&from.repo, &at, (&branch, &commit), !own),
            _ => checkout::create_worktree(&from.repo, &from.template, &at, &branch, &commit),
        });
        let ready = match made.await {
            Ok(_) => {
                let root = trial.root.to_string_lossy();
                let ready = self.furnish((&trial.project, source), &root, &key, (true, false));
                ready.await.and_then(|(_, hooks)| match hooks {
                    HookState::Ran { hooks, .. }
                        if hooks
                            .iter()
                            .any(|h| h.timed_out || h.code.is_some_and(|code| code != 0)) =>
                    {
                        Err(error(
                            ErrorCode::Conflict,
                            "the setup in `sei.json` failed there",
                        ))
                    }
                    _ => Ok(()),
                })
            }
            Err(e) => Err(e),
        };
        match ready {
            Ok(()) => Ok(trial),
            Err(e) => {
                self.end_trial(&trial).await;
                Err(e)
            }
        }
    }

    pub async fn end_trial(&self, trial: &Trial) {
        let root = trial.root.to_string_lossy();
        self.remove_disk(&trial.project, &root, &trial.branch, None)
            .await;
    }

    /// Remove the trials of a daemon that did not get to it.
    pub async fn end_trials(&self) -> Result<(), SeiError> {
        for (all, below, how) in [
            (self.managed_root(), "", TRIAL),
            (self.sandboxes(), "work", TRIAL_SANDBOX),
        ] {
            let left = blocking(move || {
                let list = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten();
                let mut left = Vec::new();
                for project in list(&all) {
                    let trials = list(&project.path())
                        .filter(|dir| dir.file_name().to_string_lossy().starts_with(how));
                    for dir in trials {
                        let name = project.file_name().to_string_lossy().into_owned();
                        let key = dir.file_name().to_string_lossy().into_owned();
                        left.extend(
                            list(&dir.path().join(below))
                                .map(|at| (name.clone(), key.clone(), at.path())),
                        );
                    }
                }
                Ok(left)
            });
            for (project, key, root) in left.await? {
                let Ok(id) = project.parse() else { continue };
                let mut project = self.store.project(id).await?;
                // It says itself which repository it is of.
                let at = root.clone();
                let of = blocking(move || {
                    let how = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
                    let of = checkout::git(&at, &how).ok();
                    Ok(of.filter(|_| at.join(".git").is_file()))
                });
                if let Some(of) = of.await? {
                    project.root_path = of;
                }
                let trial = Trial {
                    project,
                    branch: format!("sei/{key}"),
                    root,
                };
                self.end_trial(&trial).await;
            }
        }
        Ok(())
    }

    async fn remove_disk(
        &self,
        project: &RegisteredProject,
        root: &str,
        branch: &str,
        repos: Option<&Value>,
    ) {
        let members: Vec<Member> = repos
            .and_then(|r| serde_json::from_value(r.clone()).ok())
            .unwrap_or_default();
        let (repo, root, branch) = (
            PathBuf::from(&project.root_path),
            PathBuf::from(root),
            branch.to_owned(),
        );
        let _ = blocking(move || {
            if let Some(sandbox) = Sandbox::of(&root)? {
                sandbox.remove()
            } else if members.is_empty() {
                checkout::remove_worktree(&repo, &root, &branch)
            } else {
                for m in members.iter().rev() {
                    checkout::remove_worktree(
                        Path::new(&m.repo_path),
                        Path::new(&m.worktree_path),
                        &m.branch,
                    )?;
                }
                fs::remove_dir_all(&root)
            }
        })
        .await;
    }

    /// Review the configuration in this workspace's checkout.
    pub async fn hooks_review(&self, id: WorkspaceId) -> Result<Value, SeiError> {
        let workspace = self.store.workspace(id).await?;
        let project = self.store.project(workspace.project_id).await?;
        let (review, approved) = self.config_at(&project, &workspace.root_path).await?;
        Ok(json!({ "config": review, "config_approved": approved.is_some() }))
    }

    /// Approve the configuration the Owner reviewed in this workspace's checkout. Approval never
    /// runs anything; hooks run at the next create, settle or archive.
    pub async fn approve_hooks(
        &self,
        id: WorkspaceId,
        reviewed: String,
    ) -> Result<Value, SeiError> {
        let workspace = self.store.workspace(id).await?;
        let mut project = self.store.project(workspace.project_id).await?;
        project.root_path = workspace.root_path;
        let _serial = self.files.lock().await;
        let home = self.home.clone();
        let outcome =
            tokio::task::spawn_blocking(move || trust::approve(&home, &project, &reviewed))
                .await
                .map_err(|e| error(ErrorCode::Internal, e.to_string()))?;
        match outcome {
            Ok(review) => Ok(json!({ "config": review, "config_approved": true })),
            Err(trust::TrustError::Changed(review)) => Err(SeiError {
                details: Some(json!({ "config": review })),
                ..error(
                    ErrorCode::Conflict,
                    "the configuration changed; review it again",
                )
            }),
            Err(trust::TrustError::SelfGranting) => Err(error(
                ErrorCode::ScopeForbidden,
                "the Space directory is inside this project; a repository cannot approve itself",
            )),
            Err(trust::TrustError::Io(e)) => Err(io_error(e)),
        }
    }

    pub async fn settle(&self, id: WorkspaceId) -> Result<Value, SeiError> {
        let workspace = self.store.workspace(id).await?;
        let project = self.store.project(workspace.project_id).await?;
        let key = id.to_string();
        let hooks = match self.hooks_for(&project, &workspace.root_path).await? {
            Ok(config) => self
                .running
                .run_hooks(
                    &key,
                    &config.hooks.on_settle,
                    Path::new(&workspace.root_path),
                    HOOK_TIMEOUT,
                )
                .await
                .map_err(io_error)?,
            Err(_) => Vec::new(),
        };
        let mut stopped = self.running.stop(&key, true).await;
        stopped.extend(self.terminals.stop_in(id, true).await?);
        let workspace = self.store.settle_workspace(id).await?;
        Ok(json!({ "workspace": workspace, "hooks": hooks, "stopped": stopped }))
    }

    async fn append(&self, file: &str, entry: Value) -> Result<(), SeiError> {
        let _serial = self.files.lock().await;
        let dir = self.home.join("audit");
        let path = dir.join(file);
        blocking(move || {
            sei_os::fs::home(&dir)?;
            let mut f = sei_os::fs::append(&path)?;
            let mut line = serde_json::to_vec(&entry).map_err(io::Error::other)?;
            line.push(b'\n');
            f.write_all(&line)?;
            f.sync_all()
        })
        .await
    }

    /// A crash between making a worktree and recording it leaves a directory no workspace names.
    /// List each once for the user and delete nothing: a retry with the same key may adopt it.
    pub async fn quarantine_orphans(&self) -> Result<(), SeiError> {
        let known = self.store.managed_checkouts().await?;
        let (roots, listed) = (
            [self.managed_root(), self.sandboxes()],
            self.home.join("audit/quarantine.jsonl"),
        );
        let found = blocking(move || {
            let read = |dir: &Path| match fs::read_dir(dir) {
                Ok(entries) => entries.map(|e| Ok(e?.path())).collect(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(e),
            };
            let listed = match fs::read_to_string(listed) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
                text => text?,
            };
            let listed: Vec<PathBuf> = listed
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter_map(|v| Some(v["path"].as_str()?.into()))
                .collect();
            let mut found = Vec::new();
            let projects = [read(&roots[0])?, read(&roots[1])?].concat();
            for project in projects.iter().filter(|p| p.is_dir()) {
                for dir in read(project)?.into_iter().filter(|p| p.is_dir()) {
                    if !known.iter().any(|k| Path::new(k).starts_with(&dir))
                        && !listed.contains(&dir)
                    {
                        found.push(dir);
                    }
                }
            }
            Ok(found)
        })
        .await?;
        for dir in found {
            let why = "no workspace records this directory";
            self.append(
                "quarantine.jsonl",
                json!({ "path": dir, "disk": Disk::Quarantined { why: why.into() }, "at_unix_ms": unix_ms() }),
            )
            .await?;
        }
        Ok(())
    }

    /// Archive a workspace. The record is always archived unless deleting would lose work; the
    /// directory goes only when Sei made it, nothing else uses it, someone owns the work, and
    /// nothing unsaved is in it. `actor` is the verified caller, never a client claim.
    pub async fn archive(
        &self,
        caller: &StoreCaller,
        id: WorkspaceId,
        actor: Option<&str>,
        reason: &str,
        force: bool,
    ) -> Result<Archived, SeiError> {
        let Some(actor) = actor.filter(|a| !a.trim().is_empty()) else {
            return Err(error(
                ErrorCode::Unauthorized,
                "cleanup needs a verified actor",
            ));
        };
        if reason.trim().is_empty() {
            return Err(error(ErrorCode::InvalidParams, "cleanup needs a reason"));
        }
        let view = self.store.workspace(id).await?;
        let project = self.store.project(view.project_id).await?;
        let members: Vec<Member> = match (&view.kind, &view.repos) {
            (_, Some(repos)) => serde_json::from_value(repos.clone())
                .map_err(|e| error(ErrorCode::Internal, e.to_string()))?,
            (CheckoutKind::Worktree, _) => vec![Member {
                name: repo_name(&project.root_path),
                repo_path: project.root_path.clone(),
                worktree_path: view.root_path.clone(),
                branch: view.branch.clone().unwrap_or_default(),
            }],
            _ => Vec::new(),
        };
        let losses = if view.managed && !view.cleaned {
            let (list, root) = (members.clone(), PathBuf::from(&view.root_path));
            blocking(move || {
                Ok(list
                    .iter()
                    .map(|m| loss::inspect(&root, Path::new(&m.worktree_path), &m.branch))
                    .collect::<Vec<_>>())
            })
            .await?
        } else {
            Vec::new()
        };
        let lossy = losses.iter().any(|l| !l.is_empty());
        let deleting = view.managed && !view.cleaned && view.other_refs == 0 && view.owners > 0;
        if deleting && (view.running_agents > 0 || (lossy && !force)) {
            let why = match view.running_agents {
                0 => {
                    let lost = losses.iter().filter(|l| !l.is_empty());
                    let lost: Vec<String> = lost.map(Loss::to_string).collect();
                    format!(
                        "deleting this checkout would lose work; `--force` deletes it anyway\n{}",
                        lost.join("\n")
                    )
                }
                n => format!("{n} Session(s) are working in it; stop them first"),
            };
            return Err(SeiError {
                details: Some(json!({ "losses": losses, "running_agents": view.running_agents })),
                ..error(ErrorCode::DirtyWorktree, why)
            });
        }
        let key = id.to_string();
        self.running.stop(&key, false).await;
        self.terminals.stop_in(id, false).await?;
        let disk = if !view.managed {
            Disk::Kept {
                why: "user_directory",
            }
        } else if view.cleaned {
            Disk::Deleted
        } else if view.other_refs > 0 {
            Disk::Kept { why: "shared" }
        } else if view.owners == 0 {
            Disk::Kept {
                why: "no_task_or_agent",
            }
        } else {
            let (root, sandboxes) = (self.managed_root(), self.sandboxes());
            let list = members.clone();
            let proven = blocking(move || {
                if let [only] = &list[..]
                    && let Some(sandbox) = Sandbox::of(Path::new(&only.worktree_path))?
                {
                    return Ok(sandbox.complete()
                        && sandbox.repo().starts_with(sei_os::fs::full(&sandboxes)?));
                }
                Ok(!list.is_empty()
                    && list.iter().all(|m| {
                        checkout::owned(
                            Path::new(&m.repo_path),
                            Path::new(&m.worktree_path),
                            &m.branch,
                            &root,
                        )
                    }))
            })
            .await?;
            if proven {
                if let Ok(config) = self.hooks_for(&project, &view.root_path).await? {
                    let _ = self
                        .running
                        .run_hooks(
                            &key,
                            &config.hooks.teardown,
                            Path::new(&view.root_path),
                            HOOK_TIMEOUT,
                        )
                        .await;
                }
                self.remove_disk(
                    &project,
                    &view.root_path,
                    view.branch.as_deref().unwrap_or_default(),
                    view.repos.as_ref(),
                )
                .await;
                if Path::new(&view.root_path).exists() {
                    Disk::Quarantined {
                        why: "removal did not finish".into(),
                    }
                } else {
                    self.store.mark_checkout_cleaned(view.checkout_id).await?;
                    Disk::Deleted
                }
            } else {
                Disk::Quarantined {
                    why: "ownership could not be proven".into(),
                }
            }
        };
        let workspace = self.store.archive_workspace(caller, id).await?;
        let entry = json!({
            "actor": actor, "reason": reason, "workspace_id": key, "checkout_id": view.checkout_id,
            "path": view.root_path, "disk": disk, "losses": losses, "force": force,
            "at_unix_ms": unix_ms(),
        });
        if matches!(disk, Disk::Quarantined { .. }) {
            self.append("quarantine.jsonl", entry.clone()).await?;
        }
        self.append("cleanup.jsonl", entry).await?;
        let losses = if matches!(disk, Disk::Deleted) {
            Vec::new()
        } else {
            losses
        };
        Ok(Archived {
            workspace,
            disk,
            losses,
        })
    }
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn only_so_many_checkouts_are_made_at_once_also_when_nobody_waits_for_them() {
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        let one = || {
            making(|| {
                MOST.fetch_max(NOW.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(50));
                NOW.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
        };
        // These begin, and then whoever asked for them goes away.
        for _ in 0..4 {
            let soon = std::time::Duration::from_millis(5);
            assert!(tokio::time::timeout(soon, one()).await.is_err());
        }
        futures_util::future::try_join_all((0..12).map(|_| one()))
            .await
            .unwrap();
        assert_eq!(MOST.load(Ordering::SeqCst), 4);
    }
}
