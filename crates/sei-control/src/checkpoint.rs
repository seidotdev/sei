//! Checkpoints: snapshot a workspace's code, and roll it back after taking a protection
//! snapshot of what is there now. A rollback overwrites a directory only when it is a single
//! repository or directory still in the state Sei last recorded; otherwise it restores into a
//! separate directory and leaves the original for the user to compare.
use sei_store::{BlobStore, CheckpointStore, ProjectStore, WorkspaceStore, sqlite::StorePool};
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{AgentId, CheckoutId, CheckpointId, HostId, ProjectId, WorkspaceId},
    schema::{CheckoutKind, Checkpoint, CheckpointKind, CheckpointStatus},
    store::{NewCheckpoint, WorkspaceView},
};
use sei_worker::{
    checkout::Member,
    checkpoint::{self as disk, GitSnapshot, Manifest},
    delivery,
};
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

fn error(code: ErrorCode, message: impl Into<String>) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

fn io_error(e: io::Error) -> SeiError {
    let code = match e.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => ErrorCode::InvalidParams,
        io::ErrorKind::NotFound => ErrorCode::Conflict,
        _ => ErrorCode::Internal,
    };
    error(code, e.to_string())
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, SeiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| error(ErrorCode::Internal, e.to_string()))?
        .map_err(io_error)
}

/// What a snapshot holds, as the disk side recorded it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Refs {
    Git {
        repos: Vec<GitSnapshot>,
    },
    FsCas {
        root: String,
        manifest_blob: String,
        tree_digest: String,
    },
}

impl Refs {
    /// The content identity of the snapshot, one entry per repository.
    fn state(&self) -> Vec<String> {
        match self {
            Refs::Git { repos } => repos.iter().map(|r| r.tree.clone()).collect(),
            Refs::FsCas { tree_digest, .. } => vec![tree_digest.clone()],
        }
    }
}

fn refs_of(c: &Checkpoint) -> Result<Refs, SeiError> {
    if c.status != CheckpointStatus::Ready {
        let why = format!("checkpoint {} was purged", c.id);
        return Err(error(ErrorCode::Conflict, why));
    }
    serde_json::from_value(c.refs_json.clone())
        .map_err(|e| error(ErrorCode::Internal, format!("checkpoint {}: {e}", c.id)))
}

/// What the directory should hold now if nothing outside Sei touched it: the last snapshot,
/// or what an in-place rollback after it put there.
fn expected_state(last: &Checkpoint) -> Result<Vec<String>, SeiError> {
    if rolled_back(last) {
        let state = last.refs_json["rollback"]["state"].clone();
        return Ok(serde_json::from_value(state).unwrap_or_default());
    }
    Ok(refs_of(last)?.state())
}

/// Whether the rollback this snapshot protects did change the directory.
fn rolled_back(c: &Checkpoint) -> bool {
    let rollback = &c.refs_json["rollback"];
    rollback["mode"] == "in_place" && rollback.get("error").is_none()
}

fn hex(digest: [u8; 32]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn unhex(text: &str) -> io::Result<[u8; 32]> {
    let mut out = [0u8; 32];
    if text.len() != 64 {
        return Err(io::Error::other("bad digest"));
    }
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).map_err(io::Error::other)?;
    }
    Ok(out)
}

/// A turn's hold on its checkout. While any turn holds one, the checkout cannot be rolled back.
pub type TurnHold = OwnedRwLockReadGuard<()>;

/// A checkout nobody else can work in while this is held.
pub struct Alone {
    ws: WorkspaceView,
    _write: OwnedRwLockWriteGuard<()>,
}

/// See [`disk::uncommit`]. A snapshot of a repository without a commit stays as it is.
pub async fn uncommit(dir: PathBuf, commit: String, head: Option<String>) -> Result<(), SeiError> {
    match head {
        Some(head) => blocking(move || disk::uncommit(&dir, &commit, &head)).await,
        None => Ok(()),
    }
}

