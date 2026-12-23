-- What a Bot is for and what it noted, one row each. A row holds in the versions from
-- from_version up to, but without, until_version, so an earlier version is still there, and what is
-- erased is gone from all of them.
CREATE TABLE bot_notes (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    bot_id        TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    kind          TEXT NOT NULL CHECK (kind IN ('specialty', 'note')),
    text          TEXT NOT NULL,
    -- Notes of a topic are only looked up when they are needed.
    topic         TEXT CHECK (topic IS NULL OR kind = 'note'),
    author        TEXT NOT NULL CHECK (author IN ('owner', 'bot')),
    -- The turn it was made in and the Tasks that turn had read, or the file it came from.
    source_json   TEXT NOT NULL CHECK (json_valid(source_json)),
    -- It is of this project only, and is not shown to a Bot that no longer works there.
    project_id    TEXT REFERENCES projects(id) ON DELETE RESTRICT,
    from_version  INTEGER NOT NULL CHECK (from_version > 0),
    until_version INTEGER CHECK (until_version > from_version),
    ended_why     TEXT CHECK ((ended_why IS NULL) = (until_version IS NULL)),
    made_at       TEXT NOT NULL,
    ended_at      TEXT CHECK ((ended_at IS NULL) = (until_version IS NULL))
) STRICT;
CREATE INDEX idx_bot_notes ON bot_notes(bot_id, until_version);
CREATE UNIQUE INDEX uq_bot_specialty ON bot_notes(bot_id) WHERE kind = 'specialty' AND until_version IS NULL;

ALTER TABLE agents ADD COLUMN notes_version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE agents ADD COLUMN notes_tidied_at TEXT;
-- What the Bot was told about itself before this turn: a digest, and the notes by their IDs.
ALTER TABLE physical_sessions ADD COLUMN told_json TEXT CHECK (told_json IS NULL OR json_valid(told_json));
-- The Tasks whose history or results a Bot read in this turn.
ALTER TABLE physical_sessions ADD COLUMN read_tasks_json TEXT CHECK (read_tasks_json IS NULL OR json_valid(read_tasks_json));

INSERT INTO bot_notes(bot_id, kind, text, author, source_json, from_version, made_at)
SELECT id, 'specialty', persona_json->>'$.specialty', 'owner', '{"before":"notes had versions"}', 1, created_at
FROM agents WHERE kind = 'bot' AND persona_json->>'$.specialty' IS NOT NULL;
UPDATE agents SET notes_version = 1, persona_json = json_remove(persona_json, '$.specialty')
WHERE id IN (SELECT bot_id FROM bot_notes);
