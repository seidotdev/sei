-- What plugins keep for themselves. It belongs to one installation: once that is removed, nothing
-- reads it before the user gives it to another one or clears it.
CREATE TABLE plugin_notes (
  plugin_id TEXT NOT NULL REFERENCES plugins(id),
  -- The version of the form that the plugin wrote it in.
  format INTEGER NOT NULL CHECK (format > 0),
  key TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 200),
  revision INTEGER NOT NULL CHECK (revision > 0),
  value_json TEXT NOT NULL CHECK (json_valid(value_json)),
  updated_at TEXT NOT NULL,
  PRIMARY KEY (plugin_id, format, key)
) STRICT, WITHOUT ROWID;
-- The last revision that was given to a note, so that none comes twice, not even after it was deleted.
ALTER TABLE plugins ADD COLUMN noted INTEGER NOT NULL DEFAULT 0;