/// Where the lines of the repository at `repo` are, see [`delivery::Lines`]. It is the project's own
/// folder, or another one that the project has.
pub fn kept(home: &Path, (project, root): (ProjectId, &str), repo: &str) -> PathBuf {
    let name = match repo == root {
        true => format!("{project}.git"),
        false => {
            let of = format!("{:x}", sha2::Sha256::digest(repo.as_bytes()));
            format!("{project}-{}.git", &of[..16])
        }
    };
    home.join("deliveries").join(name)
}

/// Held while something is made in one of these repositories that has no name in it yet, and alone
/// to clean one up.
pub(crate) static LINES: RwLock<()> = RwLock::const_new(());

/// Remove the Git refs of the snapshots that a purge took out of use, also from the repository a
/// worktree that is gone belonged to, and what they held from Sei's own. Files of plain folders are
/// the store's own.
pub async fn forget_purged(home: &Path, store: &StorePool) -> Result<(), SeiError> {
    let (mut gone, mut used) = (Vec::new(), std::collections::BTreeSet::new());
    for snapshot in store.discarded_checkpoints().await? {
        let Ok(Refs::Git { repos }) = serde_json::from_value(snapshot.refs_json) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = repos.into_iter().map(|r| r.repo_path.into()).collect();
        let ws = store.workspace(snapshot.workspace_id).await?;
        let members = ws.repos.map(serde_json::from_value::<Vec<Member>>);
        let root = store.project(ws.project_id).await?.root_path;
        let mut repos: Vec<String> = (members.into_iter().flatten().flatten())
            .map(|m| m.repo_path)
            .collect();
        repos.push(root.clone());
        let lines: Vec<_> = repos
            .iter()
            .map(|repo| kept(home, (ws.project_id, &root), repo))
            .filter(|dir| dir.exists())
            .collect();
        dirs.extend(repos.into_iter().map(PathBuf::from));
        used.extend(lines.iter().cloned());
        let id = snapshot.id.to_string();
        blocking(move || {
            dirs.iter().try_for_each(|dir| {
                disk::forget(dir, &id)?;
                delivery::forget(dir, &id)
            })?;
            (lines.iter()).try_for_each(|kept| delivery::forget(kept, &id))
        })
        .await?;
        gone.push(snapshot.id);
    }
    if gone.is_empty() {
        return Ok(());
    }
    let alone = LINES.write().await;
    // It goes on when nobody waits for it any more, and so does what keeps the others away.
    blocking(move || {
        let _alone = alone;
        used.iter().try_for_each(|dir| delivery::prune(dir))
    })
    .await?;
    for id in gone {
        store.checkpoint_removed(id).await?;
    }
    Ok(())
}

pub struct Checkpoints {
    home: PathBuf,
    store: StorePool,
    host: HostId,
    /// The checkout write lock: turns share it, a rollback takes it alone.
    locks: Mutex<HashMap<CheckoutId, Arc<RwLock<()>>>>,
}

impl Checkpoints {
    pub fn new(home: PathBuf, store: StorePool, host: HostId) -> Self {
        Self {
            home,
            store,
            host,
            locks: Mutex::default(),
        }
    }

    fn lock(&self, checkout: CheckoutId) -> Arc<RwLock<()>> {
        self.locks
            .lock()
            .unwrap()
            .entry(checkout)
            .or_default()
            .clone()
    }

    /// Hold the checkout for a turn. Refused while a rollback is changing it.
    pub fn hold(&self, checkout: CheckoutId) -> Result<TurnHold, SeiError> {
        self.lock(checkout).try_read_owned().map_err(|_| {
            error(
                ErrorCode::Conflict,
                "a rollback is changing this checkout; try again when it ends",
            )
        })
    }

