-- A rule that does something by itself. What it says is in its versions.
CREATE TABLE automations (
    id             TEXT PRIMARY KEY CHECK (id LIKE 'trg_%'),
    -- The version that nobody approved yet.
    draft          INTEGER,
    copied_from    TEXT,
    copied_version INTEGER,
    paused_at      TEXT,
    archived_at    TEXT,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL,
    FOREIGN KEY (id, draft) REFERENCES automation_versions(automation_id, version),
    FOREIGN KEY (copied_from, copied_version) REFERENCES automation_versions(automation_id, version) ON DELETE RESTRICT
) STRICT;

CREATE TABLE automation_versions (
    automation_id TEXT NOT NULL REFERENCES automations(id) ON DELETE RESTRICT,
    version       INTEGER NOT NULL CHECK (version >= 1),
    rule_json     TEXT NOT NULL,
    written_by    TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    PRIMARY KEY (automation_id, version)
) STRICT;
CREATE TRIGGER trg_automation_versions_immutable BEFORE UPDATE ON automation_versions
BEGIN
    SELECT RAISE(ABORT, 'a version of an automation never changes');
END;
CREATE TRIGGER trg_automation_versions_no_delete BEFORE DELETE ON automation_versions
BEGIN
    SELECT RAISE(ABORT, 'a version of an automation is never deleted');
END;

-- Each time that a person approved a version as a whole, and for what.
CREATE TABLE automation_approvals (
    gate_id        TEXT PRIMARY KEY REFERENCES gates(id) ON DELETE RESTRICT,
    automation_id  TEXT NOT NULL,
    version        INTEGER NOT NULL,
    scope_json     TEXT NOT NULL,
    goal_id        TEXT,
    -- The Goal or the Task that its Bot led then. This ends when another one leads that.
    lead_of        TEXT,
    member         TEXT NOT NULL,
    device         TEXT REFERENCES paired_devices(id) ON DELETE RESTRICT,
    approved_at    TEXT NOT NULL,
    revoked_at     TEXT,
    revoked_reason TEXT,
    FOREIGN KEY (automation_id, version) REFERENCES automation_versions(automation_id, version) ON DELETE RESTRICT
) STRICT;
-- One version counts at a time.
CREATE UNIQUE INDEX idx_automation_approvals_now ON automation_approvals(automation_id) WHERE revoked_at IS NULL;
CREATE INDEX idx_automation_approvals_goal ON automation_approvals(goal_id) WHERE revoked_at IS NULL AND goal_id IS NOT NULL;
CREATE INDEX idx_automation_approvals_lead ON automation_approvals(lead_of) WHERE revoked_at IS NULL AND lead_of IS NOT NULL;
CREATE INDEX idx_automation_approvals_version ON automation_approvals(automation_id, version);
CREATE TRIGGER trg_automation_approvals_immutable BEFORE UPDATE ON automation_approvals
WHEN OLD.revoked_at IS NOT NULL OR NEW.revoked_at IS NULL OR NEW.gate_id IS NOT OLD.gate_id
  OR NEW.automation_id IS NOT OLD.automation_id OR NEW.version IS NOT OLD.version OR NEW.scope_json IS NOT OLD.scope_json
  OR NEW.goal_id IS NOT OLD.goal_id OR NEW.lead_of IS NOT OLD.lead_of
  OR NEW.member IS NOT OLD.member OR NEW.device IS NOT OLD.device OR NEW.approved_at IS NOT OLD.approved_at
BEGIN
    SELECT RAISE(ABORT, 'an approval is only ever revoked, once');
END;
CREATE TRIGGER trg_automation_approvals_no_delete BEFORE DELETE ON automation_approvals
BEGIN
    SELECT RAISE(ABORT, 'an approval is never deleted');
END;

-- What an approved version may run on and where that sends what it is told, each by itself.
CREATE TABLE automation_routes (
    id         INTEGER PRIMARY KEY,
    gate_id    TEXT NOT NULL REFERENCES automation_approvals(gate_id) ON DELETE RESTRICT,
    -- Without one, it is what the Bot runs on when the rule wakes it.
    project_id TEXT REFERENCES projects(id) ON DELETE RESTRICT,
    route_json TEXT NOT NULL,
    revoked_at TEXT
) STRICT;
CREATE INDEX idx_automation_routes_gate ON automation_routes(gate_id);
CREATE TRIGGER trg_automation_routes_immutable BEFORE UPDATE ON automation_routes
WHEN OLD.revoked_at IS NOT NULL OR NEW.revoked_at IS NULL OR NEW.id IS NOT OLD.id OR NEW.gate_id IS NOT OLD.gate_id
  OR NEW.project_id IS NOT OLD.project_id OR NEW.route_json IS NOT OLD.route_json
BEGIN
    SELECT RAISE(ABORT, 'what a rule may run on is only ever revoked, once');
END;
CREATE TRIGGER trg_automation_routes_no_delete BEFORE DELETE ON automation_routes
BEGIN
    SELECT RAISE(ABORT, 'what a rule may run on is never deleted');
END;
