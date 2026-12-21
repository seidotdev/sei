ALTER TABLE agents ADD COLUMN diary_read_grants_json TEXT
    CHECK (diary_read_grants_json IS NULL OR
           (kind = 'bot' AND json_valid(diary_read_grants_json) AND json_type(diary_read_grants_json) = 'object'
            AND json_type(diary_read_grants_json, '$.revision') IS 'integer'
            AND json_extract(diary_read_grants_json, '$.revision') > 0
            AND json_type(diary_read_grants_json, '$.diaryReadGrants') IS 'array'));

CREATE INDEX idx_queue_input_event ON agent_queue_items(input_event_id) WHERE input_event_id IS NOT NULL;

ALTER TABLE work_items ADD COLUMN bound_agent_id TEXT REFERENCES agents(id) ON DELETE RESTRICT;
ALTER TABLE work_items ADD COLUMN context_reset_seq INTEGER NOT NULL DEFAULT 0
    CHECK (context_reset_seq = 0 OR (context_reset_seq > 0 AND kind = 'task' AND bound_agent_id IS NOT NULL));
CREATE TRIGGER trg_work_items_binding_immutable BEFORE UPDATE OF bound_agent_id ON work_items
WHEN OLD.bound_agent_id IS NOT NULL AND NEW.bound_agent_id IS NOT OLD.bound_agent_id
BEGIN
    SELECT RAISE(ABORT, 'work_items.bound_agent_id is immutable once set');
END;

ALTER TABLE work_items ADD COLUMN notify_on_done INTEGER NOT NULL DEFAULT 0
    CHECK (notify_on_done IN (0, 1));

ALTER TABLE work_items ADD COLUMN estop_at TEXT;

ALTER TABLE work_items ADD COLUMN execution_mode TEXT NOT NULL DEFAULT 'deliver'
    CHECK (execution_mode IN ('deliver', 'ephemeral_session', 'wake_bot'));

ALTER TABLE work_items ADD COLUMN held_by_member_id TEXT;

ALTER TABLE agents ADD COLUMN session_goal_key TEXT GENERATED ALWAYS AS (
    CASE WHEN kind = 'session' THEN json_array(id, goal_id) END
) VIRTUAL;
CREATE UNIQUE INDEX idx_agents_session_goal_key ON agents(session_goal_key);
ALTER TABLE work_items ADD COLUMN bound_goal_key TEXT GENERATED ALWAYS AS (
    CASE WHEN bound_agent_id IS NOT NULL THEN json_array(bound_agent_id, goal_id) END
) VIRTUAL REFERENCES agents(session_goal_key) DEFERRABLE INITIALLY DEFERRED;
CREATE INDEX idx_work_items_bound_goal ON work_items(bound_goal_key) WHERE bound_goal_key IS NOT NULL;


CREATE TRIGGER trg_work_items_binding_same_goal_ins BEFORE INSERT ON work_items
WHEN NEW.bound_agent_id IS NOT NULL
  AND (NEW.kind <> 'task' OR EXISTS (SELECT 1 FROM agents a WHERE a.id = NEW.bound_agent_id
      AND (a.kind <> 'session' OR a.goal_id IS NOT NEW.goal_id)))
BEGIN
    SELECT RAISE(ABORT, 'executor must be a Session of the same Goal');
END;
CREATE TRIGGER trg_work_items_binding_same_goal_upd BEFORE UPDATE OF bound_agent_id ON work_items
WHEN NEW.bound_agent_id IS NOT NULL
  AND (NEW.kind <> 'task' OR EXISTS (SELECT 1 FROM agents a WHERE a.id = NEW.bound_agent_id
      AND (a.kind <> 'session' OR a.goal_id IS NOT NEW.goal_id)))
BEGIN
    SELECT RAISE(ABORT, 'executor must be a Session of the same Goal');
END;

