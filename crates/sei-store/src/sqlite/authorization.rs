use super::{Result, StoreError};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, GateId, ProjectId, SpaceId},
    schema::{ActorKind, DeviceGrant, GrantTarget, Permission, TrustRole},
    store::{OperationKind, StorageWrite, StoreCaller},
};

struct Authority<'a> {
    db: &'a Connection,
    space: SpaceId,
    grants: Vec<DeviceGrant>,
}

impl Authority<'_> {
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

    fn require(&self, permission: Permission, target: GrantTarget) -> Result<()> {
        let project = self.current_project(target)?;
        if self.grants.iter().any(|grant| {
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

    // A Space manager or a direct Agent manager can remove a stale grant even after deletion.
    fn manage_existing_source(&self, source: AgentId) -> Result<()> {
        if self.grants.iter().any(|grant| {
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

    fn gate(&self, id: GateId) -> Result<()> {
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

fn authority(db: &Connection, grants: Vec<DeviceGrant>) -> Result<Authority<'_>> {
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
        grants,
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

fn device_authority<'a>(
    tx: &'a Connection,
    id: sei_types::id::DeviceId,
    member_id: &str,
) -> Result<Authority<'a>> {
    let (role, scopes, revoked): (String, Option<String>, Option<String>) = tx
        .query_row(
            "SELECT role,scopes_json,revoked_at FROM paired_devices WHERE id=? AND member_id=?",
            (id.to_string(), member_id),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(StoreError::Forbidden)?;
    if revoked.is_some() {
        return Err(StoreError::Revoked);
    }
    if role != "owner" {
        return Err(StoreError::Forbidden);
    }
    check_owner(tx, member_id)?;
    let grants = serde_json::from_str(scopes.as_deref().ok_or(StoreError::Forbidden)?)
        .map_err(|_| StoreError::Forbidden)?;
    authority(tx, grants)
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
        if batch
            .iter()
            .any(|w| matches!(w, StorageWrite::SetDiaryReadGrants { .. }))
        {
            return Err(StoreError::Forbidden);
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
                    OperationKind::Handoff => return Err(StoreError::Forbidden),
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
            StorageWrite::PairDevice(device) => {
                auth.require(AccessManage, Space(auth.space))?;
                if device.member_id != *member_id {
                    return Err(StoreError::Forbidden);
                }
                for grant in &device.scopes_json {
                    auth.require(grant.permission, grant.target)?;
                }
            }
            StorageWrite::RenewLease { .. } | StorageWrite::SwitchSession(_) => {
                return Err(StoreError::Forbidden);
            }
        }
    }
    Ok(format!("device/{id}/{member_id}"))
}
