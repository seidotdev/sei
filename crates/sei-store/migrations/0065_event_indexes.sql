-- Each index that an event is in costs a page for each commit. By turn, only what belongs to one. By
-- Agent, only the two rare kinds that are looked up so; the rest is found through its turns.
DROP INDEX idx_timeline_session_kind;
DROP INDEX idx_timeline_agent_kind;
CREATE INDEX idx_timeline_session_kind ON timeline_events(physical_session_id, kind) WHERE physical_session_id IS NOT NULL;
CREATE INDEX idx_timeline_agent_kind ON timeline_events(agent_id, kind) WHERE kind = 'branch.created' OR kind = 'checkpoint';
