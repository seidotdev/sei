-- A panel that somebody has open, the same one for all devices of the user. What was filled in is
-- not here.
CREATE TABLE panels (
  id TEXT PRIMARY KEY,
  -- Made by a plugin as it was then, or by an agent elsewhere in its conversation.
  plugin_id TEXT REFERENCES plugins(id),
  generation INTEGER,
  session_id TEXT REFERENCES agents(id),
  -- What its maker calls it.
  name TEXT NOT NULL,
  -- The way to describe panels that it began with, such as `a2ui@1.0`.
  interface TEXT,
  -- Stands for what is in it. Another one makes another revision.
  mark TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK (revision > 0),
  content_json TEXT NOT NULL CHECK (json_valid(content_json)),
  -- The same without anything filled in, for whoever cannot draw it.
  summary TEXT NOT NULL,
  wants_model INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  closed_at TEXT,
  CHECK ((plugin_id IS NULL) <> (session_id IS NULL)),
  CHECK ((plugin_id IS NULL) = (generation IS NULL))
) STRICT;
CREATE UNIQUE INDEX panels_of_plugin ON panels(plugin_id,name) WHERE closed_at IS NULL AND plugin_id IS NOT NULL;
CREATE UNIQUE INDEX panels_of_session ON panels(session_id,name) WHERE closed_at IS NULL AND session_id IS NOT NULL;

-- They count for ten minutes, so none is worth carrying over.
DROP TABLE plugin_buttons;
-- A button in a panel that somebody opened. It can be pressed once, by who opened it, and only
-- while nothing else was pressed in the panel.
CREATE TABLE panel_buttons (
  id TEXT PRIMARY KEY,
  panel_id TEXT NOT NULL REFERENCES panels(id),
  revision INTEGER NOT NULL,
  button_json TEXT NOT NULL CHECK (json_valid(button_json)),
  -- The device, or nothing for the Space's own machine.
  device_id TEXT,
  expires_at TEXT NOT NULL,
  pressed_at TEXT
) STRICT;
CREATE INDEX panel_buttons_expiry ON panel_buttons(expires_at);
CREATE INDEX panel_buttons_panel ON panel_buttons(panel_id);
