-- The permission by which a Bot had this paused work tried again. It may do so once: this stays
-- until a step succeeded, also when the user has it tried again in between.
ALTER TABLE plugin_flows ADD COLUMN retried_by TEXT REFERENCES standing_grants(id) ON DELETE RESTRICT;
