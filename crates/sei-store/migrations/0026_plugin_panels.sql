-- A button in a panel that somebody opened. It can be pressed once, by who opened it.
CREATE TABLE plugin_buttons (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL REFERENCES plugins(id),
  generation INTEGER NOT NULL,
  panel TEXT NOT NULL,
  -- What the plugin showed, and what the button was in it.
  revision TEXT NOT NULL,
  button_json TEXT NOT NULL CHECK (json_valid(button_json)),
  -- The device, or nothing for the Space's own machine.
  device_id TEXT,
  expires_at TEXT NOT NULL,
  pressed_at TEXT
) STRICT;
CREATE INDEX plugin_buttons_expiry ON plugin_buttons(expires_at);
