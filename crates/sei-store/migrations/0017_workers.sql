-- The device that a machine which runs Sessions for this Space connects as, and since when it takes
-- no more work. The Space's own machine has the second one too.
ALTER TABLE hosts ADD COLUMN device_id TEXT REFERENCES paired_devices(id) ON DELETE SET NULL;
ALTER TABLE hosts ADD COLUMN drained_at TEXT;
