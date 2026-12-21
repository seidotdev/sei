CREATE TABLE connectors (
    id                  TEXT PRIMARY KEY CHECK (id LIKE 'con_%'),
    owner_bot_id        TEXT REFERENCES agents(id) ON DELETE SET NULL,
    kind                TEXT NOT NULL CHECK (kind IN ('slack', 'telegram', 'discord', 'lark', 'github', 'linear', 'email', 'webhook', 'mcp')),
    place_name          TEXT,
    auth_ref            TEXT NOT NULL,
    filter_config_json  TEXT,
    status              TEXT NOT NULL DEFAULT 'disconnected' CHECK (status IN ('connected', 'disconnected', 'error')),
    last_event_at       TEXT,
    created_at          TEXT NOT NULL
) STRICT;

CREATE TABLE channel_bindings (
    id                   TEXT PRIMARY KEY CHECK (id LIKE 'chn_%'),
    connector_id         TEXT NOT NULL REFERENCES connectors(id) ON DELETE CASCADE,
    external_thread_key  TEXT NOT NULL,
    place_label          TEXT,
    target_agent_id      TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    acts_for_role        TEXT NOT NULL CHECK (acts_for_role IN ('owner', 'member', 'unknown')),
    acts_for_json        TEXT NOT NULL,
    reply_mode           TEXT NOT NULL DEFAULT 'draft_only' CHECK (reply_mode IN ('draft_only', 'silent')),
    last_delivery_key    TEXT,
    updated_at           TEXT NOT NULL,
    UNIQUE (connector_id, external_thread_key)
) STRICT;

CREATE TRIGGER trg_channel_bindings_no_bot_reply_ins BEFORE INSERT ON channel_bindings
WHEN NEW.reply_mode <> 'silent' AND EXISTS (SELECT 1 FROM agents a WHERE a.id = NEW.target_agent_id AND a.kind = 'bot')
BEGIN
    SELECT RAISE(ABORT, 'channel_bindings non-silent mode cannot target a Bot primary dialogue');
END;

CREATE TRIGGER trg_channel_bindings_no_bot_reply_upd BEFORE UPDATE OF target_agent_id, reply_mode ON channel_bindings
WHEN NEW.reply_mode <> 'silent' AND EXISTS (SELECT 1 FROM agents a WHERE a.id = NEW.target_agent_id AND a.kind = 'bot')
BEGIN
    SELECT RAISE(ABORT, 'channel_bindings non-silent mode cannot target a Bot primary dialogue');
END;

CREATE TABLE effect_receipts (
    id                 TEXT PRIMARY KEY CHECK (id LIKE 'eff_%'),
    operation_id       TEXT NOT NULL UNIQUE,
    work_item_id       TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    run_id             TEXT REFERENCES runs(id) ON DELETE RESTRICT,
    agent_id           TEXT REFERENCES agents(id) ON DELETE RESTRICT,
    connector_id       TEXT REFERENCES connectors(id) ON DELETE RESTRICT,
    channel_key        TEXT,
    action             TEXT NOT NULL,
    destination        TEXT NOT NULL,
    request_sha256     TEXT NOT NULL CHECK (length(request_sha256) = 64),
    payload_json       TEXT NOT NULL,
    grant_ref          TEXT,
    state              TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'sending', 'sent', 'failed', 'unknown', 'dropped', 'withdrawn')),
    attempts           INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at    TEXT,
    external_ref       TEXT,
    receipt_json       TEXT,
    last_error         TEXT,
    created_at         TEXT NOT NULL,
    updated_at         TEXT NOT NULL
) STRICT;
CREATE INDEX idx_effect_receipts_outbox ON effect_receipts(connector_id, channel_key, state, next_attempt_at)
    WHERE state IN ('pending', 'sending', 'unknown');
CREATE INDEX idx_effect_receipts_unsettled ON effect_receipts(agent_id, state)
    WHERE state IN ('pending', 'sending', 'unknown');

