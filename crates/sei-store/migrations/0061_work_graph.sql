-- Work is one forest: whatever is a part of something, a Goal too, has that as its only parent. What a
-- Task of a Goal was tied to by `goal_id` alone is its parent now. `goal_id` stays as the nearest Goal
-- above, which the triggers below keep true. A patrol is no part of the Goal it watches: it has no
-- parent, and `goal_id` names that Goal.
-- `install_schema` has switched foreign keys off for this, and checks all of them before it commits.
CREATE TABLE work_items_new (
    id                      TEXT PRIMARY KEY CHECK (id LIKE 'wrk_%'),
    kind                    TEXT NOT NULL CHECK (kind IN ('task', 'goal')),
    parent_id               TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    goal_id                 TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    origin_role             TEXT NOT NULL CHECK (origin_role IN ('owner', 'member', 'unknown')),
    work_fingerprint        TEXT,
    revision                INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
    lifecycle               TEXT NOT NULL DEFAULT 'open' CHECK (lifecycle IN ('open', 'completing', 'completed', 'parked', 'archived')),
    plan_status             TEXT NOT NULL DEFAULT 'ready' CHECK (plan_status IN ('draft', 'ready', 'needs_input', 'rejected')),
    blocked_by              TEXT,
    -- Who leads it. With `lead_named` 0 nobody was named for it, and this follows the parent.
    owner_agent_id          TEXT REFERENCES agents(id) ON DELETE SET NULL,
    lead_named              INTEGER NOT NULL DEFAULT 1 CHECK (lead_named = 1 OR (lead_named = 0 AND parent_id IS NOT NULL)),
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
    -- The Session its next run goes on in. The runs say which one each of them had.
    bound_agent_id          TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    context_reset_seq       INTEGER NOT NULL DEFAULT 0 CHECK (context_reset_seq >= 0),
    notify_on_done          INTEGER NOT NULL DEFAULT 0 CHECK (notify_on_done IN (0, 1)),
    estop_at                TEXT,
    execution_mode          TEXT NOT NULL DEFAULT 'deliver' CHECK (execution_mode IN ('deliver', 'ephemeral_session', 'wake_bot')),
    held_by_member_id       TEXT,
    max_open                INTEGER CHECK (max_open IS NULL OR (kind = 'goal' AND max_open >= 0)),
    max_drafts              INTEGER CHECK (max_drafts IS NULL OR (kind = 'goal' AND max_drafts >= 0)),
    cancel_at               TEXT,
    proposed_in             TEXT REFERENCES physical_sessions(id) ON DELETE SET NULL,
    review                  INTEGER NOT NULL DEFAULT 1 CHECK (review IN (0, 1)),
    held_ref                TEXT,
    held_at                 TEXT,
    held_seq                INTEGER,
    way                     TEXT CHECK (way IS NULL OR way IN ('reads', 'tries')),
    apart                   TEXT,
    way_json                TEXT CHECK (way_json IS NULL OR json_valid(way_json)),
    granted_by              TEXT REFERENCES standing_grants(id) ON DELETE RESTRICT,
    follows_pull            INTEGER CHECK (follows_pull IN (0, 1)),
    CHECK (kind <> 'goal' OR execution_mode <> 'wake_bot'),
    CHECK (kind <> 'goal' OR (trigger_kind = 'none' AND next_run_at IS NULL AND event_match_key IS NULL AND has_triggered_wait = 0 AND trigger_config_json IS NULL)),
    CHECK (parent_id IS NULL OR parent_id <> id),
    CHECK (goal_id IS NULL OR goal_id <> id)
) STRICT;

INSERT INTO work_items_new(rowid,id,kind,parent_id,goal_id,origin_role,work_fingerprint,revision,lifecycle,plan_status,blocked_by,
    owner_agent_id,active_agent_id,return_to_work_item_id,project_id,workspace_id,checkout_id,write_scope_globs_json,trigger_kind,
    next_run_at,event_match_key,has_triggered_wait,snooze_until,title,objective_md,done_when_md,plan_artifact_json,todo_snapshot_json,
    work_refs_json,outcome_kind,visibility,result_summary,result_report_md,artifacts_json,trigger_config_json,budget_json,verifier_json,
    due_at,last_progress_at,created_at,updated_at,bound_agent_id,context_reset_seq,notify_on_done,estop_at,execution_mode,
    held_by_member_id,max_open,max_drafts,cancel_at,proposed_in,review,held_ref,held_at,held_seq,way,apart,way_json,granted_by,follows_pull)