CREATE TABLE runs (
    id                        TEXT PRIMARY KEY CHECK (id LIKE 'run_%'),
    task_id                   TEXT NOT NULL REFERENCES work_items(id) ON DELETE RESTRICT,
    task_revision             INTEGER NOT NULL CHECK (task_revision >= 1),
    definition_snapshot_json  TEXT NOT NULL,
    dispatch_batch_id         TEXT,
    parent_run_id             TEXT REFERENCES runs(id) ON DELETE SET NULL,
    trigger_key               TEXT NOT NULL,
    agent_id                  TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    initiator_member_id       TEXT NOT NULL,
    attempt_no                INTEGER NOT NULL DEFAULT 1 CHECK (attempt_no >= 1),
    generation                INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1),
    outcome                   TEXT CHECK (outcome IS NULL OR outcome IN ('completed', 'failed', 'faulted', 'cancelled', 'skipped')),
    input_sha256              TEXT NOT NULL,
    budget_json               TEXT,
    scheduled_at              TEXT,
    admitted_at               TEXT NOT NULL,
    ended_at                  TEXT,
    UNIQUE (task_id, trigger_key)
) STRICT;
CREATE UNIQUE INDEX idx_runs_task_open ON runs(task_id) WHERE outcome IS NULL;
CREATE INDEX idx_runs_dispatch_batch ON runs(dispatch_batch_id) WHERE dispatch_batch_id IS NOT NULL;

CREATE TABLE run_attempts (
    run_id               TEXT NOT NULL REFERENCES runs(id) ON DELETE RESTRICT,
    attempt_no           INTEGER NOT NULL CHECK (attempt_no >= 1),
    physical_session_id  TEXT REFERENCES physical_sessions(id) ON DELETE SET NULL,
    execution_host_id    TEXT REFERENCES hosts(id) ON DELETE SET NULL,
    generation           INTEGER NOT NULL CHECK (generation >= 1),
    reason               TEXT NOT NULL CHECK (reason IN ('first', 'retry', 'context_reset', 'worker_replaced', 'host_restarted')),
    started_at           TEXT NOT NULL,
    ended_at             TEXT,
    PRIMARY KEY (run_id, attempt_no)
) STRICT;

CREATE TABLE run_steps (
    run_id             TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    step_name          TEXT NOT NULL,
    parent_step_name   TEXT,
    kind               TEXT NOT NULL CHECK (kind IN ('agent_turn', 'verify', 'wait', 'child_run', 'cleanup')),
    phase              TEXT NOT NULL CHECK (phase IN ('pending', 'running', 'waiting', 'sleeping', 'held', 'completing', 'completed', 'failed', 'faulted', 'cancelled', 'skipped')),
    lease_owner        TEXT,
    lease_expires_at   TEXT,
    fencing_token      INTEGER NOT NULL DEFAULT 0,
    background         INTEGER NOT NULL DEFAULT 0 CHECK (background IN (0, 1)),
    attempts           INTEGER NOT NULL DEFAULT 0,
    max_attempts       INTEGER NOT NULL DEFAULT 3,
    restart_count      INTEGER NOT NULL DEFAULT 0,
    restart_limit      INTEGER NOT NULL DEFAULT 5,
    mark_count         INTEGER NOT NULL DEFAULT 0,
    agent_id           TEXT REFERENCES agents(id) ON DELETE SET NULL,
    turn_id            TEXT,
    trace_id           TEXT,
    next_wake_at       TEXT,
    watch_json         TEXT,
    woke_json          TEXT,
    result_json        TEXT,
    state_schema_version INTEGER NOT NULL DEFAULT 1,
    state_json         TEXT,
    started_at         TEXT,
    ended_at           TEXT,
    PRIMARY KEY (run_id, step_name)
) STRICT;
CREATE INDEX idx_run_steps_open ON run_steps(phase, next_wake_at, run_id)
    WHERE phase IN ('pending', 'running', 'waiting', 'sleeping', 'held', 'completing');

CREATE TABLE run_signals (
    signal_id          TEXT PRIMARY KEY,
    address            TEXT NOT NULL,
    payload_json       TEXT NOT NULL,
    state              TEXT NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'consumed', 'expired')),
    consumed_by_step   TEXT,
    created_at         TEXT NOT NULL,
    expires_at         TEXT NOT NULL
) STRICT;
CREATE INDEX idx_run_signals_addr ON run_signals(address, state) WHERE state = 'queued';

CREATE TABLE run_pool_places (
    seq                INTEGER PRIMARY KEY AUTOINCREMENT,
    pool               TEXT NOT NULL,
    size               INTEGER NOT NULL CHECK (size >= 1),
    run_id             TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    step_name          TEXT NOT NULL,
    state              TEXT NOT NULL CHECK (state IN ('queued', 'held', 'away', 'returning')),
    UNIQUE (run_id, step_name)
) STRICT;
CREATE INDEX idx_run_pool_order ON run_pool_places(pool, state, seq);

