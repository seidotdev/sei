-- What a process was seen to do is looked up each time a turn starts or the feed is shown. Without
-- this, each of these read the whole history.
CREATE INDEX idx_timeline_observed ON timeline_events(physical_session_id, seq)
    WHERE kind = 'execution.observed';
