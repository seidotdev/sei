use super::{Result, StoreError};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, GateId, ProjectId, SpaceId},
    schema::{ActorKind, DeviceGrant, GrantTarget, Permission, TrustRole},
    store::{InputOrigin, OperationKind, StorageWrite, StoreCaller},
};

pub(super) struct Authority<'a> {
    db: &'a Connection,
    pub(super) space: SpaceId,
    /// What the device was given, and each one before it that its access comes from.
    chain: Vec<Vec<DeviceGrant>>,
}

impl Authority<'_> {
    /// Whether every one in the chain has a grant for which `fits` holds.
    fn all_have(&self, fits: impl Fn(&DeviceGrant) -> bool) -> bool {
        !self.chain.is_empty() && self.chain.iter().all(|grants| grants.iter().any(&fits))
    }

    fn current_project(&self, target: GrantTarget) -> Result<Option<ProjectId>> {
        let project = match target {
            GrantTarget::Space(id) if id == self.space => None,
            GrantTarget::Space(_) => return Err(StoreError::Forbidden),
            GrantTarget::Project(id) => Some(id),
            GrantTarget::Agent(id) => self.agent_project(id)?,
        };
        if let Some(id) = project {
            let active: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id=? AND deleted_at IS NULL)",
                [id.to_string()],
                |r| r.get(0),
            )?;
            if !active {
                return Err(StoreError::Forbidden);
            }
        }
        Ok(project)
    }

    pub(super) fn require(&self, permission: Permission, target: GrantTarget) -> Result<()> {
        let project = self.current_project(target)?;
        if self.all_have(|grant| {
            grant.permission == permission
                && (grant.target == target
                    || grant.target == GrantTarget::Space(self.space)
                    || Some(grant.target) == project.map(GrantTarget::Project))
        }) {
            Ok(())
        } else {
            Err(StoreError::Forbidden)
        }
    }

    /// Check that something may be run in `target`. Only a sandbox confines what runs in a
    /// Session. In any other, it can do all that this machine's user can, far outside of one
    /// project, so that takes access to the whole Space.
    pub(super) fn may_run(&self, target: GrantTarget) -> Result<()> {
        self.require(Permission::WorkspaceWrite, target)?;
        match target {
            GrantTarget::Agent(id) if confined(self.db, &id.to_string())? => Ok(()),
            _ => self.require(Permission::WorkspaceWrite, GrantTarget::Space(self.space)),
        }
    }

    // A Space manager or a direct Agent manager can remove a stale grant even after deletion.
    fn manage_existing_source(&self, source: AgentId) -> Result<()> {
        if self.all_have(|grant| {
            grant.permission == Permission::AccessManage
                && (grant.target == GrantTarget::Space(self.space)
                    || grant.target == GrantTarget::Agent(source))
        }) {
            return Ok(());
        }
        self.require(Permission::AccessManage, GrantTarget::Agent(source))
    }

    fn agent_project(&self, id: AgentId) -> Result<Option<ProjectId>> {
        // A session belongs to its workspace. Reject inconsistent project links.
        let project: Option<String> = self
            .db
            .query_row(
                "SELECT coalesce(w.project_id,a.project_id) FROM agents a
             LEFT JOIN workspaces w ON w.id=a.workspace_id
             WHERE a.id=? AND a.deleted_at IS NULL AND w.deleted_at IS NULL
               AND (a.workspace_id IS NULL OR w.id IS NOT NULL)
               AND (a.project_id IS NULL OR w.id IS NULL OR a.project_id=w.project_id)",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::Forbidden)?;
        project
            .map(|id| id.parse().map_err(|_| StoreError::Forbidden))
            .transpose()
    }

    pub(super) fn gate(&self, id: GateId) -> Result<()> {
        let (work, workspace): (Option<String>, Option<String>) = self
            .db
            .query_row(
                "SELECT work_item_id,workspace_id FROM gates WHERE id=?",
                [id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(StoreError::Forbidden)?;
        let mut targets = Vec::new();
        if let Some(agent) = gate_agent(self.db, id)? {
            targets.push(GrantTarget::Agent(agent));
        }
        if let Some(workspace) = workspace {
            targets.push(self.workspace(&workspace)?);
        }
        if let Some(work) = work {
            let (project, workspace): (Option<String>, Option<String>) = self
                .db
                .query_row(
                    "SELECT project_id,workspace_id FROM work_items WHERE id=?",
                    [work],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or(StoreError::Forbidden)?;
            if targets.is_empty() && project.is_none() && workspace.is_none() {
                targets.push(GrantTarget::Space(self.space));
            }
            if let Some(workspace) = workspace {
                targets.push(self.workspace(&workspace)?);
            }
            if let Some(project) = project {
                targets.push(GrantTarget::Project(
                    project.parse().map_err(|_| StoreError::Forbidden)?,
                ));
            }
        }
        let mut projects = targets
            .iter()
            .map(|target| self.current_project(*target))
            .collect::<Result<Vec<_>>>()?;
        projects.dedup();
        if projects.len() != 1 {
            return Err(StoreError::Forbidden);
        }
        // Agent is the most specific target and was added first when present.
        self.require(Permission::GateApprove, targets[0])
    }

    fn workspace(&self, id: &str) -> Result<GrantTarget> {
        let project: String = self
            .db
            .query_row(
                "SELECT project_id FROM workspaces WHERE id=? AND deleted_at IS NULL",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(StoreError::Forbidden)?;
        Ok(GrantTarget::Project(
            project.parse().map_err(|_| StoreError::Forbidden)?,
        ))
    }
}

pub(super) fn gate_agent(db: &Connection, id: GateId) -> Result<Option<AgentId>> {
    let id: Option<String> = db
        .query_row(
            "SELECT coalesce(g.agent_id,w.owner_agent_id) FROM gates g
         LEFT JOIN work_items w ON w.id=g.work_item_id WHERE g.id=?",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::Forbidden)?;
    id.map(|s| s.parse().map_err(|_| StoreError::Forbidden))
        .transpose()
}

fn authority(db: &Connection, chain: Vec<Vec<DeviceGrant>>) -> Result<Authority<'_>> {
    let space: String = db
        .query_row(
            "SELECT space_id FROM space_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::Forbidden)?;
    Ok(Authority {
        db,
        space: space.parse().map_err(|_| StoreError::Forbidden)?,
        chain,
    })
}

pub(in crate::sqlite) fn validate_targets(db: &Connection, grants: &[DeviceGrant]) -> Result<()> {
    if !grants.is_empty() {
        let auth = authority(db, Vec::new())?;
        for grant in grants {
            auth.current_project(grant.target)?;
        }
    }
    Ok(())
}

pub(in crate::sqlite) fn check_owner(db: &Connection, member: &str) -> Result<()> {
    let ambiguous: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM paired_devices WHERE role='owner' AND member_id<>?)",
        [member],
        |r| r.get(0),
    )?;
    if member.trim().is_empty() || ambiguous {
        Err(StoreError::Forbidden)
    } else {
        Ok(())
    }
}

pub(super) fn device_authority<'a>(
    tx: &'a Connection,
    id: sei_types::id::DeviceId,
    member_id: &str,
) -> Result<Authority<'a>> {
    check_owner(tx, member_id)?;
    authority(tx, chain(tx, id, member_id)?)
}

/// The access of a device and of each one that its access comes from, itself first.
fn chain(
    db: &Connection,
    id: sei_types::id::DeviceId,
    member_id: &str,
) -> Result<Vec<Vec<DeviceGrant>>> {
    let mut chain = Vec::new();
    let mut next = Some(id.to_string());
    let mut query = db.prepare_cached(
        "SELECT role,scopes_json,revoked_at,delegated_by FROM paired_devices WHERE id=? AND member_id=?",
    )?;
    while let Some(id) = next {
        let found = query
            .query_row((id, member_id), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        let (role, scopes, revoked, by): (String, Option<String>, Option<String>, _) =
            found.ok_or(StoreError::Forbidden)?;
        if revoked.is_some() {
            return Err(StoreError::Revoked);
        }
        if role != "owner" {
            return Err(StoreError::Forbidden);
        }
        let grants = serde_json::from_str(scopes.as_deref().ok_or(StoreError::Forbidden)?);
        chain.push(grants.map_err(|_| StoreError::Forbidden)?);
        next = by;
    }
    Ok(chain)
}

pub(super) fn access(
    db: &Connection,
    id: sei_types::id::DeviceId,
) -> Result<Vec<Vec<DeviceGrant>>> {
    Ok(authority_of(db, id)?.0.chain)
}

/// Check that a device can give all of this to another one.
pub(in crate::sqlite) fn may_give(
    db: &Connection,
    by: sei_types::id::DeviceId,
    grants: &[DeviceGrant],
) -> Result<()> {
    let (auth, _) = authority_of(db, by)?;
    if grants.is_empty() {
        return Err(StoreError::Forbidden);
    }
    for grant in grants {
        auth.require(Permission::AccessDelegate, grant.target)?;
        auth.require(grant.permission, grant.target)?;
    }
    Ok(())
}

/// Check that a device can leave another one with just this: some of what it has, or anything
/// that it could give if its access comes from this one.
pub(in crate::sqlite) fn may_change(
    db: &Connection,
    by: sei_types::id::DeviceId,
    id: sei_types::id::DeviceId,
    grants: &[DeviceGrant],
) -> Result<()> {
    let (has, _) = authority_of(db, id)?;
    let more: Vec<_> = grants
        .iter()
        .filter(|grant| has.require(grant.permission, grant.target).is_err())
        .copied()
        .collect();
    if more.is_empty() {
        return Ok(());
    }
    let below = db
        .prepare_cached(
            "WITH RECURSIVE above(id) AS (SELECT delegated_by FROM paired_devices WHERE id=?1 UNION
               SELECT d.delegated_by FROM paired_devices d JOIN above a ON d.id=a.id)
             SELECT 1 FROM above WHERE id=?2",
        )?
        .exists([id.to_string(), by.to_string()])?;
    match below {
        true => may_give(db, by, &more),
        false => Err(StoreError::Forbidden),
    }
}

pub(super) fn authority_of(
    tx: &Connection,
    id: sei_types::id::DeviceId,
) -> Result<(Authority<'_>, String)> {
    let member: String = tx
        .query_row(
            "SELECT member_id FROM paired_devices WHERE id=?",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(StoreError::Forbidden)?;
    Ok((device_authority(tx, id, &member)?, member))
}

/// What a device asked to do, and where.
#[derive(Clone, Copy)]
pub(in crate::sqlite) struct Acting {
    pub device: sei_types::id::DeviceId,
    pub permission: Permission,
    pub target: GrantTarget,
    /// Whether it leads to something being run there.
    pub runs: bool,
}

impl Acting {
    pub fn check(&self, db: &Connection) -> Result<()> {
        let (auth, _) = authority_of(db, self.device)?;
        auth.require(self.permission, self.target)?;
        match self.runs {
            true => auth.may_run(self.target),
            false => Ok(()),
        }
    }
}

/// Which of `agents` the device may read now.
pub(super) fn readable(
    db: &Connection,
    device: sei_types::id::DeviceId,
    agents: Vec<AgentId>,
) -> Result<Vec<AgentId>> {
    may_read(db, device, agents, |agent| Some(GrantTarget::Agent(*agent)))
}

/// Those of `all` that the device may read now. Without a target, one is about the whole Space.
pub(super) fn may_read<T>(
    db: &Connection,
    device: sei_types::id::DeviceId,
    all: Vec<T>,
    target: impl Fn(&T) -> Option<GrantTarget>,
) -> Result<Vec<T>> {
    let (auth, _) = authority_of(db, device)?;
    let mut found = Vec::new();
    for one in all {
        let target = target(&one).unwrap_or(GrantTarget::Space(auth.space));
        match auth.require(Permission::WorkspaceRead, target) {
            Ok(()) => found.push(one),
            Err(StoreError::Forbidden) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

/// Whether all that runs for this Session is in a sandbox. The Worker goes by the same place, and
/// runs nothing there that it cannot confine.
pub(super) fn confined(db: &rusqlite::Connection, session: &str) -> Result<bool> {
    let root: Option<String> = db
        .query_row(
            "SELECT c.root_path FROM agents a JOIN workspaces w ON w.id=a.workspace_id
             JOIN checkouts c ON c.id=w.checkout_id
             WHERE a.id=? AND a.kind='session' AND c.is_sei_managed=1 AND c.cleaned_at IS NULL",
            [session],
            |r| r.get(0),
        )
        .optional()?;
    Ok(root.is_some_and(|root| sei_types::sandbox::place(root.as_ref()).is_some()))
}

/// Check that `origin` may give `agent` an input now. Returns the member a device belongs to.
pub(super) fn input_origin(
    tx: &Connection,
    agent: AgentId,
    origin: InputOrigin,
) -> Result<Option<String>> {
    match origin {
        InputOrigin::LocalUser(uid) if super::owner::is_here(tx, uid)? => Ok(None),
        InputOrigin::LocalUser(_) => Err(StoreError::Forbidden),
        InputOrigin::Host {} => tx
            .prepare_cached("SELECT 1 FROM agents WHERE id=? AND kind='bot'")?
            .exists([agent.to_string()])?
            .then_some(None)
            .ok_or(StoreError::Forbidden),
        InputOrigin::Session(from) => super::links::welcome(tx, from, agent).map(|()| None),
        InputOrigin::Device(id) => {
            let (auth, member) = authority_of(tx, id)?;
            auth.may_run(GrantTarget::Agent(agent))?;
            Ok(Some(member))
        }
    }
}

pub(super) fn read_diary_policy(
    db: &Transaction<'_>,
    caller: &StoreCaller,
    reader: AgentId,
) -> Result<sei_types::policy::DiaryReadPolicy> {
    let StoreCaller::Device { id, member_id } = caller else {
        return Err(StoreError::Forbidden);
    };
    let auth = device_authority(db, *id, member_id)?;
    auth.require(Permission::AccessManage, GrantTarget::Agent(reader))?;
    let policy = super::diary::policy(db, reader)?;
    for grant in &policy.diary_read_grants {
        auth.manage_existing_source(grant.source_session_id)?;
    }
    Ok(policy)
}

pub(super) fn authorize(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    batch: &[StorageWrite],
) -> Result<String> {
    let StoreCaller::Device { id, member_id } = caller else {
        if matches!(caller, StoreCaller::Local { .. })
            || batch.iter().any(|w| {
                matches!(
                    w,
                    StorageWrite::SetDiaryReadGrants { .. } | StorageWrite::ReviewPaused { .. }
                )
            })
        {
            return Err(StoreError::Forbidden);
        }
        let dispatch = match batch {
            [StorageWrite::Request(op), StorageWrite::Dispatch(req)] => Some((op, req.as_ref())),
            [StorageWrite::Request(op), StorageWrite::RetryDispatch(req)] => {
                Some((op, &req.dispatch))
            }
            _ => None,
        };
        if let Some((op, req)) = dispatch {
            let agent = op.expected.agent_id;
            let device = match req.origin {
                InputOrigin::Device(device) => device,
                origin @ (InputOrigin::LocalUser(_)
                | InputOrigin::Host {}
                | InputOrigin::Session(_)) => {
                    input_origin(tx, agent, origin)?;
                    let uid = match origin {
                        InputOrigin::LocalUser(uid) => Some(uid),
                        _ => None,
                    };
                    let sender: Option<Option<String>> = tx
                        .query_row(
                            "SELECT sender_ref FROM agent_queue_items WHERE id=? AND agent_id=? AND origin_local_uid IS ?3
                               AND origin_host=(?3 IS NULL) AND origin_device_id IS NULL AND target_task_id IS NULL",
                            (req.target.queue_item_id.to_string(), agent.to_string(), uid),
                            |r| r.get(0),
                        )
                        .optional()?;
                    let from = match origin {
                        InputOrigin::Session(from) => Some(from),
                        _ => None,
                    };
                    let queued = sender.is_some_and(|sender| match sender {
                        // It sent itself there, or Sei woke it.
                        Some(sender)
                            if [super::scope::GO, super::talk::WAKES].contains(&&*sender) =>
                        {
                            from.is_none()
                        }
                        Some(sender) => from.is_some() && super::links::sender(&sender) == from,
                        None => from.is_none(),
                    });
                    // shortcut: local inputs carry no Task yet; check its project here once they do.
                    if !queued || req.target.task.is_some() {
                        return Err(StoreError::Forbidden);
                    }
                    return Ok("host".into());
                }
            };
            let member: String = tx.query_row(
                "SELECT d.member_id FROM agent_queue_items q JOIN paired_devices d ON d.id=q.origin_device_id
                 WHERE q.id=? AND q.agent_id=? AND d.id=? AND q.target_task_id IS ?
                   AND (q.sender_ref IS NULL OR q.sender_ref=d.member_id)",
                (req.target.queue_item_id.to_string(),agent.to_string(),device.to_string(),
                    req.target.task.as_ref().map(|t|t.task_id.to_string())), |r|r.get(0)).optional()?.ok_or(StoreError::Forbidden)?;
            let auth = device_authority(tx, device, &member)?;
            auth.may_run(GrantTarget::Agent(agent))?;
            if let Some(task) = &req.target.task {
                let project = auth.agent_project(agent)?;
                if !tx.query_row("SELECT EXISTS(SELECT 1 FROM work_items t
                    JOIN agents a ON a.id=t.bound_agent_id AND a.kind='session'
                    JOIN agents owner ON owner.id=a.parent_agent_id AND owner.kind='bot' AND owner.deleted_at IS NULL AND owner.status<>'archived'
                    JOIN projects p ON p.id=t.project_id AND p.archived_at IS NULL AND p.deleted_at IS NULL
                    WHERE t.id=? AND t.kind='task' AND a.id=? AND t.project_id=?
                      AND t.owner_agent_id=owner.id AND t.goal_id IS a.goal_id
                      AND (t.workspace_id IS NULL OR t.workspace_id=a.workspace_id)
                      AND (owner.project_id=p.id OR EXISTS(SELECT 1 FROM bot_projects bp WHERE bp.bot_id=owner.id AND bp.project_id=p.id)))",
                    (task.task_id.to_string(),agent.to_string(),project.map(|p|p.to_string())),|r|r.get::<_,bool>(0))? {
                    return Err(StoreError::Forbidden);
                }
            }
        }
        return Ok("host".into());
    };
    let auth = device_authority(tx, *id, member_id)?;
    use GrantTarget::{Agent, Space};
    use Permission::*;
    for write in batch {
        match write {
            StorageWrite::Request(op) => auth.require(
                match op.kind {
                    OperationKind::BranchCreated => WorkspaceWrite,
                    OperationKind::GateResolved => GateApprove,
                    OperationKind::TerminalPause
                    | OperationKind::Handoff
                    | OperationKind::RetryDispatch
                    | OperationKind::Dispatch => {
                        return Err(StoreError::Forbidden);
                    }
                },
                Agent(op.expected.agent_id),
            )?,
            StorageWrite::Append { expected, events } => {
                auth.require(WorkspaceWrite, Agent(expected.agent_id))?;
                // Devices submit human input. Only the host can attest a control or provider event.
                if events.iter().any(|e| {
                    e.actor_kind != ActorKind::User
                        || !matches!(e.content, sei_types::event::EventContent::User(_))
                        || e.acts_for_role != TrustRole::Owner
                        || e.is_state_block
                        || e.physical_session_id.is_some()
                        || e.raw_event_id.is_some()
                        || e.subagent_key.is_some()
                }) {
                    return Err(StoreError::Forbidden);
                }
            }
            StorageWrite::Fork {
                expected, child_id, ..
            } => {
                auth.require(WorkspaceWrite, Agent(expected.agent_id))?;
                auth.require(WorkspaceWrite, Agent(*child_id))?;
            }
            StorageWrite::ResolveGate { gate_id, .. } => auth.gate(*gate_id)?,
            StorageWrite::ArchiveWorkspace { workspace_id } => {
                auth.require(WorkspaceManage, auth.workspace(&workspace_id.to_string())?)?
            }
            StorageWrite::RevokeDevice { device_id, .. } => {
                auth.require(AccessManage, Space(auth.space))?;
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM paired_devices WHERE id=?)",
                    [device_id.to_string()],
                    |r| r.get(0),
                )?;
                if !exists {
                    return Err(StoreError::Forbidden);
                }
            }
            StorageWrite::SetDiaryReadGrants {
                reader,
                diary_read_grants,
                ..
            } => {
                auth.require(AccessManage, Agent(*reader))?;
                for old in super::diary::policy(tx, *reader)?.diary_read_grants {
                    if !diary_read_grants.contains(&old) {
                        auth.manage_existing_source(old.source_session_id)?;
                    }
                }
                for grant in diary_read_grants {
                    auth.require(AccessManage, Agent(grant.source_session_id))?;
                    auth.require(WorkspaceRead, Agent(grant.source_session_id))?;
                }
            }
            StorageWrite::ReviewPaused {
                expected,
                item,
                task,
                ..
            } => {
                let agent = expected.agent_id;
                let live:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM agent_queue_items q
                    WHERE q.id=?1 AND q.agent_id=?2 AND q.target_task_id IS ?3
                      AND (?3 IS NULL OR EXISTS(SELECT 1 FROM work_items t WHERE t.id=?3 AND t.kind='task' AND t.bound_agent_id=?2 AND t.project_id=?4)))",
                    (item.to_string(),agent.to_string(),task.map(|t|t.to_string()),auth.agent_project(agent)?.map(|p|p.to_string())),|r|r.get(0))?;
                if !live {
                    return Err(StoreError::Forbidden);
                }
                auth.may_run(GrantTarget::Agent(agent))?;
            }
            StorageWrite::PairDevice(device) => {
                auth.require(AccessManage, Space(auth.space))?;
                if device.member_id != *member_id || device.delegated_by != Some(*id) {
                    return Err(StoreError::Forbidden);
                }
            }
            StorageWrite::RetryDispatch(_)
            | StorageWrite::Dispatch(_)
            | StorageWrite::RenewLease { .. }
            | StorageWrite::SwitchSession(_) => {
                return Err(StoreError::Forbidden);
            }
        }
    }
    Ok(format!("device/{id}/{member_id}"))
}
