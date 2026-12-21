CREATE TABLE session_seals (
    seal_id             TEXT PRIMARY KEY CHECK (seal_id LIKE 'sel_%'),
    agent_id            TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    schema_version      INTEGER NOT NULL DEFAULT 1,
    max_schema_version  INTEGER NOT NULL DEFAULT 1,
    segment_id          INTEGER NOT NULL REFERENCES segments(segment_id) ON DELETE RESTRICT,
    first_seq           INTEGER NOT NULL,
    last_seq            INTEGER NOT NULL CHECK (last_seq >= first_seq),
    last_stream_seq     INTEGER NOT NULL CHECK (last_stream_seq >= 0),
    event_count         INTEGER NOT NULL CHECK (event_count >= 0),
    step_count          INTEGER NOT NULL CHECK (step_count >= 0),
    signal_count        INTEGER NOT NULL CHECK (signal_count >= 0),
    blob_key            TEXT NOT NULL UNIQUE,
    byte_len            INTEGER NOT NULL CHECK (byte_len > 0),
    sha256              TEXT NOT NULL CHECK (length(sha256) = 64),
    title               TEXT NOT NULL,
    final_report_md     TEXT,
    blob_refs_json      TEXT NOT NULL DEFAULT '[]',
    outcome             TEXT NOT NULL,
    usage_json          TEXT NOT NULL,
    sealed_at           TEXT NOT NULL,
    purged_at           TEXT,
    UNIQUE (agent_id, first_seq)
) STRICT;
CREATE INDEX idx_session_seals_segment_seq ON session_seals(segment_id, first_seq, last_seq);

CREATE TRIGGER trg_session_seals_no_update BEFORE UPDATE ON session_seals
WHEN NOT (
    NEW.seal_id IS OLD.seal_id
    AND NEW.agent_id IS OLD.agent_id AND NEW.schema_version IS OLD.schema_version
    AND NEW.max_schema_version IS OLD.max_schema_version
    AND NEW.segment_id IS OLD.segment_id AND NEW.first_seq IS OLD.first_seq AND NEW.last_seq IS OLD.last_seq
    AND NEW.last_stream_seq IS OLD.last_stream_seq
    AND NEW.event_count IS OLD.event_count
    AND NEW.step_count IS OLD.step_count AND NEW.signal_count IS OLD.signal_count
    AND NEW.outcome IS OLD.outcome AND NEW.usage_json IS OLD.usage_json AND NEW.sealed_at IS OLD.sealed_at
    AND OLD.purged_at IS NULL AND NEW.purged_at IS NOT NULL
    AND NEW.title = '' AND NEW.final_report_md IS NULL
    AND NEW.blob_key IS OLD.blob_key AND NEW.byte_len IS OLD.byte_len AND NEW.sha256 IS OLD.sha256
    AND NEW.blob_refs_json IS OLD.blob_refs_json
)
BEGIN
    SELECT RAISE(ABORT, 'session_seals rows are immutable except for whole-seal purge');
END;

CREATE TRIGGER trg_session_seals_no_delete BEFORE DELETE ON session_seals
BEGIN
    SELECT RAISE(ABORT, 'session_seals rows are never deleted');
END;

DROP TRIGGER trg_timeline_events_no_delete;
CREATE TRIGGER trg_timeline_events_no_delete BEFORE DELETE ON timeline_events
WHEN NOT EXISTS (SELECT 1 FROM session_seals s
                 WHERE s.segment_id = OLD.segment_id AND OLD.seq BETWEEN s.first_seq AND s.last_seq)
BEGIN
    SELECT RAISE(ABORT, 'timeline_events rows leave the hot DB only through a session seal');
END;
