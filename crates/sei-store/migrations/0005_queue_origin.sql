-- A deleted device clears origin_device_id, so its absence never means the local user.
ALTER TABLE agent_queue_items ADD COLUMN origin_local_uid INTEGER
    CHECK (origin_local_uid IS NULL OR (origin_local_uid BETWEEN 0 AND 4294967295 AND origin_device_id IS NULL));
-- Names only, checked again when the input is sent.
ALTER TABLE agent_queue_items ADD COLUMN pass_env_json TEXT;
