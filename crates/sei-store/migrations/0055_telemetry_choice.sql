-- Whether the Owner turned product telemetry off. It is here, and not only beside this database, so
-- that it goes wherever the Space goes.
ALTER TABLE space_state ADD COLUMN telemetry_off INTEGER NOT NULL DEFAULT 0 CHECK (telemetry_off IN (0, 1));
