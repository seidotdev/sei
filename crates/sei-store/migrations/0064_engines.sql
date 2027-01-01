-- The copy of the harness, by the digest of its archive, that this conversation was last run with.
-- NULL: whatever the user had installed.
ALTER TABLE physical_sessions ADD COLUMN engine TEXT;
CREATE INDEX physical_sessions_native ON physical_sessions(native_session_id) WHERE native_session_id IS NOT NULL;