SELECT rowid,id,kind,iif(execution_mode='wake_bot',NULL,coalesce(parent_id,goal_id)),goal_id,origin_role,work_fingerprint,revision,lifecycle,plan_status,blocked_by,
    owner_agent_id,active_agent_id,return_to_work_item_id,project_id,workspace_id,checkout_id,write_scope_globs_json,trigger_kind,
    next_run_at,event_match_key,has_triggered_wait,snooze_until,title,objective_md,done_when_md,plan_artifact_json,todo_snapshot_json,
    work_refs_json,outcome_kind,visibility,result_summary,result_report_md,artifacts_json,trigger_config_json,budget_json,verifier_json,
    due_at,last_progress_at,created_at,updated_at,bound_agent_id,context_reset_seq,notify_on_done,estop_at,execution_mode,
    held_by_member_id,max_open,max_drafts,cancel_at,proposed_in,review,held_ref,held_at,held_seq,way,apart,way_json,granted_by,follows_pull
FROM work_items;

-- A part of a Task never had a lead of its own: it went with the Task. Of the Tasks of a Goal nothing
-- shows whether somebody chose their lead, so each of these stays named.
UPDATE work_items_new AS w SET lead_named=0 WHERE EXISTS(
    SELECT 1 FROM work_items_new p WHERE p.id=w.parent_id AND p.kind='task' AND p.owner_agent_id IS w.owner_agent_id);

-- Every item is still in the Goal it was in, now by its parents, and each can be reached from a root.
CREATE TABLE upgrade_check (same INTEGER NOT NULL CHECK (same = 1)) STRICT;
INSERT INTO upgrade_check SELECT (SELECT count(*) FROM work_items)=(SELECT count(*) FROM work_items_new);
INSERT INTO upgrade_check SELECT NOT EXISTS(
    SELECT 1 FROM work_items o JOIN work_items_new w ON w.id=o.id LEFT JOIN work_items_new p ON p.id=w.parent_id
    WHERE w.execution_mode<>'wake_bot' AND o.goal_id IS NOT iif(p.kind='goal',p.id,p.goal_id));
INSERT INTO upgrade_check SELECT (SELECT count(*) FROM work_items_new)=(
    WITH RECURSIVE down(id) AS (SELECT id FROM work_items_new WHERE parent_id IS NULL
        UNION SELECT c.id FROM work_items_new c JOIN down ON c.parent_id=down.id)
    SELECT count(*) FROM down);
DROP TABLE upgrade_check;
-- Nothing changes silently whose words these are. What is over stays where it is: nothing runs it again.
CREATE TABLE upgrade_check (ids TEXT NOT NULL) STRICT;
CREATE TRIGGER trg_upgrade_check BEFORE INSERT ON upgrade_check
BEGIN
    SELECT RAISE(ABORT, 'a Task of yours is in a Goal that somebody outside wrote, which cannot be any more: '||NEW.ids
        ||'. With the version before, end each of these with `sei tasks cancel`, then upgrade');
END;
INSERT INTO upgrade_check SELECT group_concat(id,', ') FROM (SELECT w.id FROM work_items_new w JOIN work_items_new p ON p.id=w.parent_id
    WHERE w.lifecycle IN ('open','completing','parked') AND w.plan_status<>'rejected' AND (CASE w.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END)<(CASE p.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END) ORDER BY w.id) HAVING count(*)>0;
DROP TABLE upgrade_check;

-- The triggers and views of other tables name `work_items` while there is none.
PRAGMA legacy_alter_table=ON;
DROP TABLE work_items;
ALTER TABLE work_items_new RENAME TO work_items;
PRAGMA legacy_alter_table=OFF;

DROP INDEX idx_agents_session_goal_key;
ALTER TABLE agents DROP COLUMN session_goal_key;
DROP TRIGGER trg_agents_goal_id_immutable;