CREATE TABLE coordination_duties (
    id                    TEXT PRIMARY KEY CHECK (id LIKE 'dty_%'),
    work_item_id          TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    batch_id              TEXT NOT NULL,
    duty_kind             TEXT NOT NULL DEFAULT 'batch_fanin' CHECK (duty_kind IN ('batch_fanin', 'exception', 'patrol')),
    pending_recheck       INTEGER NOT NULL DEFAULT 0 CHECK (pending_recheck IN (0, 1)),
    trigger_item_id       TEXT REFERENCES work_items(id) ON DELETE SET NULL,
    lead_agent_id         TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    status                TEXT NOT NULL CHECK (status IN ('watching_batch', 'awaiting_fulfillment', 'fulfilled', 'escalated', 'cancelled')),
    wake_reason           TEXT,
    deadline_at           TEXT,
    fulfillment_kind      TEXT CHECK (fulfillment_kind IS NULL OR fulfillment_kind IN ('dispatch', 'summary', 'escalation')),
    fulfillment_ref       TEXT,
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL
) STRICT;
CREATE UNIQUE INDEX idx_coordination_duties_batch_fanin ON coordination_duties(work_item_id, batch_id)
    WHERE duty_kind = 'batch_fanin';
CREATE UNIQUE INDEX idx_coordination_duties_patrol_open ON coordination_duties(work_item_id)
    WHERE duty_kind = 'patrol' AND status IN ('watching_batch', 'awaiting_fulfillment', 'escalated');
CREATE INDEX idx_coordination_duties_open ON coordination_duties(status, deadline_at)
    WHERE status IN ('watching_batch', 'awaiting_fulfillment');

