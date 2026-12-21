PRAGMA foreign_keys = ON;
PRAGMA secure_delete = ON;

CREATE TABLE hosts (
    id                  TEXT PRIMARY KEY CHECK (id LIKE 'hst_%'),
    name                TEXT NOT NULL,
    kind                TEXT NOT NULL CHECK (kind IN ('local', 'remote_daemon', 'ssh')),
    endpoints_json      TEXT NOT NULL DEFAULT '[]',
    relay_url           TEXT,
    noise_public_key    TEXT,
    signing_public_key  TEXT,
    platform_json       TEXT,
    status              TEXT NOT NULL DEFAULT 'offline' CHECK (status IN ('online', 'offline', 'error')),
    active_transport    TEXT CHECK (active_transport IS NULL OR active_transport IN ('local', 'lan', 'tailscale', 'ssh', 'e2ee_relay')),
    last_seen_at        TEXT,
    created_at          TEXT NOT NULL,
    deleted_at          TEXT
) STRICT;

CREATE TABLE space_state (
    singleton           INTEGER PRIMARY KEY CHECK (singleton = 1),
    space_id            TEXT NOT NULL CHECK (space_id LIKE 'spc_%'),
    space_generation    INTEGER NOT NULL DEFAULT 1 CHECK (space_generation >= 1),
    primary_host_id     TEXT REFERENCES hosts(id) ON DELETE RESTRICT,
    estop_at            TEXT,
    transfer_state      TEXT NOT NULL DEFAULT 'normal' CHECK (transfer_state IN ('normal', 'exporting', 'frozen', 'recovering')),
    updated_at          TEXT NOT NULL
) STRICT;

CREATE TABLE paired_devices (
    id                  TEXT PRIMARY KEY CHECK (id LIKE 'dev_%'),
    host_id             TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    member_id           TEXT NOT NULL,
    label               TEXT NOT NULL,
    device_kind         TEXT NOT NULL CHECK (device_kind IN ('ios', 'android', 'desktop', 'web', 'cli', 'companion', 'worker')),
    noise_public_key    TEXT NOT NULL,
    signing_public_key  TEXT,
    role                TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member', 'observer')),
    scopes_json         TEXT,
    paired_via          TEXT NOT NULL CHECK (paired_via IN ('qr_offer', 'cli_token', 'local_approval')),
    last_transport      TEXT CHECK (last_transport IS NULL OR last_transport IN ('local', 'lan', 'tailscale', 'ssh', 'e2ee_relay')),
    last_seen_at        TEXT,
    created_at          TEXT NOT NULL,
    revoked_at          TEXT,
    revoked_reason      TEXT CHECK (revoked_reason IS NULL OR revoked_reason IN ('lost_device', 'manual_revoke', 'rotated')),
    UNIQUE (host_id, noise_public_key)
) STRICT;

CREATE TABLE projects (
    id                 TEXT PRIMARY KEY CHECK (id LIKE 'prj_%'),
    canonical_key      TEXT NOT NULL UNIQUE,
    kind               TEXT NOT NULL CHECK (kind IN ('git', 'subdir', 'multi_repo', 'folder')),
    title              TEXT NOT NULL,
    default_visibility TEXT NOT NULL DEFAULT 'restricted' CHECK (default_visibility IN ('restricted', 'project_shared')),
    default_isolation  TEXT NOT NULL DEFAULT 'local' CHECK (default_isolation IN ('local', 'worktree')),
    default_model_json TEXT,
    instructions_md    TEXT CHECK (instructions_md IS NULL OR length(instructions_md) <= 16384),
    meta_json          TEXT,
    artifacts_path     TEXT,
    paused_at          TEXT,
    pinned_at          TEXT,
    archived_at        TEXT,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    deleted_at         TEXT
) STRICT;

CREATE TABLE project_hosts (
    id                   TEXT PRIMARY KEY CHECK (id LIKE 'phs_%'),
    project_id           TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    host_id              TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    root_path            TEXT NOT NULL,
    worktree_base_path   TEXT,
    members_json         TEXT,
    setup_state          TEXT NOT NULL DEFAULT 'ready' CHECK (setup_state IN ('ready', 'setting_up', 'error')),
    config_snapshot_json TEXT,
    updated_at           TEXT NOT NULL,
    UNIQUE (project_id, host_id, root_path)
) STRICT;