    /// The directories a workspace's snapshot covers, with whether they are Git repositories.
    fn targets(ws: &WorkspaceView) -> Result<(bool, Vec<PathBuf>), SeiError> {
        match ws.kind {
            _ if ws.repos.is_some() || ws.kind == CheckoutKind::TaskFolder => {
                let members: Vec<Member> =
                    serde_json::from_value(ws.repos.clone().unwrap_or(Value::Null))
                        .map_err(|e| error(ErrorCode::Internal, e.to_string()))?;
                Ok((
                    true,
                    members
                        .into_iter()
                        .map(|m| m.worktree_path.into())
                        .collect(),
                ))
            }
            CheckoutKind::Directory => Ok((false, vec![ws.root_path.clone().into()])),
            _ => Ok((true, vec![ws.root_path.clone().into()])),
        }
    }

    async fn snapshot(
        &self,
        ws: &WorkspaceView,
        id: CheckpointId,
        previous: HashMap<String, String>,
    ) -> Result<(Refs, Option<Manifest>), SeiError> {
        let (git, dirs) = Self::targets(ws)?;
        if git {
            let id = id.to_string();
            let repos = blocking(move || {
                dirs.iter()
                    .map(|d| {
                        let root = disk::toplevel(d)?;
                        let before = previous.get(&*root.to_string_lossy()).map(String::as_str);
                        disk::capture(d, &id, before)
                    })
                    .collect()
            })
            .await?;
            return Ok((Refs::Git { repos }, None));
        }
        let root = dirs.into_iter().next().unwrap_or_default();
        let (store, handle) = (self.store.clone(), tokio::runtime::Handle::current());
        let walk = root.clone();
        let manifest = blocking(move || {
            disk::manifest(&walk, |bytes| {
                handle
                    .block_on(store.put(&bytes))
                    .map(hex)
                    .map_err(|e| io::Error::other(e.message))
            })
        })
        .await?;
        let blob = self
            .store
            .put(
                &serde_json::to_vec(&manifest)
                    .map_err(|e| error(ErrorCode::Internal, e.to_string()))?,
            )
            .await?;
        Ok((
            Refs::FsCas {
                root: root.to_string_lossy().into_owned(),
                manifest_blob: hex(blob),
                tree_digest: disk::manifest_digest(&manifest),
            },
            Some(manifest),
        ))
    }

    async fn record(
        &self,
        ws: &WorkspaceView,
        agent: AgentId,
        kind: CheckpointKind,
        turn_id: Option<String>,
        note: Option<String>,
    ) -> Result<Checkpoint, SeiError> {
        let id: CheckpointId = format!("cpk_{}", ulid::Ulid::generate())
            .parse()
            .map_err(|_| error(ErrorCode::Internal, "checkpoint id"))?;
        // Change counts are against the series' previous snapshot of each repository.
        let mut previous = HashMap::new();
        let series = self.store.checkpoints(ws.workspace_id).await?;
        if let Some(last) = series
            .iter()
            .filter(|c| c.agent_id == agent)
            .max_by_key(|c| c.ordinal)
            && let Ok(Refs::Git { repos }) = refs_of(last)
        {
            previous.extend(repos.into_iter().map(|r| (r.repo_path, r.commit)));
        }
        let (refs, _) = self.snapshot(ws, id, previous).await?;
        let mut refs_json =
            serde_json::to_value(&refs).map_err(|e| error(ErrorCode::Internal, e.to_string()))?;
        // The data contract's flat fields describe the lead repository; `repos` holds them all.
        if let Refs::Git { repos } = &refs
            && let Some(lead) = repos.first()
        {
            let flat = serde_json::to_value(lead)
                .map_err(|e| error(ErrorCode::Internal, e.to_string()))?;
            for key in [
                "repoPath",
                "gitRef",
                "headSha",
                "filesChanged",
                "insertions",
                "deletions",
            ] {
                refs_json[key] = flat[key].clone();
            }
        }
        if let Some(note) = note {
            refs_json["note"] = note.into();
        }
        // Git refs and blob paths are this machine's; another host cannot restore from them.
        refs_json["portable"] = false.into();
        refs_json["host_id"] = self.host.to_string().into();
        self.store
            .record_checkpoint(NewCheckpoint {
                id,
                workspace_id: ws.workspace_id,
                agent_id: agent,
                turn_id,
                kind,
                refs_json,
            })
            .await
    }

