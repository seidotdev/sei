-- How many delivery Tasks of a Goal may be open at once, and how many may wait for approval.
ALTER TABLE work_items ADD COLUMN max_open INTEGER CHECK (max_open IS NULL OR (kind = 'goal' AND max_open >= 0));
ALTER TABLE work_items ADD COLUMN max_drafts INTEGER CHECK (max_drafts IS NULL OR (kind = 'goal' AND max_drafts >= 0));
