ALTER TABLE timeline_events ADD COLUMN batch_request_sha256 BLOB
    CHECK (batch_request_sha256 IS NULL OR length(batch_request_sha256)=32);
DROP TRIGGER trg_timeline_events_no_update;
CREATE TRIGGER trg_timeline_events_no_update BEFORE UPDATE ON timeline_events
WHEN NEW.seq IS NOT OLD.seq OR NEW.id IS NOT OLD.id OR NEW.schema_version IS NOT OLD.schema_version
  OR NEW.segment_id IS NOT OLD.segment_id OR NEW.stream_seq IS NOT OLD.stream_seq
  OR NEW.batch_end_stream_seq IS NOT OLD.batch_end_stream_seq
  OR NEW.agent_id IS NOT OLD.agent_id OR NEW.channel IS NOT OLD.channel
  OR NEW.subagent_key IS NOT OLD.subagent_key OR NEW.acts_for_role IS NOT OLD.acts_for_role
  OR NEW.turn_id IS NOT OLD.turn_id OR NEW.causation_event_id IS NOT OLD.causation_event_id
  OR NEW.trace_id IS NOT OLD.trace_id
  OR NEW.physical_session_id IS NOT OLD.physical_session_id OR NEW.raw_event_id IS NOT OLD.raw_event_id
  OR NEW.actor_kind IS NOT OLD.actor_kind OR NEW.kind IS NOT OLD.kind
  OR NEW.is_state_block IS NOT OLD.is_state_block OR NEW.content_sha256 IS NOT OLD.content_sha256
  OR NEW.batch_request_sha256 IS NOT OLD.batch_request_sha256
  OR NEW.occurred_at IS NOT OLD.occurred_at
  OR NOT (OLD.codec <> 254 AND NEW.codec = 254 AND NEW.payload_json = '{}')
BEGIN
    SELECT RAISE(ABORT, 'timeline_events envelope is immutable');
END;
