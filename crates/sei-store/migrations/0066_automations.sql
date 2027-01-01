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
    -- The Goal whose lead looks for work because of it.
    looks_for     TEXT GENERATED ALWAYS AS (iif(rule_json->'$.action.discover' IS NULL, NULL, rule_json->>'$.goal_id')) VIRTUAL,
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
    member         TEXT NOT NULL,
    device         TEXT REFERENCES paired_devices(id) ON DELETE RESTRICT,
    approved_at    TEXT NOT NULL,
    revoked_at     TEXT,
    revoked_reason TEXT,
    FOREIGN KEY (automation_id, version) REFERENCES automation_versions(automation_id, version) ON DELETE RESTRICT
) STRICT;
-- One version counts at a time.
CREATE UNIQUE INDEX idx_automation_approvals_now ON automation_approvals(automation_id) WHERE revoked_at IS NULL;
CREATE INDEX idx_automation_approvals_version ON automation_approvals(automation_id, version);
CREATE TRIGGER trg_automation_approvals_immutable BEFORE UPDATE ON automation_approvals
WHEN OLD.revoked_at IS NOT NULL OR NEW.revoked_at IS NULL OR NEW.gate_id IS NOT OLD.gate_id
  OR NEW.automation_id IS NOT OLD.automation_id OR NEW.version IS NOT OLD.version OR NEW.scope_json IS NOT OLD.scope_json
  OR NEW.member IS NOT OLD.member OR NEW.device IS NOT OLD.device OR NEW.approved_at IS NOT OLD.approved_at
BEGIN
    SELECT RAISE(ABORT, 'an approval is only ever revoked, once');
END;
CREATE TRIGGER trg_automation_approvals_no_delete BEFORE DELETE ON automation_approvals
BEGIN
    SELECT RAISE(ABORT, 'an approval is never deleted');
END;
