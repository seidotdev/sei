-- A file that somebody handed over for a message to come. Once that is sent, history names the file.
CREATE TABLE uploads (
  id TEXT PRIMARY KEY,
  -- The device, or nothing for the Space's own machine.
  device_id TEXT,
  name TEXT NOT NULL,
  media_type TEXT NOT NULL,
  bytes INTEGER NOT NULL CHECK (bytes > 0),
  blob_sha256 TEXT NOT NULL CHECK (length(blob_sha256) = 64),
  created_at TEXT NOT NULL
) STRICT;
-- The files that go with an input that waits.
ALTER TABLE agent_queue_items ADD COLUMN attachments_json TEXT
  CHECK (attachments_json IS NULL OR json_valid(attachments_json));
-- Who was signed in when a check of a harness was first relied on, as a digest.
ALTER TABLE harness_checks ADD COLUMN account TEXT;
