-- What a Task is for, if it is not ordinary work: `reads` looks at the code of one commit and can do
-- nothing else, `tries` works in a sandbox whose files are never delivered.
ALTER TABLE work_items ADD COLUMN way TEXT CHECK (way IS NULL OR way IN ('reads','tries'));
-- Tasks with the same one are asked the same, and do not see each other's results until each is done.
ALTER TABLE work_items ADD COLUMN apart TEXT;
-- Who was named to do it, the commit that it began at, and what a group was asked.
ALTER TABLE work_items ADD COLUMN way_json TEXT CHECK (way_json IS NULL OR json_valid(way_json));
CREATE INDEX idx_work_items_apart ON work_items(apart) WHERE apart IS NOT NULL;
-- What a Task would like to know from another one, and does not wait for.
CREATE TABLE work_refs (
    work_item_id TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    refers_to    TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    PRIMARY KEY (work_item_id, refers_to),
    CHECK (work_item_id <> refers_to)
) WITHOUT ROWID;
CREATE INDEX idx_work_refs_to ON work_refs(refers_to);
