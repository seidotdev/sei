-- The exact versions that a Task works from. A newer version of one changes nothing here: somebody has
-- to choose it.
CREATE TABLE work_inputs (
    work_item_id TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    artifact_id  TEXT NOT NULL,
    version      INTEGER NOT NULL,
    digest       TEXT NOT NULL,
    -- The Task that handed it in.
    from_id      TEXT NOT NULL,
    -- A Bot chose it, so it counts only while agents may read it.
    by_bot       INTEGER NOT NULL CHECK (by_bot IN (0,1)),
    -- A person said that it has to be this version.
    fixed        INTEGER NOT NULL CHECK (fixed IN (0,1)),
    PRIMARY KEY (work_item_id, artifact_id)
) WITHOUT ROWID;
CREATE INDEX idx_work_inputs_of ON work_inputs(artifact_id, version);
