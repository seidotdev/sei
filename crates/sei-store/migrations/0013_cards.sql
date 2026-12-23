-- Whether a person accepts what the Task delivered. Without that, a run that passed closes it.
ALTER TABLE work_items ADD COLUMN review INTEGER NOT NULL DEFAULT 1 CHECK (review IN (0, 1));
