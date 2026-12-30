-- What a Task or a Goal goes back to. Of one that was made before this there is no row, because nobody
-- knows any more, and nothing is put in its place.
CREATE TABLE work_origins (
    id            INTEGER PRIMARY KEY,
    work_item_id  TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    kind          TEXT NOT NULL CHECK (kind IN ('person','message','work','channel','program','plugin')),
    -- The event, the other work, the channel, or the name.
    ref           TEXT,
    -- In whose conversation the message is.
    agent_id      TEXT REFERENCES agents(id) ON DELETE CASCADE,
    -- It is what the work was made for, and not only something that was said later.
    began         INTEGER NOT NULL CHECK (began IN (0,1)),
    -- What of the message the Task repeats word for word.
    quote         TEXT,
    -- The revision that lost those words, because the message was erased.
    gone_revision INTEGER,
    created_at    TEXT NOT NULL,
    CHECK ((kind='message') = (agent_id IS NOT NULL))
);
CREATE INDEX idx_work_origins_item ON work_origins(work_item_id);
CREATE INDEX idx_work_origins_ref ON work_origins(ref);
