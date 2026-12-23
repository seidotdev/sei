-- A paused Bot takes no turn, and nothing it is in charge of starts or goes on.
ALTER TABLE agents ADD COLUMN paused_at TEXT CHECK (paused_at IS NULL OR kind = 'bot');
-- Whether a person was at the screen when this was sent. Only the machine's own user can say so.
ALTER TABLE agent_queue_items ADD COLUMN attended INTEGER NOT NULL DEFAULT 0 CHECK (attended IN (0, 1));
-- The turn of a Bot that proposed this Task.
ALTER TABLE work_items ADD COLUMN proposed_in TEXT REFERENCES physical_sessions(id) ON DELETE SET NULL;
CREATE INDEX idx_work_items_proposed ON work_items(proposed_in) WHERE proposed_in IS NOT NULL;

-- What a Bot may start by itself holds for one project and one model, and ends with either.
CREATE TRIGGER trg_bot_projects_unbound AFTER DELETE ON bot_projects
BEGIN
    UPDATE standing_grants SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'), revoked_reason = 'project_unbound'
    WHERE bot_id = OLD.bot_id AND project_id = OLD.project_id AND revoked_at IS NULL;
END;
CREATE TRIGGER trg_bots_model_changed AFTER UPDATE OF model_config_json ON agents
WHEN NEW.kind = 'bot' AND NEW.model_config_json IS NOT OLD.model_config_json
BEGIN
    UPDATE standing_grants SET revoked_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'), revoked_reason = 'model_changed'
    WHERE bot_id = NEW.id AND revoked_at IS NULL;
END;
