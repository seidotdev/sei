-- Every Agent has one Session. Its ID comes from that of the Agent, so there is never one without the
-- other, nor two of one.
ALTER TABLE agents ADD COLUMN session_id TEXT GENERATED ALWAYS AS ('ses_' || substr(id, 5)) VIRTUAL;
CREATE UNIQUE INDEX idx_agents_session ON agents(session_id);

-- Where in the history of the Agent that made it a Session hangs, and its number among those that were
-- made there. `origin_seq` stays when that history is archived.
ALTER TABLE agents ADD COLUMN origin_event_id TEXT;
ALTER TABLE agents ADD COLUMN origin_seq INTEGER;
ALTER TABLE agents ADD COLUMN origin_ordinal INTEGER CHECK (origin_ordinal IS NULL OR origin_ordinal >= 0);
CREATE UNIQUE INDEX idx_agents_origin ON agents(origin_event_id, origin_ordinal) WHERE origin_event_id IS NOT NULL;
CREATE INDEX idx_agents_parent ON agents(parent_agent_id) WHERE parent_agent_id IS NOT NULL;
-- Nobody can prove which Agent made it. It can be read, but it is no part of the forest: nothing runs in
-- it, and `parent_agent_id` only keeps what the old column said.
ALTER TABLE agents ADD COLUMN legacy_isolated INTEGER NOT NULL DEFAULT 0 CHECK (legacy_isolated IN (0, 1));

DROP TRIGGER trg_agents_session_parent_bot_ins;
DROP TRIGGER trg_agents_session_parent_bot_upd;

-- `parent_agent_id` was whoever is in charge now, and went along when a Task was given to another Bot.
-- From here on it is who made the Session. The receipt of the first run says who that was. A Session that
-- never had a Task was never given to anybody else.
UPDATE agents SET legacy_isolated=1
WHERE kind='session' AND (EXISTS(SELECT 1 FROM runs r WHERE r.agent_id=agents.id)
  OR EXISTS(SELECT 1 FROM work_items w WHERE w.bound_agent_id=agents.id));
UPDATE agents SET parent_agent_id=made.lead, legacy_isolated=0
FROM (
    SELECT f.agent_id AS session, x.lead AS lead
    FROM (SELECT agent_id, id, min(admitted_at || id) FROM runs WHERE agent_id IS NOT NULL GROUP BY agent_id) f
    JOIN (SELECT response_json->>'$.run_id' AS run, response_json->>'$.session.coordinator_id' AS lead,
            response_json->>'$.session.session_id' AS session, min(seq)
          FROM rpc_idempotency_receipts WHERE kind='run_lifetime' AND response_json IS NOT NULL AND json_valid(response_json)
          GROUP BY 1) x ON x.run=f.id AND x.session=f.agent_id
    JOIN agents b ON b.id=x.lead
) made
WHERE agents.id=made.session AND agents.kind='session';
UPDATE agent_queue_items SET status='paused' WHERE status='pending' AND agent_id IN (SELECT id FROM agents WHERE legacy_isolated=1);

-- The Task of such a Session gets another one when it next runs.
DROP TRIGGER trg_work_items_binding_immutable;
CREATE TRIGGER trg_work_items_binding_immutable BEFORE UPDATE OF bound_agent_id ON work_items
WHEN OLD.bound_agent_id IS NOT NULL AND NEW.bound_agent_id IS NOT OLD.bound_agent_id
  AND (NEW.bound_agent_id IS NULL OR NOT EXISTS(SELECT 1 FROM agents a WHERE a.id=OLD.bound_agent_id AND a.legacy_isolated=1))
BEGIN
    SELECT RAISE(ABORT, 'work_items.bound_agent_id is immutable once set');
END;
CREATE TRIGGER trg_agents_isolated_start BEFORE INSERT ON physical_sessions
WHEN EXISTS(SELECT 1 FROM agents a WHERE a.id=NEW.agent_id AND a.legacy_isolated=1)
BEGIN
    SELECT RAISE(ABORT, 'nobody can prove which Agent made this Session, so nothing runs in it');
END;

