-- Whether a Task's Session goes on with its pull request by itself. NULL is as its project says.
ALTER TABLE work_items ADD COLUMN follows_pull INTEGER CHECK (follows_pull IN (0, 1));