CREATE TABLE checkouts (
    id               TEXT PRIMARY KEY CHECK (id LIKE 'chk_%'),
    project_host_id  TEXT NOT NULL REFERENCES project_hosts(id) ON DELETE CASCADE,
    kind             TEXT NOT NULL CHECK (kind IN ('local_checkout', 'directory', 'worktree', 'task_folder')),
    root_path        TEXT NOT NULL,
    branch           TEXT,
    base_ref         TEXT,
    is_sei_managed   INTEGER NOT NULL DEFAULT 0 CHECK (is_sei_managed IN (0, 1)),
    repos_json       TEXT,
    created_at       TEXT NOT NULL,
    cleaned_at       TEXT
) STRICT;

CREATE TABLE workspaces (
    id                     TEXT PRIMARY KEY CHECK (id LIKE 'wks_%'),
    project_id             TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    host_id                TEXT NOT NULL REFERENCES hosts(id) ON DELETE RESTRICT,
    checkout_id            TEXT NOT NULL REFERENCES checkouts(id) ON DELETE RESTRICT,
    owner_bot_id           TEXT,
    parent_workspace_id    TEXT REFERENCES workspaces(id) ON DELETE SET NULL,
    title                  TEXT NOT NULL,
    triage_status          TEXT NOT NULL DEFAULT 'active' CHECK (triage_status IN ('active', 'settled', 'archived')),
    snoozed_until          TEXT,
    pinned_at              TEXT,
    auto_archive_on_merge  INTEGER NOT NULL DEFAULT 0 CHECK (auto_archive_on_merge IN (0, 1)),
    created_at             TEXT NOT NULL,
    updated_at             TEXT NOT NULL,
    archived_at            TEXT,
    deleted_at             TEXT
) STRICT;

CREATE TABLE external_links (
    id            TEXT PRIMARY KEY CHECK (id LIKE 'lnk_%'),
    workspace_id  TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    provider      TEXT NOT NULL CHECK (provider IN ('github', 'gitlab', 'gitea', 'linear', 'jira', 'custom')),
    kind          TEXT NOT NULL CHECK (kind IN ('pr', 'mr', 'issue', 'doc')),
    external_id   TEXT NOT NULL,
    url           TEXT NOT NULL,
    title         TEXT,
    state         TEXT CHECK (state IS NULL OR state IN ('open', 'draft', 'merged', 'closed')),
    pr_auto_fix   INTEGER NOT NULL DEFAULT 0 CHECK (pr_auto_fix IN (0, 1)),
    meta_json     TEXT,
    updated_at    TEXT NOT NULL,
    UNIQUE (workspace_id, provider, kind, external_id)
) STRICT;

CREATE TABLE segments (
    segment_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    segment_uuid  TEXT NOT NULL UNIQUE,
    parent_id     INTEGER REFERENCES segments(segment_id) ON DELETE RESTRICT,
    base_seq      INTEGER NOT NULL DEFAULT 0 CHECK (base_seq >= 0),
    created_at    TEXT NOT NULL
) STRICT;

