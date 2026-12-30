-- When the conversation of the lead itself has to look at this, since a look beside it did not settle it.
ALTER TABLE coordination_duties ADD COLUMN light_at TEXT;

-- Up to where a Bot's notes were tidied up with what its owner said, and how that went.
ALTER TABLE agents ADD COLUMN tidy_json TEXT CHECK (tidy_json IS NULL OR json_type(tidy_json) = 'object');
-- What was said and noted before this version is not read again.
UPDATE agents SET tidy_json = json_object('through', (SELECT coalesce(max(seq), 0) FROM timeline_events),
  'note', (SELECT coalesce(max(id), 0) FROM bot_notes)) WHERE kind = 'bot';