CREATE INDEX idx_work_items_active ON work_items(active_agent_id) WHERE active_agent_id IS NOT NULL;
CREATE INDEX idx_work_items_apart ON work_items(apart) WHERE apart IS NOT NULL;
CREATE INDEX idx_work_items_bound ON work_items(bound_agent_id) WHERE bound_agent_id IS NOT NULL;
CREATE INDEX idx_work_items_event ON work_items(trigger_kind, event_match_key) WHERE lifecycle = 'open' AND event_match_key IS NOT NULL;
CREATE INDEX idx_work_items_fingerprint ON work_items(goal_id, work_fingerprint) WHERE work_fingerprint IS NOT NULL;
CREATE INDEX idx_work_items_goal ON work_items(goal_id) WHERE goal_id IS NOT NULL;
CREATE INDEX idx_work_items_next_run ON work_items(next_run_at) WHERE lifecycle = 'open' AND next_run_at IS NOT NULL;
CREATE INDEX idx_work_items_owner ON work_items(owner_agent_id, lifecycle);
CREATE INDEX idx_work_items_parent ON work_items(parent_id) WHERE parent_id IS NOT NULL;
CREATE INDEX idx_work_items_proposed ON work_items(proposed_in) WHERE proposed_in IS NOT NULL;

CREATE TRIGGER trg_work_items_no_delete BEFORE DELETE ON work_items
BEGIN
    SELECT RAISE(ABORT, 'work_items rows are never physically deleted; archive or update lifecycle/plan_status instead');
END;
CREATE TRIGGER trg_work_items_origin_role_immutable BEFORE UPDATE OF origin_role ON work_items
WHEN NEW.origin_role IS NOT OLD.origin_role
BEGIN
    SELECT RAISE(ABORT, 'work_items.origin_role is immutable once set');
END;

CREATE TRIGGER trg_work_items_graph_ins BEFORE INSERT ON work_items
WHEN NEW.goal_id IS NOT CASE WHEN NEW.parent_id IS NOT NULL THEN (SELECT iif(p.kind='goal',p.id,p.goal_id) FROM work_items p WHERE p.id=NEW.parent_id)
      WHEN NEW.execution_mode='wake_bot' THEN (SELECT g.id FROM work_items g WHERE g.id=NEW.goal_id AND g.kind='goal') END
  OR (NEW.execution_mode='wake_bot' AND (NEW.goal_id IS NULL OR NEW.parent_id IS NOT NULL OR NEW.bound_agent_id IS NOT NULL OR NEW.active_agent_id IS NOT NULL))
  OR (NEW.parent_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM work_items p WHERE p.id=NEW.parent_id AND p.execution_mode<>'wake_bot'
      AND (CASE NEW.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END)>=(CASE p.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END)))
BEGIN
    SELECT RAISE(ABORT, 'what this work is a part of, or the Goal it is for, does not fit');
END;
CREATE TRIGGER trg_work_items_graph_upd BEFORE UPDATE OF parent_id, goal_id, kind, execution_mode, bound_agent_id, active_agent_id ON work_items
WHEN NEW.goal_id IS NOT CASE WHEN NEW.parent_id IS NOT NULL THEN (SELECT iif(p.kind='goal',p.id,p.goal_id) FROM work_items p WHERE p.id=NEW.parent_id)
      WHEN NEW.execution_mode='wake_bot' THEN (SELECT g.id FROM work_items g WHERE g.id=NEW.goal_id AND g.kind='goal') END
  OR (NEW.kind IS NOT OLD.kind AND NEW.kind<>'goal')
  OR (NEW.execution_mode='wake_bot')<>(OLD.execution_mode='wake_bot')
  OR (NEW.execution_mode='wake_bot' AND (NEW.goal_id IS NULL OR NEW.parent_id IS NOT NULL OR NEW.bound_agent_id IS NOT NULL OR NEW.active_agent_id IS NOT NULL))
  OR (NEW.parent_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM work_items p WHERE p.id=NEW.parent_id AND p.execution_mode<>'wake_bot'
      AND (CASE NEW.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END)>=(CASE p.origin_role WHEN 'owner' THEN 0 WHEN 'member' THEN 1 ELSE 2 END)))
  OR (NEW.parent_id IS NOT NULL AND NEW.parent_id IS NOT OLD.parent_id AND EXISTS(
      WITH RECURSIVE up(id) AS (SELECT NEW.parent_id UNION SELECT w.parent_id FROM work_items w JOIN up ON w.id=up.id WHERE w.parent_id IS NOT NULL)
      SELECT 1 FROM up WHERE id=NEW.id))
BEGIN
    SELECT RAISE(ABORT, 'what this work is a part of, or the Goal it is for, does not fit');