    /// Snapshot a workspace for `agent`. A turn holds the checkout already; a manual snapshot
    /// takes the same shared hold so it never overlaps a rollback.
    pub async fn capture(
        &self,
        workspace: WorkspaceId,
        agent: AgentId,
        kind: CheckpointKind,
        turn_id: Option<String>,
    ) -> Result<Checkpoint, SeiError> {
        self.capture_noted(workspace, agent, kind, turn_id, None)
            .await
    }

    /// [`Self::capture`] with the Owner's note on it.
    pub async fn capture_noted(
        &self,
        workspace: WorkspaceId,
        agent: AgentId,
        kind: CheckpointKind,
        turn_id: Option<String>,
        note: Option<String>,
    ) -> Result<Checkpoint, SeiError> {
        let ws = self.store.workspace(workspace).await?;
        let _hold = (kind == CheckpointKind::Manual)
            .then(|| self.hold(ws.checkout_id))
            .transpose()?;
        self.record(&ws, agent, kind, turn_id, note).await
    }

    /// What changed between two snapshots of one workspace, or between one and the files as
    /// they are now. Reads only; nothing is recorded or pinned.
    pub async fn diff(
        &self,
        from: CheckpointId,
        to: Option<CheckpointId>,
    ) -> Result<Value, SeiError> {
        let a = self.store.find_checkpoint(from).await?;
        let b = match to {
            Some(id) => Some(self.store.find_checkpoint(id).await?),
            None => None,
        };
        if b.as_ref().is_some_and(|b| b.workspace_id != a.workspace_id) {
            return Err(error(
                ErrorCode::InvalidParams,
                "both checkpoints must be of one workspace",
            ));
        }
        let (ra, rb) = (refs_of(&a)?, b.as_ref().map(refs_of).transpose()?);
        let ws = self.store.workspace(a.workspace_id).await?;
        let repos = match (&ra, &rb) {
            (Refs::Git { repos: left }, Some(Refs::Git { repos: right })) => {
                let pairs: Vec<_> = left.iter().cloned().zip(right.iter().cloned()).collect();
                blocking(move || {
                    pairs
                        .iter()
                        .map(|(l, r)| {
                            let files = disk::changes(Path::new(&l.repo_path), &l.commit, &r.commit)?;
                            Ok(json!({ "repoPath": l.repo_path, "from": l.commit, "to": r.commit, "files": files }))
                        })
                        .collect::<io::Result<Vec<_>>>()
                })
                .await?
            }
            (Refs::Git { repos: left }, None) => {
                if ws.cleaned {
                    return Err(error(
                        ErrorCode::Conflict,
                        "the workspace's directory is gone",
                    ));
                }
                let left = left.clone();
                blocking(move || {
                    left.iter()
                        .map(|l| {
                            let root = Path::new(&l.repo_path);
                            let now = disk::current_tree(root)?;
                            let files = disk::changes(root, &l.commit, &now)?;
                            Ok(json!({ "repoPath": l.repo_path, "from": l.commit, "to": "work tree", "files": files }))
                        })
                        .collect::<io::Result<Vec<_>>>()
                })
                .await?
            }
            (Refs::FsCas { root, .. }, rb) => {
                let before = self.manifest(&ra).await?;
                let after = match rb {
                    Some(rb) => self.manifest(rb).await?,
                    None => {
                        let (store, handle, walk) = (
                            self.store.clone(),
                            tokio::runtime::Handle::current(),
                            PathBuf::from(root),
                        );
                        // Hashing only; the bytes are stored as they would be by a snapshot.
                        blocking(move || {
                            disk::manifest(&walk, |bytes| {
                                handle
                                    .block_on(store.put(&bytes))
                                    .map(hex)
                                    .map_err(|e| io::Error::other(e.message))
                            })
                        })
                        .await?
                    }
                };
                vec![json!({ "root": root, "files": disk::manifest_changes(&before, &after) })]
            }
            _ => {
                return Err(error(
                    ErrorCode::InvalidParams,
                    "the checkpoints hold different kinds of snapshot",
                ));
            }
        };
        Ok(json!({ "from": from.to_string(), "to": to.map(|t| t.to_string()), "repos": repos }))
    }