CREATE TRIGGER trg_agents_made_ins BEFORE INSERT ON agents
WHEN CASE NEW.kind WHEN 'bot' THEN NEW.parent_agent_id IS NOT NULL OR NEW.origin_event_id IS NOT NULL
  ELSE NEW.parent_agent_id IS NEW.id OR NEW.legacy_isolated<>0
    OR NOT EXISTS(SELECT 1 FROM timeline_events e WHERE e.id=NEW.origin_event_id AND e.agent_id=NEW.parent_agent_id AND e.seq=NEW.origin_seq)
    OR NEW.origin_ordinal IS NOT (SELECT coalesce(max(a.origin_ordinal)+1,0) FROM agents a WHERE a.origin_event_id=NEW.origin_event_id) END
BEGIN
    SELECT RAISE(ABORT, 'a Bot is made by nobody, and a Session at the next place of an event of the Agent that makes it');
END;

CREATE TRIGGER trg_agents_made_upd BEFORE UPDATE OF id, parent_agent_id, origin_event_id, origin_seq, origin_ordinal, legacy_isolated ON agents
WHEN NEW.id IS NOT OLD.id OR NEW.parent_agent_id IS NOT OLD.parent_agent_id OR NEW.origin_event_id IS NOT OLD.origin_event_id
  OR NEW.origin_seq IS NOT OLD.origin_seq OR NEW.origin_ordinal IS NOT OLD.origin_ordinal OR NEW.legacy_isolated IS NOT OLD.legacy_isolated
BEGIN
    SELECT RAISE(ABORT, 'what made an Agent never changes');
END;

-- An archived Session may have been made by another Session too.
DROP TRIGGER trg_timeline_events_no_delete;
CREATE TRIGGER trg_timeline_events_no_delete BEFORE DELETE ON timeline_events
WHEN NOT EXISTS (
    SELECT 1 FROM session_seals s
    JOIN agents a ON a.id = s.agent_id
    WHERE a.id = OLD.agent_id AND a.kind = 'session' AND a.status = 'archived'
      AND a.head_segment_id = OLD.segment_id AND s.segment_id = OLD.segment_id
      AND OLD.seq BETWEEN s.first_seq AND s.last_seq AND OLD.stream_seq <= s.last_stream_seq
      AND NOT EXISTS (SELECT 1 FROM segments own WHERE own.segment_id = OLD.segment_id AND own.parent_id IS NOT NULL)
      AND NOT EXISTS (
          SELECT 1 FROM segment_paths p JOIN agents child ON child.head_segment_id = p.segment_id
          WHERE p.member_id = OLD.segment_id AND child.id <> a.id AND child.deleted_at IS NULL
            AND (p.end_seq IS NULL OR p.end_seq > 0)
      )
      AND s.purged_at IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'only a sealed archived Session can leave the hot database');
END;

-- Guidance is for one turn. Once that is over it stays as a draft, and nothing sends it by itself.
ALTER TABLE agent_queue_items ADD COLUMN expected_turn_id TEXT REFERENCES physical_sessions(id);
UPDATE agent_queue_items SET expected_turn_id=(SELECT active_physical_session_id FROM agents a WHERE a.id=agent_id)
WHERE urgency='steer' AND status='pending';

-- Where the one who asked for it did so.
ALTER TABLE delegations ADD COLUMN asked_in TEXT;

-- Which Task an entry of the history is of.
CREATE INDEX idx_run_attempts_turn ON run_attempts(physical_session_id) WHERE physical_session_id IS NOT NULL;

-- A Session had the ID of its Agent.
UPDATE rpc_idempotency_receipts SET response_json=replace(response_json,'session_id":"agt_','session_id":"ses_')
WHERE instr(response_json,'session_id":"agt_')>0;
UPDATE workspace_surfaces SET meta_json=replace(meta_json,'session_id":"agt_','session_id":"ses_')
WHERE instr(meta_json,'session_id":"agt_')>0;

-- What a harness calls its own thread or session is one thing: the native session a turn ran in.
UPDATE physical_sessions SET native_thread_id=native_session_id WHERE native_thread_id IS NULL AND native_session_id IS NOT NULL;
ALTER TABLE physical_sessions DROP COLUMN native_session_id;
ALTER TABLE physical_sessions RENAME COLUMN native_thread_id TO native_session_id;