CREATE TABLE segment_paths (
    segment_id  INTEGER NOT NULL REFERENCES segments(segment_id) ON DELETE RESTRICT,
    member_id   INTEGER NOT NULL REFERENCES segments(segment_id) ON DELETE RESTRICT,
    end_seq     INTEGER,
    PRIMARY KEY (segment_id, member_id)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER trg_segments_no_update BEFORE UPDATE ON segments
BEGIN
    SELECT RAISE(ABORT, 'segments rows are immutable');
END;

CREATE TRIGGER trg_segments_no_delete BEFORE DELETE ON segments
BEGIN
    SELECT RAISE(ABORT, 'segments rows are never deleted');
END;

CREATE TRIGGER trg_segment_paths_no_update BEFORE UPDATE ON segment_paths
BEGIN
    SELECT RAISE(ABORT, 'segment_paths rows are immutable');
END;

CREATE TRIGGER trg_segment_paths_no_delete BEFORE DELETE ON segment_paths
BEGIN
    SELECT RAISE(ABORT, 'segment_paths rows are never deleted');
END;

CREATE TABLE agents (
    id                         TEXT PRIMARY KEY CHECK (id LIKE 'agt_%'),
    kind                       TEXT NOT NULL CHECK (kind IN ('session', 'bot')),
    workspace_id               TEXT REFERENCES workspaces(id) ON DELETE RESTRICT,
    project_id                 TEXT REFERENCES projects(id) ON DELETE RESTRICT,
    bot_role                   TEXT CHECK (bot_role IS NULL OR bot_role IN ('space_coordinator', 'project_coordinator', 'specialist')),
    goal_id                    TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    head_segment_id            INTEGER NOT NULL UNIQUE REFERENCES segments(segment_id) ON DELETE RESTRICT,
    path_version               INTEGER NOT NULL DEFAULT 0 CHECK (path_version >= 0),
    execution_host_id          TEXT REFERENCES hosts(id) ON DELETE SET NULL,
    checkout_id                TEXT REFERENCES checkouts(id) ON DELETE RESTRICT,
    parent_agent_id            TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    fork_from_agent_id         TEXT REFERENCES agents(id) ON DELETE SET NULL,
    fork_at_seq                INTEGER,
    linked_agent_ids_json      TEXT,
    write_scope_globs_json     TEXT,
    slug                       TEXT UNIQUE,
    title                      TEXT NOT NULL,
    status                     TEXT NOT NULL DEFAULT 'idle' CHECK (status IN ('idle', 'running', 'waiting_gate', 'paused', 'error', 'archived')),
    active_physical_session_id TEXT,
    context_reset_seq          INTEGER NOT NULL DEFAULT 0 CHECK (context_reset_seq = 0 OR (kind = 'bot' AND context_reset_seq > 0)),
    model_config_json          TEXT NOT NULL,
    home_path                  TEXT,
    persona_json               TEXT,
    policy_json                TEXT,
    diary_mirror_enabled       INTEGER NOT NULL DEFAULT 0 CHECK (diary_mirror_enabled IN (0, 1)),
    requires_attention         INTEGER NOT NULL DEFAULT 0 CHECK (requires_attention IN (0, 1)),
    created_at                 TEXT NOT NULL,
    updated_at                 TEXT NOT NULL,
    deleted_at                 TEXT,
    CHECK (kind = 'bot' OR (workspace_id IS NOT NULL AND bot_role IS NULL AND parent_agent_id IS NOT NULL)),
    CHECK (bot_role IS NULL OR (kind = 'bot' AND parent_agent_id IS NULL)),
    CHECK (bot_role <> 'space_coordinator' OR (project_id IS NULL AND slug = 'sei' AND title = 'Sei' AND deleted_at IS NULL AND status <> 'archived')),
    CHECK (bot_role <> 'project_coordinator' OR project_id IS NOT NULL),
    CHECK (bot_role <> 'specialist' OR project_id IS NULL)
) STRICT;

CREATE TRIGGER trg_agents_session_parent_bot_ins BEFORE INSERT ON agents
WHEN NEW.kind = 'session' AND NOT EXISTS (SELECT 1 FROM agents b WHERE b.id = NEW.parent_agent_id AND b.kind = 'bot')
BEGIN
    SELECT RAISE(ABORT, 'persisted Session must belong to a Bot via parent_agent_id');
END;

CREATE TRIGGER trg_agents_session_parent_bot_upd BEFORE UPDATE OF parent_agent_id ON agents
WHEN NEW.kind = 'session' AND NOT EXISTS (SELECT 1 FROM agents b WHERE b.id = NEW.parent_agent_id AND b.kind = 'bot')
BEGIN
    SELECT RAISE(ABORT, 'persisted Session must belong to a Bot via parent_agent_id');
END;

CREATE TRIGGER trg_agents_project_coord_active_guard BEFORE UPDATE OF status, deleted_at, project_id, bot_role ON agents
WHEN OLD.bot_role = 'project_coordinator'
 AND (NEW.bot_role IS NOT 'project_coordinator' OR NEW.project_id IS NOT OLD.project_id
      OR ((NEW.status = 'archived' OR NEW.deleted_at IS NOT NULL)
          AND EXISTS (SELECT 1 FROM projects p WHERE p.id = OLD.project_id AND p.archived_at IS NULL AND p.deleted_at IS NULL)))
BEGIN
    SELECT RAISE(ABORT, 'active Project must retain its non-archived project_coordinator');
END;

CREATE TRIGGER trg_agents_coord_no_delete BEFORE DELETE ON agents
WHEN OLD.bot_role = 'space_coordinator'
  OR (OLD.bot_role = 'project_coordinator'
      AND EXISTS (SELECT 1 FROM projects p WHERE p.id = OLD.project_id AND p.archived_at IS NULL AND p.deleted_at IS NULL))
BEGIN
    SELECT RAISE(ABORT, 'space_coordinator and active Project project_coordinator cannot be deleted');
END;

CREATE TABLE bot_projects (
    bot_id      TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    project_id  TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (bot_id, project_id)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER trg_bot_projects_specialist_ins BEFORE INSERT ON bot_projects
WHEN NOT EXISTS (SELECT 1 FROM agents a WHERE a.id = NEW.bot_id AND a.kind = 'bot' AND a.bot_role = 'specialist')
BEGIN
    SELECT RAISE(ABORT, 'bot_projects.bot_id must reference a specialist Bot');
END;

CREATE TRIGGER trg_bot_projects_specialist_upd BEFORE UPDATE OF bot_id ON bot_projects
WHEN NOT EXISTS (SELECT 1 FROM agents a WHERE a.id = NEW.bot_id AND a.kind = 'bot' AND a.bot_role = 'specialist')
BEGIN
    SELECT RAISE(ABORT, 'bot_projects.bot_id must reference a specialist Bot');
END;

CREATE TRIGGER trg_agents_goal_id_immutable BEFORE UPDATE OF goal_id ON agents
WHEN OLD.kind = 'session' AND OLD.goal_id IS NOT NULL AND NEW.goal_id IS NOT OLD.goal_id
BEGIN
    SELECT RAISE(ABORT, 'agents.goal_id is immutable once set for a Session');
END;

CREATE TRIGGER trg_agents_kind_immutable BEFORE UPDATE OF kind, head_segment_id, path_version ON agents
BEGIN
    SELECT RAISE(ABORT, 'agents.kind is immutable') WHERE NEW.kind IS NOT OLD.kind;
    SELECT RAISE(ABORT, 'invalid path version')
      WHERE NEW.path_version <> OLD.path_version + (NEW.head_segment_id <> OLD.head_segment_id);
END;

CREATE TRIGGER trg_agents_goal_id_kind_ins BEFORE INSERT ON agents
WHEN NEW.goal_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM work_items g WHERE g.id = NEW.goal_id AND g.kind = 'goal')
BEGIN
    SELECT RAISE(ABORT, 'agents.goal_id must reference a work_item with kind = goal');
END;

CREATE TRIGGER trg_agents_goal_id_kind_upd BEFORE UPDATE OF goal_id ON agents
WHEN NEW.goal_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM work_items g WHERE g.id = NEW.goal_id AND g.kind = 'goal')
BEGIN
    SELECT RAISE(ABORT, 'agents.goal_id must reference a work_item with kind = goal');
