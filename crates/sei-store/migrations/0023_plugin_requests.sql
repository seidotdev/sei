-- The user lets a plugin have one of its requests sent, with one credential.
CREATE TABLE plugin_requests (
    id           TEXT PRIMARY KEY,
    plugin_id    TEXT NOT NULL REFERENCES plugins(id) ON DELETE RESTRICT,
    request      TEXT NOT NULL,
    -- Its name in config.toml. What it is stays where it is kept.
    credential   TEXT NOT NULL,
    -- The request as it was when the user decided this. Any other one is not allowed by it.
    said_json    TEXT NOT NULL CHECK (json_valid(said_json)),
    -- What its input has to say at some places.
    only_json    TEXT NOT NULL CHECK (json_valid(only_json)),
    created_at   TEXT NOT NULL,
    ended_at     TEXT
) STRICT;
CREATE UNIQUE INDEX uq_plugin_requests ON plugin_requests(plugin_id, request) WHERE ended_at IS NULL;
