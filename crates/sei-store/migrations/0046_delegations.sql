-- Work that somebody who works on a Task had others do, and whether that one waits for it. Who is in
-- charge of the work, and what it is a part of, says nothing about this.
CREATE TABLE delegations (
    work_item_id TEXT PRIMARY KEY REFERENCES work_items(id) ON DELETE CASCADE,
    by_work      TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    by_agent     TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    by_run       TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    -- The permission it goes by. Without one a person decides.
    grant_id     TEXT REFERENCES standing_grants(id) ON DELETE RESTRICT,
    until_at     TEXT NOT NULL,
    -- What the files of the one who asks were when that turn ended.
    files        TEXT REFERENCES checkpoints(id) ON DELETE SET NULL,
    -- 'asked' until that turn has ended. Nothing starts before.
    wait         TEXT NOT NULL DEFAULT 'asked' CHECK (wait IN ('asked','open','over')),
    -- How the wait ended.
    why          TEXT,
    told         INTEGER NOT NULL DEFAULT 0 CHECK (told IN (0,1)),
    -- The version that the one who asked was given, and the message that has its text.
    result       TEXT,
    told_in      TEXT,
    created_at   TEXT NOT NULL,
    CHECK (by_work<>work_item_id)
) STRICT;
CREATE INDEX idx_delegations_by_work ON delegations(by_work);
CREATE INDEX idx_delegations_by_run ON delegations(by_run);
CREATE INDEX idx_delegations_result ON delegations(result) WHERE result IS NOT NULL;
CREATE INDEX idx_delegations_until ON delegations(until_at) WHERE wait='open';