END;

CREATE TABLE physical_sessions (
    id                 TEXT PRIMARY KEY CHECK (id LIKE 'psn_%'),
    agent_id           TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    ordinal            INTEGER NOT NULL,
    provider           TEXT NOT NULL,
    model              TEXT,
    account_ref        TEXT,
    host_id            TEXT REFERENCES hosts(id) ON DELETE RESTRICT,
    native_session_id  TEXT,
    native_thread_id   TEXT,
    handoff_strategy   TEXT CHECK (handoff_strategy IS NULL OR handoff_strategy IN ('none', 'full_recent_budget', 'checkpoint_fork', 'daily_rollover', 'delta_since_last_seen', 'native_import')),
    handoff_summary    TEXT,
    status             TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('delivering', 'active', 'expired', 'closed', 'failed')),
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL,
    UNIQUE (agent_id, ordinal)
) STRICT;

CREATE TABLE timeline_events (
    seq                   INTEGER PRIMARY KEY AUTOINCREMENT,
    id                    TEXT NOT NULL UNIQUE CHECK (id LIKE 'evt_%'),
    schema_version        INTEGER NOT NULL DEFAULT 1,
    segment_id            INTEGER NOT NULL REFERENCES segments(segment_id) ON DELETE RESTRICT,
    stream_seq            INTEGER NOT NULL CHECK (stream_seq > 0),
    batch_end_stream_seq  INTEGER NOT NULL CHECK (batch_end_stream_seq >= stream_seq),
    agent_id              TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    channel               TEXT NOT NULL CONSTRAINT ck_timeline_channel CHECK (channel IN (
        'sei_ui', 'cli', 'slack', 'telegram', 'discord', 'lark',
        'github', 'linear', 'email', 'webhook', 'task', 'subagent', 'acp', 'mcp'
    )),
    subagent_key          TEXT,
    acts_for_role         TEXT NOT NULL CONSTRAINT ck_timeline_acts_for_role CHECK (acts_for_role IN ('owner', 'member', 'unknown')),
    turn_id               TEXT,
    causation_event_id    TEXT,
    trace_id              TEXT,
    physical_session_id   TEXT REFERENCES physical_sessions(id) ON DELETE RESTRICT,
    raw_event_id          TEXT,
    actor_kind            TEXT NOT NULL CONSTRAINT ck_timeline_actor_kind CHECK (actor_kind IN ('user', 'agent', 'bot', 'tool', 'system', 'external')),
    kind                  TEXT NOT NULL,
    is_state_block        INTEGER NOT NULL DEFAULT 0 CHECK (is_state_block IN (0, 1)),
    payload_json          TEXT NOT NULL,
    codec                 INTEGER NOT NULL DEFAULT 0 CHECK (codec >= 0),
    content_sha256        TEXT NOT NULL,
    occurred_at           TEXT NOT NULL,
    batch_request_sha256 BLOB CHECK (batch_request_sha256 IS NULL OR length(batch_request_sha256)=32),
    UNIQUE (segment_id, stream_seq),
    CONSTRAINT ck_timeline_subagent_key CHECK (
        (channel <> 'subagent' AND subagent_key IS NULL)
        OR (channel = 'subagent' AND subagent_key IS NOT NULL AND length(subagent_key) > 0)
    ),
    CHECK (codec <> 254 OR payload_json = '{}')
) STRICT;