END;
-- The nearest Goal above changes for all that is below, and for the Sessions that go on with it.
CREATE TRIGGER trg_work_items_goal_down AFTER UPDATE OF goal_id, kind ON work_items
WHEN NEW.goal_id IS NOT OLD.goal_id OR NEW.kind IS NOT OLD.kind
BEGIN
    UPDATE agents SET goal_id=NEW.goal_id WHERE id=NEW.bound_agent_id AND goal_id IS NOT NEW.goal_id;
    UPDATE work_items SET goal_id=iif(NEW.kind='goal',NEW.id,NEW.goal_id)
    WHERE parent_id=NEW.id AND goal_id IS NOT iif(NEW.kind='goal',NEW.id,NEW.goal_id);
END;

-- Who leads what nobody was named for. One that is gone stays named: nobody above steps in for it. What is
-- closed keeps whoever led it, and follows again only once it is opened again.
CREATE TRIGGER trg_work_items_lead_ins AFTER INSERT ON work_items WHEN NEW.lead_named=0
BEGIN
    UPDATE work_items SET owner_agent_id=(SELECT p.owner_agent_id FROM work_items p WHERE p.id=NEW.parent_id) WHERE id=NEW.id;
END;
CREATE TRIGGER trg_work_items_lead_down AFTER UPDATE OF owner_agent_id, lead_named, parent_id, lifecycle ON work_items
WHEN NEW.lifecycle IN ('open','completing','parked') AND NEW.cancel_at IS NULL
  AND (NEW.owner_agent_id IS NOT OLD.owner_agent_id OR NEW.lead_named<>OLD.lead_named OR NEW.parent_id IS NOT OLD.parent_id
    OR OLD.lifecycle IN ('completed','archived'))
BEGIN
    UPDATE work_items SET owner_agent_id=(SELECT p.owner_agent_id FROM work_items p WHERE p.id=NEW.parent_id)
    WHERE id=NEW.id AND lead_named=0 AND owner_agent_id IS NOT (SELECT p.owner_agent_id FROM work_items p WHERE p.id=NEW.parent_id)
      AND NOT EXISTS(SELECT 1 FROM work_items p WHERE p.id=NEW.parent_id AND p.lifecycle IN ('completed','archived'));
    UPDATE work_items SET owner_agent_id=(SELECT w.owner_agent_id FROM work_items w WHERE w.id=NEW.id)
    WHERE parent_id=NEW.id AND lead_named=0 AND lifecycle IN ('open','completing','parked') AND cancel_at IS NULL
      AND owner_agent_id IS NOT (SELECT w.owner_agent_id FROM work_items w WHERE w.id=NEW.id);
    -- A patrol goes along with the Goal it watches.
    UPDATE work_items SET owner_agent_id=NEW.owner_agent_id
    WHERE goal_id=NEW.id AND execution_mode='wake_bot' AND NEW.owner_agent_id IS NOT NULL AND owner_agent_id IS OLD.owner_agent_id
      AND lifecycle IN ('open','parked') AND cancel_at IS NULL;
END;

CREATE TRIGGER trg_work_items_binding_ins BEFORE INSERT ON work_items
WHEN NEW.bound_agent_id IS NOT NULL
  AND EXISTS(SELECT 1 FROM agents a WHERE a.id=NEW.bound_agent_id AND (a.kind<>'session' OR a.goal_id IS NOT NEW.goal_id))
BEGIN
    SELECT RAISE(ABORT, 'executor must be a Session of the same Goal');
END;
CREATE TRIGGER trg_work_items_binding_upd BEFORE UPDATE OF bound_agent_id ON work_items
WHEN NEW.bound_agent_id IS NOT NULL AND NEW.bound_agent_id IS NOT OLD.bound_agent_id
  AND EXISTS(SELECT 1 FROM agents a WHERE a.id=NEW.bound_agent_id AND (a.kind<>'session' OR a.goal_id IS NOT NEW.goal_id))
BEGIN
    SELECT RAISE(ABORT, 'executor must be a Session of the same Goal');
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

