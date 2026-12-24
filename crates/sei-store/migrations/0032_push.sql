-- Phones that agreed to get notices while their application is asleep, by the name that the push
-- gateway gave to each. The phone's token is only kept there.
CREATE TABLE push_registrations (
  id TEXT PRIMARY KEY CHECK (id<>''),
  device_id TEXT NOT NULL REFERENCES paired_devices(id) ON DELETE RESTRICT,
  provider TEXT NOT NULL CHECK (provider IN ('apns','fcm')),
  gateway TEXT NOT NULL CHECK (gateway<>''),
  -- The Space's key at that time. A Space with another one cannot use this registration.
  space_key TEXT NOT NULL,
  -- With the Space's key, this gives the one that signs for this registration alone.
  salt TEXT NOT NULL,
  -- What notices are sealed for. The device keeps it apart from the key of its connection.
  push_key TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('pending','active','retired')),
  -- Counts what the gateway was asked, so that nothing counts twice there.
  seq INTEGER NOT NULL DEFAULT 0,
  -- What the phone was told of already.
  told_json TEXT CHECK (told_json IS NULL OR json_valid(told_json)),
  since TEXT NOT NULL
) STRICT;
CREATE UNIQUE INDEX push_registrations_one_each ON push_registrations(device_id) WHERE state<>'retired';
-- However a device loses its access, it gets nothing more from that moment on.
CREATE TRIGGER push_registrations_end_with_access AFTER UPDATE OF revoked_at ON paired_devices
WHEN NEW.revoked_at IS NOT NULL BEGIN
  UPDATE push_registrations SET state='retired',told_json=NULL,since=strftime('%Y-%m-%dT%H:%M:%fZ','now')
   WHERE device_id=NEW.id AND state<>'retired';
END;