CREATE VIEW agent_events AS
SELECT
    a.id AS agent_id,
    e.agent_id AS writer_agent_id,
    e.seq,
    e.id,
    e.schema_version,
    e.segment_id,
    e.stream_seq,
    e.batch_end_stream_seq,
    e.channel,
    e.subagent_key,
    e.acts_for_role,
    e.turn_id,
    e.causation_event_id,
    e.trace_id,
    e.physical_session_id,
    e.raw_event_id,
    e.actor_kind,
    e.kind,
    e.is_state_block,
    e.payload_json,
    e.codec,
    e.content_sha256,
    e.occurred_at
FROM agents a
JOIN segment_paths sp ON sp.segment_id = a.head_segment_id
JOIN timeline_events e ON e.segment_id = sp.member_id
WHERE sp.end_seq IS NULL OR e.stream_seq <= sp.end_seq;

CREATE TRIGGER trg_timeline_events_no_update BEFORE UPDATE ON timeline_events
WHEN NEW.seq IS NOT OLD.seq OR NEW.id IS NOT OLD.id OR NEW.schema_version IS NOT OLD.schema_version
  OR NEW.segment_id IS NOT OLD.segment_id OR NEW.stream_seq IS NOT OLD.stream_seq
  OR NEW.batch_end_stream_seq IS NOT OLD.batch_end_stream_seq
  OR NEW.agent_id IS NOT OLD.agent_id OR NEW.channel IS NOT OLD.channel
  OR NEW.subagent_key IS NOT OLD.subagent_key OR NEW.acts_for_role IS NOT OLD.acts_for_role
  OR NEW.turn_id IS NOT OLD.turn_id OR NEW.causation_event_id IS NOT OLD.causation_event_id
  OR NEW.trace_id IS NOT OLD.trace_id
  OR NEW.physical_session_id IS NOT OLD.physical_session_id OR NEW.raw_event_id IS NOT OLD.raw_event_id
  OR NEW.actor_kind IS NOT OLD.actor_kind OR NEW.kind IS NOT OLD.kind
  OR NEW.is_state_block IS NOT OLD.is_state_block OR NEW.content_sha256 IS NOT OLD.content_sha256
  OR NEW.batch_request_sha256 IS NOT OLD.batch_request_sha256
  OR NEW.occurred_at IS NOT OLD.occurred_at
  OR NOT (OLD.codec <> 254 AND NEW.codec = 254 AND NEW.payload_json = '{}')
BEGIN
    SELECT RAISE(ABORT, 'timeline_events envelope is immutable');
END;

CREATE TRIGGER trg_timeline_events_no_delete BEFORE DELETE ON timeline_events
BEGIN
    SELECT RAISE(ABORT, 'timeline_events rows are never deleted');
END;

