INSERT INTO segments(segment_id,segment_uuid,created_at) VALUES(1,'one','now'),(2,'two','now');
INSERT INTO segment_paths VALUES(1,1,NULL),(2,2,NULL);
INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at) VALUES
('agt_01ARZ3NDEKTSV4RRFFQ69G5FAV','bot',1,'a','{}','now','now'),
('agt_01ARZ3NDEKTSV4RRFFQ69G5FAW','bot',2,'b','{}','now','now');
INSERT INTO physical_sessions(id,agent_id,ordinal,provider,native_session_id,status,created_at,updated_at) VALUES
('psn_1','agt_01ARZ3NDEKTSV4RRFFQ69G5FAV',1,'a','same','closed','now','now'),
('psn_2','agt_01ARZ3NDEKTSV4RRFFQ69G5FAV',2,'a','same','failed','now','now'),
('psn_3','agt_01ARZ3NDEKTSV4RRFFQ69G5FAV',3,'b','different','closed','now','now');
INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at,raw_event_id,physical_session_id)
SELECT 'evt_' || ordinal, CASE ordinal WHEN 3 THEN 2 ELSE 1 END, ordinal, ordinal, agent_id, 'cli', 'owner', 'system',
    CASE ordinal WHEN 1 THEN 'native.confirmed' WHEN 2 THEN 'handoff' ELSE 'native.confirmed' END,
    CASE ordinal WHEN 2 THEN '{"phase":"delivered","handoff_id":"h","target_native_id":"same"}'
        ELSE '{"ranges":[{"segment_id":1,"from_stream_seq":1,"to_stream_seq":1,"mode":"native"}],"evidence":"turn_ack"}' END,
    'example', 'now', NULL, id FROM physical_sessions;
