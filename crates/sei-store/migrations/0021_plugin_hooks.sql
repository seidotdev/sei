-- The user has a plugin asked before, or told after, some of what leaves a project. It stays when
-- the plugin changes or goes: what it could say no to is then not done.
CREATE TABLE plugin_hooks (
    id           TEXT PRIMARY KEY,
    plugin_id    TEXT NOT NULL REFERENCES plugins(id) ON DELETE RESTRICT,
    hook         TEXT NOT NULL,
    version      INTEGER NOT NULL CHECK (version > 0),
    -- As it was when the user decided this. A later version of the plugin cannot take it back.
    vetoes       INTEGER NOT NULL CHECK (vetoes IN (0, 1)),
    acts_json    TEXT NOT NULL CHECK (json_valid(acts_json)),
    created_at   TEXT NOT NULL,
    ended_at     TEXT
) STRICT;
CREATE UNIQUE INDEX uq_plugin_hooks ON plugin_hooks(plugin_id, hook) WHERE ended_at IS NULL;