CREATE TABLE checkpoints (
    id                    TEXT PRIMARY KEY CHECK (id LIKE 'cpk_%'),
    workspace_id          TEXT NOT NULL REFERENCES workspaces(id) ON DELETE RESTRICT,
    agent_id              TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    turn_id               TEXT,
    parent_checkpoint_id  TEXT REFERENCES checkpoints(id) ON DELETE SET NULL,
    ordinal               INTEGER NOT NULL,
    kind                  TEXT NOT NULL CHECK (kind IN ('baseline', 'turn_end', 'pre_rollback', 'manual')),
    refs_json             TEXT NOT NULL,
    status                TEXT NOT NULL DEFAULT 'ready' CHECK (status IN ('ready', 'stale', 'missing')),
    captured_at           TEXT NOT NULL,
    UNIQUE (workspace_id, agent_id, ordinal)
) STRICT;

CREATE TABLE gates (
    id                 TEXT PRIMARY KEY CHECK (id LIKE 'gat_%'),
    workspace_id       TEXT REFERENCES workspaces(id) ON DELETE SET NULL,
    work_item_id       TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    agent_id           TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    kind               TEXT NOT NULL CHECK (kind IN ('permission', 'approval', 'question')),
    triggered_by_role  TEXT NOT NULL CHECK (triggered_by_role IN ('owner', 'member', 'unknown')),
    title              TEXT NOT NULL,
    payload_json       TEXT NOT NULL,
    status             TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'denied', 'expired', 'cancelled')),
    resolution_json    TEXT,
    created_at         TEXT NOT NULL,
    resolved_at        TEXT,
    CHECK (work_item_id IS NOT NULL OR agent_id IS NOT NULL)
) STRICT;

CREATE TABLE work_items (
    id                      TEXT PRIMARY KEY CHECK (id LIKE 'wrk_%'),
    kind                    TEXT NOT NULL CHECK (kind IN ('task', 'goal')),
    parent_id               TEXT REFERENCES work_items(id) ON DELETE SET NULL,
    goal_id                 TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    origin_role             TEXT NOT NULL CHECK (origin_role IN ('owner', 'member', 'unknown')),
    work_fingerprint        TEXT,
    revision                INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
    lifecycle               TEXT NOT NULL DEFAULT 'open' CHECK (lifecycle IN ('open', 'completing', 'completed', 'parked', 'archived')),
    plan_status             TEXT NOT NULL DEFAULT 'ready' CHECK (plan_status IN ('draft', 'ready', 'needs_input', 'rejected')),
    blocked_by              TEXT,
    owner_agent_id          TEXT REFERENCES agents(id) ON DELETE SET NULL,
    active_agent_id         TEXT REFERENCES agents(id) ON DELETE SET NULL,
    return_to_work_item_id  TEXT REFERENCES work_items(id) ON DELETE SET NULL,
    project_id              TEXT REFERENCES projects(id) ON DELETE RESTRICT,
    workspace_id            TEXT REFERENCES workspaces(id) ON DELETE SET NULL,
    checkout_id             TEXT REFERENCES checkouts(id) ON DELETE SET NULL,
    write_scope_globs_json  TEXT,
    trigger_kind            TEXT NOT NULL DEFAULT 'none' CHECK (trigger_kind IN ('none', 'cron', 'interval', 'once', 'email', 'pr', 'ci', 'webhook')),
    next_run_at             TEXT,
    event_match_key         TEXT,
    has_triggered_wait      INTEGER NOT NULL DEFAULT 0 CHECK (has_triggered_wait IN (0, 1)),
    snooze_until            TEXT,
    title                   TEXT NOT NULL,
    objective_md            TEXT,
    done_when_md            TEXT,
    plan_artifact_json      TEXT,
    todo_snapshot_json      TEXT,
    work_refs_json          TEXT,
    outcome_kind            TEXT CHECK (outcome_kind IS NULL OR outcome_kind IN ('answer', 'proposal', 'implementation', 'partial', 'blocked')),
    visibility              TEXT NOT NULL DEFAULT 'restricted' CHECK (visibility IN ('restricted', 'project_shared')),
    result_summary          TEXT,
    result_report_md        TEXT,
    artifacts_json          TEXT,
    trigger_config_json     TEXT,
    budget_json             TEXT,
    verifier_json           TEXT,
    due_at                  TEXT,
    last_progress_at        TEXT,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    CHECK (kind <> 'goal' OR goal_id IS NULL),
    CHECK (kind <> 'goal' OR parent_id IS NULL),
    CHECK (kind <> 'goal' OR (trigger_kind = 'none' AND next_run_at IS NULL AND event_match_key IS NULL AND has_triggered_wait = 0 AND trigger_config_json IS NULL)),
    CHECK (parent_id IS NULL OR parent_id <> id),
    CHECK (goal_id IS NULL OR goal_id <> id)
) STRICT;