CREATE TRIGGER trg_work_items_duty_clock AFTER UPDATE OF lifecycle, estop_at ON work_items
BEGIN
    UPDATE coordination_duties SET matched_at=NEW.updated_at, next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
    WHERE NEW.lifecycle='completed' AND work_item_id=NEW.id AND duty_kind='follow_up'
      AND status='watching_batch' AND matched_at IS NULL AND watch_json->>'$.condition.kind'='completed'
      AND julianday(NEW.updated_at)<=julianday(watch_json->>'$.until');
    -- Settle the race between a matching event and closing its Task before the next scheduler tick.
    UPDATE coordination_duties SET status='awaiting_fulfillment', wake_reason='follow_up_hit',
        woken_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'), left_ms=30*60*1000,
        next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'), updated_at=NEW.updated_at
    WHERE NEW.lifecycle IN ('completed','archived') AND work_item_id=NEW.id AND duty_kind='follow_up'
      AND status='watching_batch' AND matched_at IS NOT NULL AND suspended_reason IS NULL;
    UPDATE coordination_duties SET status='cancelled', updated_at=NEW.updated_at
    WHERE NEW.lifecycle IN ('completed','archived') AND work_item_id=NEW.id
      AND status IN ('watching_batch','awaiting_fulfillment','escalated')
      AND (duty_kind IN ('batch_fanin','exception') OR
        (duty_kind='follow_up' AND origin_kind NOT IN ('owner','device') AND matched_at IS NULL
         AND (woken_at IS NULL AND (status='escalated' OR next_delivery_at>strftime('%Y-%m-%dT%H:%M:%fZ','now')))));
    UPDATE duty_clocks SET look=1;
END;
CREATE TRIGGER trg_work_items_duty_lead AFTER UPDATE OF owner_agent_id ON work_items
WHEN NEW.owner_agent_id IS NOT OLD.owner_agent_id
BEGIN
    UPDATE coordination_duties SET lead_agent_id=coalesce(NEW.owner_agent_id,lead_agent_id),
        generation=generation+1, admitted_ref=NULL, deliveries=0, read_at=NULL, go_at=NULL,
        fulfillment_kind=NULL, fulfillment_ref=NULL,
        suspended_reason=CASE WHEN duty_kind='follow_up' AND NEW.owner_agent_id IS NULL
            THEN coalesce(suspended_reason,'lead') WHEN suspended_reason IS NOT 'lead' THEN suspended_reason END,
        next_delivery_at=CASE WHEN status='awaiting_fulfillment' THEN strftime('%Y-%m-%dT%H:%M:%fZ','now')
                              ELSE next_delivery_at END
    WHERE work_item_id=NEW.id AND status IN ('watching_batch','awaiting_fulfillment','escalated')
      AND (NEW.owner_agent_id IS NOT NULL OR duty_kind='follow_up');
    -- The new lead may not hear what the one before did.
    UPDATE coordination_duties SET suspended_reason='source'
    WHERE work_item_id=NEW.id AND duty_kind='follow_up' AND status='watching_batch' AND suspended_reason IS NULL
      AND NOT EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=coordination_duties.id);
END;
CREATE TRIGGER trg_work_items_held_duty_clock AFTER UPDATE OF held_by_member_id ON work_items
BEGIN
    UPDATE duty_clocks SET look = 1;
END;

-- Only what ends can wait for something, or be waited for.
DROP TRIGGER trg_work_item_edges_no_cycle;
CREATE TRIGGER trg_work_item_edges_no_cycle BEFORE INSERT ON work_item_edges
BEGIN
    SELECT CASE
        WHEN (SELECT count(*) FROM work_items WHERE id IN (NEW.task_id, NEW.depends_on_id) AND execution_mode<>'wake_bot'
              AND NOT coalesce(plan_artifact_json->>'$.ongoing',0))<>2
        THEN RAISE(ABORT, 'only work that ends can depend on another, or be depended on')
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
CREATE TRIGGER trg_work_items_ongoing_edges BEFORE UPDATE OF plan_artifact_json ON work_items
WHEN coalesce(NEW.plan_artifact_json->>'$.ongoing',0)
  AND EXISTS(SELECT 1 FROM work_item_edges e WHERE NEW.id IN (e.task_id, e.depends_on_id))
BEGIN
    SELECT RAISE(ABORT, 'only work that ends can depend on another, or be depended on');
END;

-- A Goal that nobody split up is done by its own runs, unless it has no end.
DROP VIEW runnable_leaf_tasks;
CREATE VIEW runnable_leaf_tasks AS
SELECT w.id, w.bound_agent_id FROM work_items w
WHERE w.execution_mode <> 'wake_bot' AND w.held_by_member_id IS NULL AND NOT coalesce(w.plan_artifact_json->>'$.ongoing',0)
  AND NOT EXISTS (SELECT 1 FROM work_items c WHERE c.parent_id = w.id AND c.plan_status NOT IN ('draft', 'rejected'));

