-- Whether a turn was paid for by a plan. A daily limit on spending does not count those.
ALTER TABLE usage_attempts ADD COLUMN subscription INTEGER NOT NULL DEFAULT 0 CHECK (subscription IN (0, 1));
ALTER TABLE physical_sessions ADD COLUMN subscription INTEGER NOT NULL DEFAULT 0 CHECK (subscription IN (0, 1));
-- How many turns in a row ended because the model said nothing for too long.
ALTER TABLE agents ADD COLUMN timeouts INTEGER NOT NULL DEFAULT 0 CHECK (timeouts >= 0);

-- A turn has one row, so it counts once. There is a ledger only where there is a limit; what was
-- used before that is counted when it is opened.
CREATE TRIGGER trg_usage_attempts_ledgers AFTER INSERT ON usage_attempts
BEGIN
    UPDATE budget_ledgers SET spent_microusd = spent_microusd + coalesce(NEW.cost_microusd, 0),
        has_unknown = max(has_unknown, NEW.cost_microusd IS NULL), updated_at = NEW.occurred_at
    WHERE (scope_kind = 'work_item' AND window_key = 'lifetime'
           AND scope_id IN (NEW.work_item_id, (SELECT goal_id FROM work_items WHERE id = NEW.work_item_id)))
       OR (scope_kind = 'api_key_daily' AND NEW.subscription = 0
           AND window_key = substr(NEW.occurred_at, 1, 10));
END;
