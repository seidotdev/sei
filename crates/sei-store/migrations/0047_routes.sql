-- Where the model of this turn got what it was told, once that was known.
ALTER TABLE physical_sessions ADD COLUMN destination_json TEXT;
-- The permission by which this started without a person. A person who runs it themselves ends that.
ALTER TABLE work_items ADD COLUMN granted_by TEXT REFERENCES standing_grants(id) ON DELETE RESTRICT;

-- What a Bot may start by itself names all that it may run on, so a change to one of these ends nothing.
DROP TRIGGER trg_bots_model_changed;
CREATE TRIGGER trg_bots_model_changed AFTER UPDATE OF model_config_json ON agents
WHEN NEW.kind = 'bot' AND NEW.model_config_json IS NOT OLD.model_config_json
BEGIN
    UPDATE standing_grants SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'), revoked_reason = 'model_changed'
    WHERE bot_id = NEW.id AND revoked_at IS NULL AND NOT EXISTS (
        SELECT 1 FROM json_each(standing_grants.policy_json, '$.on') o
        WHERE o.value->>'$.provider' = NEW.model_config_json->>'$.provider'
          AND o.value->>'$.model' IS NEW.model_config_json->>'$.model');
END;

-- Nobody noted where these would send what they are told, so the user is asked again.
UPDATE standing_grants SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'), revoked_reason = 'destination_unknown'
WHERE revoked_at IS NULL AND grant_kind = 'auto_dispatch' AND (scope IN ('leaf_task', 'delegate') OR scope LIKE 'wrk_%');
