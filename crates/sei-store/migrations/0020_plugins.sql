-- A plugin as one project has it. One that was taken away keeps its row, so what it did can still
-- be told.
CREATE TABLE plugins (
    id            TEXT PRIMARY KEY,
    project_id    TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    -- What it is: its own name, where its author publishes it, and the key that signed it, if any.
    package       TEXT NOT NULL,
    source        TEXT NOT NULL,
    publisher     TEXT,
    version       TEXT NOT NULL,
    digest        TEXT NOT NULL CHECK (length(digest) = 64),
    manifest_json TEXT NOT NULL CHECK (json_valid(manifest_json)),
    -- Goes up with each change of what may run. Whatever was started before no longer counts.
    generation    INTEGER NOT NULL DEFAULT 1 CHECK (generation > 0),
    installed_at  TEXT NOT NULL,
    removed_at    TEXT
) STRICT;
CREATE UNIQUE INDEX uq_plugins ON plugins(project_id, package) WHERE removed_at IS NULL;

-- What the user decided about exactly one content. Never changed, only added to.
CREATE TABLE plugin_decisions (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    plugin_id  TEXT REFERENCES plugins(id) ON DELETE RESTRICT,
    package    TEXT NOT NULL,
    version    TEXT NOT NULL,
    source     TEXT NOT NULL,
    publisher  TEXT,
    digest     TEXT NOT NULL CHECK (length(digest) = 64),
    approved   INTEGER NOT NULL CHECK (approved IN (0, 1)),
    asks_json  TEXT NOT NULL CHECK (json_valid(asks_json)),
    decided_at TEXT NOT NULL,
    CHECK ((plugin_id IS NOT NULL) = approved)
) STRICT;
CREATE INDEX idx_plugin_decisions ON plugin_decisions(project_id, package);
CREATE TRIGGER trg_plugin_decisions_update BEFORE UPDATE ON plugin_decisions
BEGIN SELECT RAISE(ABORT, 'a decision about a plugin is never changed'); END;
CREATE TRIGGER trg_plugin_decisions_delete BEFORE DELETE ON plugin_decisions
BEGIN SELECT RAISE(ABORT, 'a decision about a plugin is never changed'); END;

-- Which plugin a project gets a capability from. Nothing but the user changes that. It stays when
-- the plugin goes, so what needs it stops and says why.
CREATE TABLE plugin_bindings (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    capability TEXT NOT NULL,
    version    INTEGER NOT NULL CHECK (version > 0),
    plugin_id  TEXT NOT NULL REFERENCES plugins(id) ON DELETE RESTRICT,
    bound_at   TEXT NOT NULL,
    PRIMARY KEY (project_id, capability, version)
) STRICT;

-- Each time that somebody asked for something of a plugin, also what was refused. What was asked
-- and answered is not in it.
CREATE TABLE plugin_calls (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    -- The call that led to this one.
    parent_id  INTEGER REFERENCES plugin_calls(id) ON DELETE RESTRICT,
    plugin_id  TEXT REFERENCES plugins(id) ON DELETE RESTRICT,
    generation INTEGER,
    capability TEXT NOT NULL,
    version    INTEGER NOT NULL,
    -- For whom all of it is: the user, or the Session whose agent asked.
    session_id TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    began_at   TEXT NOT NULL,
    ended_at   TEXT,
    -- 'unknown' if nobody saw how it ended.
    outcome    TEXT CHECK (outcome IN ('done', 'failed', 'refused', 'cancelled', 'unknown')),
    why        TEXT,
    CHECK ((ended_at IS NULL) = (outcome IS NULL))
) STRICT;
CREATE INDEX idx_plugin_calls ON plugin_calls(project_id, id);
CREATE INDEX idx_plugin_calls_open ON plugin_calls(id) WHERE ended_at IS NULL;

-- The user lets a plugin say what comes next after certain events of a channel.
CREATE TABLE plugin_rules (
    id           TEXT PRIMARY KEY,
    plugin_id    TEXT NOT NULL REFERENCES plugins(id) ON DELETE RESTRICT,
    workflow     TEXT NOT NULL,
    version      INTEGER NOT NULL CHECK (version > 0),
    connector_id TEXT NOT NULL REFERENCES connectors(id) ON DELETE RESTRICT,
    kinds_json   TEXT NOT NULL CHECK (json_valid(kinds_json)),
    says_json    TEXT NOT NULL CHECK (json_valid(says_json)),
    -- Whether its Tasks start without anybody looking at them first.
    starts       INTEGER NOT NULL CHECK (starts IN (0, 1)),
    created_at   TEXT NOT NULL,
    ended_at     TEXT
) STRICT;
CREATE INDEX idx_plugin_rules ON plugin_rules(connector_id) WHERE ended_at IS NULL;

-- One piece of work of a workflow. Nothing of the plugin runs while it rests. Once it is over, what
-- it kept and heard is gone.
CREATE TABLE plugin_flows (
    id           TEXT PRIMARY KEY,
    rule_id      TEXT NOT NULL REFERENCES plugin_rules(id) ON DELETE RESTRICT,
    -- What it is about. The same is never begun twice.
    about        TEXT NOT NULL,
    -- The first event, for people.
    began_by     TEXT NOT NULL,
    -- One step for each. A step that was asked for before the last one counts for nothing.
    revision     INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
    phase        TEXT NOT NULL CHECK (phase IN ('ready', 'waiting', 'task', 'paused', 'done', 'ended')),
    state_json   TEXT CHECK (json_valid(state_json)),
    -- What the next step is asked with.
    why_json     TEXT CHECK (json_valid(why_json)),
    wait_json    TEXT CHECK (json_valid(wait_json)),
    -- What came while it did not wait.
    heard_json   TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(heard_json)),
    -- When a wait is over, or a step is tried again.
    due_at       TEXT,
    failures     INTEGER NOT NULL DEFAULT 0,
    work_item_id TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    -- The run that was the last one when the Task was asked to go on.
    after_run    TEXT,
    note         TEXT,
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    UNIQUE (rule_id, about)
) STRICT;
CREATE INDEX idx_plugin_flows ON plugin_flows(phase, due_at) WHERE phase IN ('ready', 'waiting', 'task', 'paused');