CREATE TRIGGER trg_work_items_no_delete BEFORE DELETE ON work_items
BEGIN
    SELECT RAISE(ABORT, 'work_items rows are never physically deleted; archive or update lifecycle/plan_status instead');
END;

CREATE TRIGGER trg_work_items_goal_graph_ins BEFORE INSERT ON work_items
WHEN (NEW.parent_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM work_items p WHERE p.id = NEW.parent_id AND p.kind = 'task'))
  OR (NEW.goal_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM work_items g WHERE g.id = NEW.goal_id AND g.kind = 'goal'))
  OR (NEW.parent_id IS NOT NULL AND NEW.goal_id IS NOT (SELECT p.goal_id FROM work_items p WHERE p.id = NEW.parent_id))
  OR (NEW.parent_id IS NOT NULL AND
      (CASE NEW.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END) <
      (SELECT CASE p.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END FROM work_items p WHERE p.id = NEW.parent_id))
BEGIN
    SELECT RAISE(ABORT, 'work_items parent_id/goal_id/origin_role invariant violated');
END;

CREATE TRIGGER trg_work_items_goal_graph_upd BEFORE UPDATE OF parent_id, goal_id, kind ON work_items
BEGIN
    SELECT CASE
        WHEN (NEW.parent_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM work_items p WHERE p.id = NEW.parent_id AND p.kind = 'task'))
          OR (NEW.goal_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM work_items g WHERE g.id = NEW.goal_id AND g.kind = 'goal'))
          OR NEW.kind IS NOT OLD.kind
          OR (NEW.parent_id IS NOT NULL AND NEW.goal_id IS NOT (SELECT p.goal_id FROM work_items p WHERE p.id = NEW.parent_id))
          OR (NEW.parent_id IS NOT NULL AND
              (CASE NEW.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END) <
              (SELECT CASE p.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END FROM work_items p WHERE p.id = NEW.parent_id))
          OR (NEW.goal_id IS NOT OLD.goal_id AND EXISTS (SELECT 1 FROM work_items c WHERE c.parent_id = NEW.id))
          OR (NEW.parent_id IS NOT NULL AND EXISTS (
                WITH RECURSIVE anc(id) AS (
                    SELECT NEW.parent_id
                    UNION
                    SELECT w.parent_id FROM work_items w JOIN anc ON w.id = anc.id WHERE w.parent_id IS NOT NULL
                )
                SELECT 1 FROM anc WHERE id = NEW.id
             ))
        THEN RAISE(ABORT, 'work_items goal/parent decomposition invariant violated')
    END;
END;

CREATE TRIGGER trg_work_items_origin_role_immutable BEFORE UPDATE OF origin_role ON work_items
WHEN NEW.origin_role IS NOT OLD.origin_role
BEGIN
    SELECT RAISE(ABORT, 'work_items.origin_role is immutable once set');
END;

CREATE TABLE workspace_surfaces (
    id               TEXT PRIMARY KEY CHECK (id LIKE 'srf_%'),
    workspace_id     TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    kind             TEXT NOT NULL CHECK (kind IN ('terminal', 'files', 'diff', 'preview')),
    name             TEXT NOT NULL,
    cwd              TEXT,
    port             INTEGER,
    preview_url      TEXT,
    stop_on_settle   INTEGER NOT NULL DEFAULT 0 CHECK (stop_on_settle IN (0, 1)),
    meta_json        TEXT,
    created_at       TEXT NOT NULL
) STRICT;

CREATE TABLE agent_queue_items (
    id                    TEXT PRIMARY KEY CHECK (id LIKE 'que_%'),
    agent_id              TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    position              INTEGER NOT NULL,
    urgency               TEXT NOT NULL DEFAULT 'queued' CHECK (urgency IN ('queued', 'steer', 'interrupt')),
    channel               TEXT NOT NULL DEFAULT 'sei_ui',
    sender_ref            TEXT,
    input_event_id        TEXT CHECK (input_event_id IS NULL OR input_event_id LIKE 'evt_%'),
    origin_device_id      TEXT REFERENCES paired_devices(id) ON DELETE SET NULL,
    content               TEXT,
    target_task_id        TEXT,
    model_config_json     TEXT,
    provider_switch_json  TEXT,
    status                TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'paused', 'dispatched', 'recalled', 'cancelled')),
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL
) STRICT;

