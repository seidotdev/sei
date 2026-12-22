-- What the turn's last model request took up in the model's window, and how big that window is.
ALTER TABLE usage_attempts ADD COLUMN context_tokens INTEGER CHECK (context_tokens IS NULL OR context_tokens >= 0);
ALTER TABLE usage_attempts ADD COLUMN context_window INTEGER CHECK (context_window IS NULL OR context_window > 0);
-- How long the turn ran without waiting for a tool.
ALTER TABLE usage_attempts ADD COLUMN model_ms INTEGER CHECK (model_ms IS NULL OR model_ms >= 0);
