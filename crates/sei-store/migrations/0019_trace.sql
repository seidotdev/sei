-- What a call to a model was for. Only `turn` is a turn of a Session or Bot; the others leave no
-- other trace.
ALTER TABLE usage_attempts ADD COLUMN purpose TEXT NOT NULL DEFAULT 'turn'
    CHECK (purpose IN ('turn', 'question', 'check', 'review', 'guess', 'tidy'));
-- Requests that went through Sei to the model, how many of them failed, and how long they waited
-- for the first byte in all. NULL where they did not go through Sei.
ALTER TABLE usage_attempts ADD COLUMN calls INTEGER CHECK (calls IS NULL OR calls >= 0);
ALTER TABLE usage_attempts ADD COLUMN calls_failed INTEGER CHECK (calls_failed IS NULL OR calls_failed >= 0);
ALTER TABLE usage_attempts ADD COLUMN calls_waited_ms INTEGER CHECK (calls_waited_ms IS NULL OR calls_waited_ms >= 0);
CREATE INDEX idx_usage_attempts_time ON usage_attempts(occurred_at);