CREATE TABLE rpc_idempotency_receipts (
    seq              INTEGER PRIMARY KEY AUTOINCREMENT,
    kind             TEXT NOT NULL DEFAULT 'rpc' CHECK (kind IN ('rpc', 'webhook_replay', 'purge_outbox', 'run_lifetime', 'task_submit')),
    caller_key       TEXT NOT NULL,
    idempotency_key  TEXT NOT NULL,
    method           TEXT NOT NULL,
    payload_sha256   TEXT NOT NULL,
    state            TEXT NOT NULL CHECK (state IN ('pending', 'completed')),
    response_json    TEXT,
    expires_at       TEXT,
    CHECK ((kind IN ('run_lifetime', 'task_submit', 'purge_outbox')) = (expires_at IS NULL)),
    UNIQUE (kind, caller_key, idempotency_key)
) STRICT;

CREATE INDEX idx_paired_devices_host_active ON paired_devices(host_id, revoked_at);
CREATE INDEX idx_workspaces_triage ON workspaces(triage_status, snoozed_until);
CREATE INDEX idx_workspaces_checkout ON workspaces(checkout_id, archived_at);
CREATE INDEX idx_agents_workspace_kind ON agents(workspace_id, kind, status);
CREATE INDEX idx_bot_projects_project ON bot_projects(project_id, bot_id);
CREATE INDEX idx_physical_sessions_agent ON physical_sessions(agent_id, provider, ordinal DESC);
CREATE INDEX idx_gates_pending ON gates(status, agent_id);
CREATE INDEX idx_work_items_owner ON work_items(owner_agent_id, lifecycle);
CREATE INDEX idx_queue_agent_order ON agent_queue_items(agent_id, status, position);
CREATE INDEX idx_rpc_idempotency_expires ON rpc_idempotency_receipts(expires_at);

CREATE INDEX idx_timeline_root_events ON timeline_events(segment_id, stream_seq) WHERE subagent_key IS NULL;
CREATE INDEX idx_timeline_subagent_events ON timeline_events(segment_id, subagent_key, stream_seq) WHERE subagent_key IS NOT NULL;
CREATE INDEX idx_timeline_state_blocks ON timeline_events(segment_id, stream_seq) WHERE is_state_block = 1;
CREATE INDEX idx_timeline_milestones ON timeline_events(segment_id, stream_seq) WHERE kind IN ('compaction', 'checkpoint', 'handoff', 'context.reset');

CREATE INDEX idx_timeline_confirmed ON timeline_events(physical_session_id, segment_id, stream_seq)
    WHERE subagent_key IS NULL AND kind = 'native.confirmed';
CREATE INDEX idx_timeline_handoffs ON timeline_events(physical_session_id, segment_id, stream_seq)
    WHERE subagent_key IS NULL AND kind = 'handoff';
CREATE INDEX idx_timeline_raw_event ON timeline_events(raw_event_id, physical_session_id) WHERE raw_event_id IS NOT NULL;
CREATE INDEX idx_work_items_next_run ON work_items(next_run_at) WHERE lifecycle = 'open' AND next_run_at IS NOT NULL;
CREATE INDEX idx_work_items_event ON work_items(trigger_kind, event_match_key) WHERE lifecycle = 'open' AND event_match_key IS NOT NULL;
CREATE INDEX idx_work_items_parent ON work_items(parent_id) WHERE parent_id IS NOT NULL;
CREATE INDEX idx_work_items_goal ON work_items(goal_id) WHERE goal_id IS NOT NULL;
CREATE UNIQUE INDEX idx_agents_space_coordinator ON agents(bot_role) WHERE bot_role = 'space_coordinator';
CREATE UNIQUE INDEX idx_agents_project_coordinator ON agents(project_id) WHERE bot_role = 'project_coordinator';
CREATE INDEX idx_gates_work_item_pending ON gates(status, work_item_id) WHERE work_item_id IS NOT NULL;
CREATE INDEX idx_work_items_fingerprint ON work_items(goal_id, work_fingerprint) WHERE work_fingerprint IS NOT NULL;
