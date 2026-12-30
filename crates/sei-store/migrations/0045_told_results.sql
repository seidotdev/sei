-- What a conversation was told of the work that goes back to it, by its Bot or by Sei, so that it hears
-- of each once, and once more if that turns out to be wrong. No text of a result is kept here.
CREATE TABLE told_results (
    id           INTEGER PRIMARY KEY,
    work_item_id TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    agent_id     TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    what         TEXT NOT NULL CHECK (what IN ('done','wrong')),
    -- The version of the report, if there is one.
    result       TEXT,
    -- The rejected version that makes it wrong.
    because      TEXT,
    due_at       TEXT NOT NULL,
    told_at      TEXT,
    -- The message that said it.
    event_id     TEXT,
    UNIQUE (agent_id, work_item_id, what)
) STRICT;
CREATE INDEX idx_told_results_due ON told_results(due_at) WHERE told_at IS NULL;
