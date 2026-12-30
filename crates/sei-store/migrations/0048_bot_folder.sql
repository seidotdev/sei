-- The folder in which the owner edits the files of Bots with any editor. The Space keeps what counts;
-- this only says which version lies there, and what of the folder waits for the owner.
ALTER TABLE space_state ADD COLUMN folder_rev INTEGER NOT NULL DEFAULT 0;

CREATE TABLE bot_folder (
    -- Another one each time that something else waits, so that an answer is only for what was seen.
    id        TEXT NOT NULL UNIQUE,
    -- Without one it is a shared file.
    bot_id    TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    path      TEXT NOT NULL,
    -- The version that lies there. 0: none.
    placed    INTEGER NOT NULL DEFAULT 0,
    -- The last one that whoever saved there had surely read. Without one nobody knows.
    seen      INTEGER,
    -- Digest of what waits, as long as it waits. The text itself is only in the folder.
    held      TEXT,
    why       TEXT,
    -- Both changes fit together.
    fits      INTEGER NOT NULL DEFAULT 0 CHECK (fits IN (0, 1)),
    answer    TEXT CHECK (answer IN ('take', 'trust', 'both', 'keep')),
    -- Text of it was purged, so an editor may still have that.
    careful   INTEGER NOT NULL DEFAULT 0 CHECK (careful IN (0, 1)),
    -- Not yet gone from the disk.
    wipe      INTEGER NOT NULL DEFAULT 0 CHECK (wipe IN (0, 1)),
    -- Missing since then, in seconds.
    gone_at   INTEGER
) STRICT;
CREATE UNIQUE INDEX uq_bot_folder ON bot_folder(coalesce(bot_id, ''), path);