CREATE TABLE work_item_edges (
    task_id        TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    depends_on_id  TEXT NOT NULL REFERENCES work_items(id) ON DELETE RESTRICT,
    created_at     TEXT NOT NULL,
    PRIMARY KEY (task_id, depends_on_id),
    CHECK (task_id <> depends_on_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_work_item_edges_dep ON work_item_edges(depends_on_id);

CREATE TRIGGER trg_work_item_edges_no_cycle BEFORE INSERT ON work_item_edges
BEGIN
    SELECT CASE
        WHEN NOT EXISTS (SELECT 1 FROM work_items WHERE id = NEW.task_id AND kind = 'task')
          OR NOT EXISTS (SELECT 1 FROM work_items WHERE id = NEW.depends_on_id AND kind = 'task')
        THEN RAISE(ABORT, 'dependency endpoints must be tasks')
        WHEN (SELECT execution_mode FROM work_items WHERE id = NEW.task_id) = 'wake_bot'
          OR (SELECT execution_mode FROM work_items WHERE id = NEW.depends_on_id) = 'wake_bot'
        THEN RAISE(ABORT, 'wake_bot patrol tasks cannot participate in execution dependency edges')
        WHEN EXISTS (
            WITH RECURSIVE reach(id) AS (
                SELECT NEW.depends_on_id
                UNION
                SELECT e.depends_on_id FROM work_item_edges e JOIN reach ON e.task_id = reach.id
            )
            SELECT 1 FROM reach WHERE id = NEW.task_id
        )
        THEN RAISE(ABORT, 'work_item_edges cycle detected')
    END;
END;

CREATE TRIGGER trg_work_item_edges_endpoints BEFORE UPDATE OF task_id, depends_on_id ON work_item_edges
WHEN NEW.task_id IS NOT OLD.task_id OR NEW.depends_on_id IS NOT OLD.depends_on_id
BEGIN
    SELECT RAISE(ABORT, 'replace dependency edges with delete and insert');
END;

CREATE VIEW runnable_leaf_tasks AS
SELECT w.id, w.bound_agent_id FROM work_items w
WHERE w.kind = 'task' AND w.execution_mode <> 'wake_bot' AND w.held_by_member_id IS NULL
  AND NOT EXISTS (SELECT 1 FROM work_items c WHERE c.parent_id = w.id);

CREATE TRIGGER trg_runs_admission_guard BEFORE INSERT ON runs
WHEN NOT EXISTS (SELECT 1 FROM runnable_leaf_tasks w WHERE w.id = NEW.task_id
    AND (NEW.agent_id IS NULL OR NEW.agent_id = w.bound_agent_id))
BEGIN
    SELECT RAISE(ABORT, 'run requires an eligible leaf and its bound Session');
END;

CREATE TRIGGER trg_runs_retry_guard BEFORE UPDATE OF outcome ON runs
WHEN OLD.outcome IS NOT NULL AND NEW.outcome IS NULL AND (
    OLD.outcome <> 'failed' OR NOT EXISTS (SELECT 1 FROM runnable_leaf_tasks WHERE id = NEW.task_id)
)
BEGIN
    SELECT RAISE(ABORT, 'retry requires a failed Run on an eligible leaf');
END;

CREATE TRIGGER trg_runs_session_guard BEFORE UPDATE OF agent_id ON runs
WHEN NEW.agent_id IS NOT OLD.agent_id AND (
    OLD.agent_id IS NOT NULL OR NOT EXISTS (
        SELECT 1 FROM runnable_leaf_tasks WHERE id = NEW.task_id AND bound_agent_id = NEW.agent_id
    )
)
BEGIN
    SELECT RAISE(ABORT, 'dispatch must use the permanent Task binding');
END;

CREATE TRIGGER trg_runs_task_id_immutable BEFORE UPDATE OF task_id ON runs
WHEN NEW.task_id IS NOT OLD.task_id
BEGIN
    SELECT RAISE(ABORT, 'runs.task_id is immutable');
END;
CREATE TRIGGER trg_runs_no_delete BEFORE DELETE ON runs
BEGIN
    SELECT RAISE(ABORT, 'runs rows are never physically deleted');
END;
CREATE TRIGGER trg_run_attempts_no_delete BEFORE DELETE ON run_attempts
BEGIN
    SELECT RAISE(ABORT, 'run_attempts rows are never physically deleted');
END;

CREATE TRIGGER trg_work_items_no_child_of_running_ins BEFORE INSERT ON work_items
WHEN NEW.parent_id IS NOT NULL AND EXISTS (SELECT 1 FROM runs r WHERE r.task_id = NEW.parent_id AND r.outcome IS NULL)
BEGIN
    SELECT RAISE(ABORT, 'cannot add a child under a task with an open run');
END;
CREATE TRIGGER trg_work_items_no_child_of_running_upd BEFORE UPDATE OF parent_id ON work_items
WHEN NEW.parent_id IS NOT NULL AND NEW.parent_id IS NOT OLD.parent_id
  AND EXISTS (SELECT 1 FROM runs r WHERE r.task_id = NEW.parent_id AND r.outcome IS NULL)
BEGIN
    SELECT RAISE(ABORT, 'cannot add a child under a task with an open run');
END;

CREATE TRIGGER trg_work_items_wake_bot_ins BEFORE INSERT ON work_items
WHEN (NEW.execution_mode = 'wake_bot' AND (NEW.kind <> 'task' OR NEW.goal_id IS NULL
      OR NEW.parent_id IS NOT NULL OR NEW.bound_agent_id IS NOT NULL OR NEW.active_agent_id IS NOT NULL))
  OR EXISTS (SELECT 1 FROM work_items WHERE id = NEW.parent_id AND execution_mode = 'wake_bot')
BEGIN
    SELECT RAISE(ABORT, 'patrol must stand alone under a Goal');
END;

CREATE TRIGGER trg_work_items_wake_bot_upd
BEFORE UPDATE OF bound_agent_id, active_agent_id, execution_mode, parent_id, goal_id ON work_items
WHEN (OLD.execution_mode = 'wake_bot') <> (NEW.execution_mode = 'wake_bot')
  OR (NEW.execution_mode = 'wake_bot' AND (NEW.goal_id IS NULL OR NEW.parent_id IS NOT NULL
      OR NEW.bound_agent_id IS NOT NULL OR NEW.active_agent_id IS NOT NULL))
  OR EXISTS (SELECT 1 FROM work_items WHERE id = NEW.parent_id AND execution_mode = 'wake_bot')
BEGIN
    SELECT RAISE(ABORT, 'patrol mode is fixed and must stand alone under a Goal');
END;