CREATE TABLE standing_grants (
    id                 TEXT PRIMARY KEY CHECK (id LIKE 'grt_%'),
    bot_id             TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    project_id         TEXT REFERENCES projects(id) ON DELETE RESTRICT,
    scope              TEXT NOT NULL,
    model              TEXT NOT NULL,
    grant_kind         TEXT NOT NULL CHECK (grant_kind IN ('auto_dispatch', 'standing_merge', 'outbound_action')),
    policy_json        TEXT NOT NULL,
    granted_by_member  TEXT NOT NULL,
    granted_by_device  TEXT REFERENCES paired_devices(id) ON DELETE RESTRICT,
    expires_at         TEXT NOT NULL,
    revoked_at         TEXT,
    revoked_reason     TEXT,
    suspended_at       TEXT,
    created_at         TEXT NOT NULL
) STRICT;
CREATE INDEX idx_standing_grants_active ON standing_grants(bot_id, project_id, scope, model)
    WHERE revoked_at IS NULL AND suspended_at IS NULL;

CREATE TRIGGER trg_standing_grants_row_immutable BEFORE UPDATE ON standing_grants
WHEN NEW.id IS NOT OLD.id OR NEW.bot_id IS NOT OLD.bot_id OR NEW.project_id IS NOT OLD.project_id
  OR NEW.scope IS NOT OLD.scope OR NEW.model IS NOT OLD.model
  OR NEW.grant_kind IS NOT OLD.grant_kind OR NEW.policy_json IS NOT OLD.policy_json
  OR NEW.granted_by_member IS NOT OLD.granted_by_member OR NEW.granted_by_device IS NOT OLD.granted_by_device
  OR NEW.expires_at IS NOT OLD.expires_at OR NEW.created_at IS NOT OLD.created_at
  OR (OLD.revoked_at IS NOT NULL AND (NEW.revoked_at IS NOT OLD.revoked_at OR NEW.revoked_reason IS NOT OLD.revoked_reason
                                      OR NEW.suspended_at IS NOT OLD.suspended_at))
BEGIN
    SELECT RAISE(ABORT, 'standing_grants rows are immutable except one-way revoke and suspend/resume before revoke');
END;
CREATE TRIGGER trg_standing_grants_no_delete BEFORE DELETE ON standing_grants
BEGIN
    SELECT RAISE(ABORT, 'standing_grants rows are never physically deleted');
END;
CREATE TRIGGER trg_effect_receipts_no_delete BEFORE DELETE ON effect_receipts
BEGIN
    SELECT RAISE(ABORT, 'effect_receipts rows are never physically deleted');
END;

CREATE TABLE budget_ledgers (
    scope_kind             TEXT NOT NULL CHECK (scope_kind IN ('api_key_daily', 'bot_sub', 'work_item')),
    scope_id               TEXT NOT NULL,
    window_key             TEXT NOT NULL,
    limit_microusd         INTEGER NOT NULL CHECK (limit_microusd >= 0),
    spent_microusd         INTEGER NOT NULL DEFAULT 0 CHECK (spent_microusd >= 0),
    has_unknown            INTEGER NOT NULL DEFAULT 0 CHECK (has_unknown IN (0, 1)),
    updated_at             TEXT NOT NULL,
    PRIMARY KEY (scope_kind, scope_id, window_key)
) STRICT, WITHOUT ROWID;

CREATE TABLE usage_attempts (
    attempt_id             TEXT PRIMARY KEY,
    agent_id               TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    work_item_id           TEXT REFERENCES work_items(id) ON DELETE RESTRICT,
    run_id                 TEXT REFERENCES runs(id) ON DELETE RESTRICT,
    provider               TEXT NOT NULL,
    model                  TEXT NOT NULL,
    account_fingerprint    TEXT,
    input_tokens           INTEGER CHECK (input_tokens IS NULL OR input_tokens >= 0),
    output_tokens          INTEGER CHECK (output_tokens IS NULL OR output_tokens >= 0),
    cached_tokens          INTEGER CHECK (cached_tokens IS NULL OR cached_tokens >= 0),
    cost_microusd          INTEGER CHECK (cost_microusd IS NULL OR cost_microusd >= 0),
    usage_status           TEXT NOT NULL CHECK (usage_status IN ('reported', 'estimated', 'missing')),
    occurred_at            TEXT NOT NULL
) STRICT;
CREATE INDEX idx_usage_attempts_scope ON usage_attempts(work_item_id, agent_id, occurred_at);

-- A legacy catalog row alone cannot authorize removal of permanent history.
DROP TRIGGER trg_timeline_events_no_delete;
CREATE TRIGGER trg_timeline_events_no_delete BEFORE DELETE ON timeline_events
WHEN NOT EXISTS (
    SELECT 1 FROM session_seals s
    JOIN agents a ON a.id = s.agent_id
    JOIN agents parent ON parent.id = a.parent_agent_id AND parent.kind = 'bot'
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
