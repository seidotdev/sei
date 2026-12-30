-- The Markdown files of Bots, one row for each version. What a Bot is for and its notes are in
-- bot_notes, and only look like files.
CREATE TABLE bot_files (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    -- Without one it is shared, and only the Bots in bot_file_shares may read it.
    bot_id      TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    path        TEXT NOT NULL CHECK ((path GLOB 'shared/*') = (bot_id IS NULL)),
    version     INTEGER NOT NULL CHECK (version > 0),
    -- Without one it was deleted in this version.
    text        TEXT,
    source_json TEXT NOT NULL CHECK (json_valid(source_json)),
    made_at     TEXT NOT NULL
) STRICT;
CREATE UNIQUE INDEX uq_bot_files ON bot_files(coalesce(bot_id, ''), path, version);

CREATE TABLE bot_file_shares (
    bot_id      TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    path        TEXT NOT NULL,
    -- Only this version. Without one it is always the newest.
    version     INTEGER,
    given_at    TEXT NOT NULL,
    PRIMARY KEY (bot_id, path)
) STRICT;

-- What a Bot would like its owner to change in its rules. It is gone once it was answered.
CREATE TABLE bot_rule_wishes (
    id          TEXT PRIMARY KEY,
    bot_id      TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    path        TEXT NOT NULL CHECK (path IN ('AGENTS.md', 'SOUL.md')),
    -- The version that it is a change of, 0 if there is none.
    base        INTEGER NOT NULL,
    text        TEXT NOT NULL,
    why         TEXT NOT NULL,
    turn_id     TEXT NOT NULL REFERENCES physical_sessions(id) ON DELETE RESTRICT,
    made_at     TEXT NOT NULL,
    UNIQUE (bot_id, path)
) STRICT;