-- What stops, parks or limits anything above it holds a duty back too.
DROP VIEW held_duties;
CREATE VIEW held_duties AS
SELECT d.id FROM coordination_duties d
JOIN work_items w ON w.id = d.work_item_id
WHERE d.status = 'awaiting_fulfillment' AND (
    d.suspended_reason IS NOT NULL OR w.held_by_member_id IS NOT NULL
    OR EXISTS (SELECT 1 FROM agents a WHERE a.id = d.lead_agent_id AND a.paused_at IS NOT NULL)
    OR EXISTS (SELECT 1 FROM space_state WHERE estop_at IS NOT NULL)
    OR EXISTS (SELECT 1 FROM projects p WHERE p.id = w.project_id AND p.paused_at IS NOT NULL)
    OR EXISTS (
        SELECT 1 FROM gates q WHERE q.status = 'pending' AND q.payload_json ->> '$.duty_id' IS NULL
          AND (q.work_item_id = w.id OR q.agent_id = d.lead_agent_id)
    )
    OR EXISTS (
        WITH RECURSIVE up(id) AS (SELECT w.id UNION SELECT coalesce(x.parent_id, x.goal_id) FROM work_items x JOIN up ON x.id = up.id
            WHERE coalesce(x.parent_id, x.goal_id) IS NOT NULL)
        SELECT 1 FROM up JOIN work_items p ON p.id = up.id
        WHERE p.lifecycle = 'parked' OR p.estop_at IS NOT NULL
          OR EXISTS (SELECT 1 FROM budget_ledgers b WHERE b.scope_kind = 'work_item' AND b.scope_id = p.id
                     AND b.spent_microusd >= b.limit_microusd)
    )
);

-- What a turn used counts for its work and for all that this was a part of then, and never moves: work
-- that is put somewhere else leaves there what it used before.
CREATE TABLE usage_scopes (
    scope_id    TEXT NOT NULL REFERENCES work_items(id) ON DELETE RESTRICT,
    attempt_id  TEXT NOT NULL REFERENCES usage_attempts(attempt_id) ON DELETE CASCADE,
    PRIMARY KEY (scope_id, attempt_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_usage_scopes_attempt ON usage_scopes(attempt_id);
INSERT INTO usage_scopes(scope_id, attempt_id)
WITH RECURSIVE up(attempt, id) AS (
    SELECT attempt_id, work_item_id FROM usage_attempts WHERE work_item_id IS NOT NULL
    UNION SELECT up.attempt, coalesce(w.parent_id, w.goal_id) FROM work_items w JOIN up ON w.id = up.id
    WHERE coalesce(w.parent_id, w.goal_id) IS NOT NULL)
SELECT id, attempt FROM up;
DROP TRIGGER trg_usage_attempts_ledgers;
CREATE TRIGGER trg_usage_attempts_ledgers AFTER INSERT ON usage_attempts
BEGIN
    INSERT INTO usage_scopes(scope_id, attempt_id) SELECT id, NEW.attempt_id FROM (
        WITH RECURSIVE up(id) AS (
            SELECT NEW.work_item_id WHERE NEW.work_item_id IS NOT NULL
            UNION SELECT coalesce(w.parent_id, w.goal_id) FROM work_items w JOIN up ON w.id = up.id
            WHERE coalesce(w.parent_id, w.goal_id) IS NOT NULL)
        SELECT id FROM up);
    UPDATE budget_ledgers SET spent_microusd = spent_microusd + coalesce(NEW.cost_microusd, 0),
        has_unknown = max(has_unknown, NEW.cost_microusd IS NULL), updated_at = NEW.occurred_at
    WHERE (scope_kind = 'work_item' AND window_key = 'lifetime'
           AND scope_id IN (SELECT s.scope_id FROM usage_scopes s WHERE s.attempt_id = NEW.attempt_id))
       OR (scope_kind = 'api_key_daily' AND NEW.subscription = 0
           AND window_key = substr(NEW.occurred_at, 1, 10));
END;

-- The Goal that a run was for: its work itself, or the nearest above. A Session that worked for one holds
-- what is no matter of another. For a part of a Task that is in no Goal it says that; nothing means that
-- the work stood alone. Each run kept which Goal it was for; where that was purged nobody knows it, and the
-- work goes on in a new Session.
ALTER TABLE runs ADD COLUMN nearest_goal TEXT;
UPDATE runs SET nearest_goal=CASE json_type(definition_snapshot_json,'$.goal_id')
    WHEN 'text' THEN definition_snapshot_json->>'$.goal_id'
    WHEN 'null' THEN (SELECT 'a part of '||p.id FROM work_items w JOIN work_items p ON p.id=w.parent_id AND p.kind='task' WHERE w.id=runs.task_id)
    ELSE 'unknown' END;