    /// The baseline a series starts from, taken once before the agent's first turn here.
    /// Returns the series' first checkpoint, the start every later check is frozen against.
    pub async fn baseline(
        &self,
        workspace: WorkspaceId,
        agent: AgentId,
    ) -> Result<sei_types::id::CheckpointId, SeiError> {
        let first = self
            .store
            .checkpoints(workspace)
            .await?
            .into_iter()
            .filter(|c| c.agent_id == agent)
            .min_by_key(|c| c.ordinal);
        Ok(match first {
            Some(c) => c.id,
            None => {
                self.capture(workspace, agent, CheckpointKind::Baseline, None)
                    .await?
                    .id
            }
        })
    }

    async fn blob(&self, digest: &str) -> io::Result<Vec<u8>> {
        self.store
            .get(&unhex(digest)?)
            .await
            .map_err(|e| io::Error::other(e.message))?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("blob {digest} is gone"))
            })
    }

    async fn manifest(&self, refs: &Refs) -> Result<Manifest, SeiError> {
        let Refs::FsCas { manifest_blob, .. } = refs else {
            return Ok(Manifest::new());
        };
        let bytes = self.blob(manifest_blob).await.map_err(io_error)?;
        serde_json::from_slice(&bytes).map_err(|e| error(ErrorCode::Internal, e.to_string()))
    }

    /// Write a manifest's files into `root` from the blob store.
    async fn write(
        &self,
        root: PathBuf,
        target: Manifest,
        current: Manifest,
    ) -> Result<(), SeiError> {
        let (store, handle) = (self.store.clone(), tokio::runtime::Handle::current());
        blocking(move || {
            disk::write_manifest(&root, &target, &current, |digest| {
                handle
                    .block_on(store.get(&unhex(digest)?))
                    .map_err(|e| io::Error::other(e.message))?
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, format!("blob {digest} is gone"))
                    })
            })
        })
        .await
    }

    /// The commit that holds a snapshot of one repository, and the commit it was made on.
    pub async fn commit_of(
        &self,
        target: CheckpointId,
    ) -> Result<(String, Option<String>), SeiError> {
        match refs_of(&self.store.find_checkpoint(target).await?)? {
            Refs::Git { mut repos } if repos.len() == 1 => {
                let snap = repos.remove(0);
                Ok((snap.commit, snap.head_sha))
            }
            _ => Err(error(
                ErrorCode::Conflict,
                "only the code of a single Git repository can be put into a new worktree",
            )),
        }
    }

    /// The commit that the repository at `at` is kept as in a snapshot, which may have others.
    pub async fn commit_at(&self, of: CheckpointId, at: PathBuf) -> Result<String, SeiError> {
        let found = refs_of(&self.store.find_checkpoint(of).await?)?;
        let Refs::Git { repos } = found else {
            return Ok(self.commit_of(of).await?.0);
        };
        if let [only] = &repos[..] {
            return Ok(only.commit.clone());
        }
        // Where the folder is gone, it is as it was called.
        let top = at.clone();
        let top = blocking(move || Ok(disk::toplevel(&top).unwrap_or(top))).await?;
        let one = (repos.into_iter())
            .find(|one| Path::new(&one.repo_path) == top || Path::new(&one.repo_path) == at);
        let one = one.ok_or_else(|| {
            error(
                ErrorCode::Conflict,
                "the snapshot does not have that repository",
            )
        })?;
        Ok(one.commit)
    }

    /// Where each repository of a snapshot is, and the commit that it is kept as.
    pub async fn commits_of(&self, of: CheckpointId) -> Result<Vec<(String, String)>, SeiError> {
        match refs_of(&self.store.find_checkpoint(of).await?)? {
            Refs::Git { repos } => Ok((repos.into_iter())
                .map(|one| (one.repo_path, one.commit))
                .collect()),
            Refs::FsCas { .. } => Err(error(ErrorCode::Conflict, "it is no Git repository")),
        }
    }

    /// Roll a workspace back to `target`.
    pub async fn rollback(&self, target: CheckpointId) -> Result<Value, SeiError> {
        let alone = self.alone(target).await?;
        self.restore(&alone, target, false).await
    }

    /// Take the checkout `target` belongs to for a rollback. Refused while a turn works there.
    pub async fn alone(&self, target: CheckpointId) -> Result<Alone, SeiError> {
        let goal = self.store.find_checkpoint(target).await?;
        if goal.status != CheckpointStatus::Ready {
            return Err(error(
                ErrorCode::Conflict,
                format!("checkpoint {target} is not ready"),
            ));
        }
        let ws = self.store.workspace(goal.workspace_id).await?;
        if ws.cleaned {
            return Err(error(
                ErrorCode::Conflict,
                "the workspace's directory is gone",
            ));
        }
        let _write = self.lock(ws.checkout_id).try_write_owned().map_err(|_| {
            error(
                ErrorCode::Conflict,
                "another session is working in this checkout; roll back when its turn ends",
            )
        })?;
        Ok(Alone { ws, _write })
    }

    /// Take a checkout that something other than a rollback is about to change.
    pub fn only(&self, checkout: CheckoutId) -> Result<OwnedRwLockWriteGuard<()>, SeiError> {
        self.lock(checkout).try_write_owned().map_err(|_| {
            error(
                ErrorCode::Conflict,
                "a Session is working in this checkout; try again when its turn ends",
            )
        })
    }

    /// Put the code of `target` back. A protection snapshot of the current state is taken first
    /// and recorded, so this can itself be rolled back; the outcome, success or not, is written
    /// on it and on the agent's timeline. With `in_place_only`, a state that would need a
    /// separate directory is refused instead.
    pub async fn restore(
        &self,
        alone: &Alone,
        target: CheckpointId,
        in_place_only: bool,
    ) -> Result<Value, SeiError> {
        let ws = &alone.ws;
        let goal = self.store.find_checkpoint(target).await?;
        let (git, dirs) = Self::targets(ws)?;
        if git {
            let check = dirs.clone();
            let locked = blocking(move || {
                check
                    .iter()
                    .map(|d| disk::index_locked(d))
                    .collect::<io::Result<Vec<_>>>()
            })
            .await?;
            if locked.contains(&true) {
                return Err(error(
                    ErrorCode::Conflict,
                    "another Git command holds this checkout's index lock",
                ));
            }
        }
        let goal_refs = refs_of(&goal)?;
        let earlier = self.store.checkpoints(ws.workspace_id).await?;
        let last = earlier
            .iter()
            .filter(|c| c.agent_id == goal.agent_id)
            // What a rollback that left the directory alone found there is not Sei's own work.
            .filter(|c| c.kind != CheckpointKind::PreRollback || rolled_back(c))
            .max_by_key(|c| c.ordinal)
            .cloned();
        let pre = self
            .record(ws, goal.agent_id, CheckpointKind::PreRollback, None, None)
            .await?;
        let pre_refs = refs_of(&pre)?;

        let why = if dirs.len() > 1 {
            Some("a workspace with several repositories is restored into a separate directory")
        } else {
            match last.as_ref().map(expected_state).transpose()? {
                Some(expected) if expected == pre_refs.state() => None,
                Some(_) => Some("the directory changed outside Sei since the last checkpoint"),
                None => Some("Sei has no earlier checkpoint to tell whether the directory changed"),
            }
        };
        let sandboxed = sei_worker::sandbox::Sandbox::of(&dirs[0]).map_err(io_error)?;
        let sandboxed = sandboxed.is_some();
        let result = match why {
            None => self.in_place(&goal_refs, &pre_refs, dirs[0].clone()).await.map(|()| {
                json!({ "mode": "in_place", "state": goal_refs.state() })
            }),
            // Beside a sandbox its code would be outside of it.
            Some(reason) if sandboxed => Err(error(
                ErrorCode::Conflict,
                format!("{reason}, so nothing was changed here"),
            )),
            Some(reason) if in_place_only => Err(error(
                ErrorCode::Conflict,
                format!("{reason}, so nothing was changed here; a fork can take the code along"),
            )),
            Some(reason) => self.isolated(&goal_refs, &pre).await.map(|dirs| {
                json!({ "mode": "isolated", "reason": reason, "dirs": dirs, "state": pre_refs.state() })
            }),
        };
        let mut outcome = match &result {
            Ok(v) => v.clone(),
            Err(e) => {
                json!({ "mode": if why.is_none() { "in_place" } else { "isolated" }, "error": e.message })
            }
        };
        outcome["checkpoint_id"] = target.to_string().into();
        self.store.settle_rollback(pre.id, outcome.clone()).await?;
        outcome["protection_checkpoint_id"] = pre.id.to_string().into();
        match result {
            Ok(_) => Ok(outcome),
            Err(mut e) => {
                e.details = Some(outcome);
                Err(e)
            }
        }
    }

    async fn in_place(&self, goal: &Refs, pre: &Refs, root: PathBuf) -> Result<(), SeiError> {
        match (goal, pre) {
            (Refs::Git { repos: g }, Refs::Git { repos: p }) => {
                let (g, p) = (g[0].clone(), p[0].clone());
                blocking(move || {
                    disk::restore_in_place(&g, &p).or_else(|e| {
                        // Put the protection snapshot back over whatever the failure left.
                        disk::restore_in_place(&p, &g)?;
                        Err(e)
                    })
                })
                .await
            }
            _ => {
                let (target, current) = (self.manifest(goal).await?, self.manifest(pre).await?);
                match self
                    .write(root.clone(), target.clone(), current.clone())
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        self.write(root, current, target).await?;
                        Err(e)
                    }
                }
            }
        }
    }

    /// Restore into `restores/<protection id>/`. Any failure removes everything made there.
    async fn isolated(&self, goal: &Refs, pre: &Checkpoint) -> Result<Vec<String>, SeiError> {
        let base = self.home.join("restores").join(pre.id.to_string());
        match goal {
            Refs::Git { repos } => {
                let (repos, base) = (repos.clone(), base.clone());
                blocking(move || {
                    // Such as after the Space moved without its folders. Nothing is written then.
                    let here = |snap: &&disk::GitSnapshot| {
                        disk::present(Path::new(&snap.repo_path), &snap.commit)
                    };
                    if let Some(lost) = repos.iter().find(|snap| !here(snap)) {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("{}: snapshot {} is not there", lost.repo_path, lost.commit),
                        ));
                    }
                    let mut made: Vec<(PathBuf, PathBuf)> = Vec::new();
                    for (i, snap) in repos.iter().enumerate() {
                        let name = Path::new(&snap.repo_path).file_name().map_or_else(
                            || format!("repo-{i}"),
                            |n| n.to_string_lossy().into_owned(),
                        );
                        let dir = base.join(name);
                        if let Err(e) = std::fs::create_dir_all(&base)
                            .and_then(|()| disk::restore_isolated(snap, &dir))
                        {
                            for (repo, dir) in made.iter().rev() {
                                disk::remove_isolated(repo, dir);
                            }
                            let _ = std::fs::remove_dir_all(&base);
                            return Err(io::Error::new(
                                e.kind(),
                                format!("{}: {e}", snap.repo_path),
                            ));
                        }
                        made.push((snap.repo_path.clone().into(), dir));
                    }
                    Ok(made
                        .into_iter()
                        .map(|(_, d)| d.to_string_lossy().into_owned())
                        .collect())
                })
                .await
            }
            Refs::FsCas { .. } => {
                let target = self.manifest(goal).await?;
                let dir = base.join("files");
                std::fs::create_dir_all(&dir).map_err(io_error)?;
                if let Err(e) = self.write(dir.clone(), target, Manifest::new()).await {
                    let _ = std::fs::remove_dir_all(&base);
                    return Err(e);
                }
                Ok(vec![dir.to_string_lossy().into_owned()])
            }
        }
    }
}
