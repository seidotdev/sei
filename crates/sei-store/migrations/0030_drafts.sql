-- The data of an open panel as its maker has it, which what is filled in is compared with.
ALTER TABLE panels ADD COLUMN model_json TEXT CHECK (model_json IS NULL OR json_valid(model_json));
-- That its maker gets all that is filled in: who that is, and what of it.
ALTER TABLE panels ADD COLUMN allows_json TEXT CHECK (allows_json IS NULL OR json_valid(allows_json));

-- What was filled in in a panel and is not sent yet, by all devices of the user together. It is
-- deleted when it is sent or cleared, and another one has another ID.
CREATE TABLE panel_drafts (
  id TEXT PRIMARY KEY,
  panel_id TEXT NOT NULL UNIQUE REFERENCES panels(id) ON DELETE CASCADE,
  revision INTEGER NOT NULL CHECK (revision > 0),
  -- What differs from the data of the panel, the oldest change first.
  changes_json TEXT NOT NULL CHECK (json_valid(changes_json)),
  -- What did not go together with what was there. Nothing is sent before each of them is settled.
  conflicts_json TEXT NOT NULL CHECK (json_valid(conflicts_json)),
  -- The last edits by the key that they came with, so that one that comes again counts once.
  seen_json TEXT NOT NULL CHECK (json_valid(seen_json)),
  updated_at TEXT NOT NULL
) STRICT;
