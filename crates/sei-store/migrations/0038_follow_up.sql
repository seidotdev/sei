-- Nobody kept for which project a channel was before.
UPDATE connectors SET filter_config_json=json_set(filter_config_json,'$.since',
    (SELECT coalesce(max(seq),0) FROM rpc_idempotency_receipts)) WHERE kind<>'mcp';
-- What Sei named itself has no view of an event. A service must not be able to give the same name.
UPDATE rpc_idempotency_receipts SET caller_key=caller_key||'/own'
WHERE kind='webhook_replay' AND json_type(response_json)='null'
  AND caller_key IN (SELECT id FROM connectors WHERE kind IN ('github','webhook'));
-- What came of nothing left no such name, but what it said is known. GitHub says the same again when
-- it tells of the same. Another service may say the same of two things.
INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
SELECT r.kind,r.caller_key||'/own','body:'||(r.response_json->>'$.kind')||':'||r.payload_sha256,r.method,'','completed','null',max(r.expires_at)
FROM rpc_idempotency_receipts r JOIN connectors c ON c.id=r.caller_key AND c.kind='github'
WHERE r.kind='webhook_replay' AND r.response_json->>'$.kind' IS NOT NULL GROUP BY 2,3;
-- Nobody knows whether a Task is to run for a channel of another project, or the channel went there
-- since. Whoever wants that says so.
UPDATE work_items SET next_run_at=NULL,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),event_match_key=NULL,
    trigger_config_json=json_set(json_remove(trigger_config_json,'$.events','$.waits'),'$.stopped',strftime('%Y-%m-%dT%H:%M:%fZ','now'))
WHERE lifecycle='open' AND trigger_kind='webhook' AND trigger_config_json->>'$.stopped' IS NULL
  AND EXISTS(SELECT 1 FROM connectors c WHERE c.id=work_items.event_match_key AND c.filter_config_json->>'$.project' IS NOT work_items.project_id);

-- Keep every outstanding admission, stopped clock and delivery count.
DROP TRIGGER trg_work_items_duty_lead;
DROP TRIGGER trg_work_items_duty_clock;
DROP TRIGGER trg_duty_clocks;
DROP VIEW held_duties;

CREATE TABLE coordination_duties_new (
    id                    TEXT PRIMARY KEY CHECK (id LIKE 'dty_%'),
    work_item_id          TEXT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
    batch_id              TEXT NOT NULL,
    duty_kind             TEXT NOT NULL DEFAULT 'batch_fanin' CHECK (duty_kind IN ('batch_fanin', 'exception', 'patrol', 'follow_up')),
    pending_recheck       INTEGER NOT NULL DEFAULT 0 CHECK (pending_recheck IN (0, 1)),
    trigger_item_id       TEXT REFERENCES work_items(id) ON DELETE SET NULL,
    lead_agent_id         TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    status                TEXT NOT NULL CHECK (status IN ('watching_batch', 'awaiting_fulfillment', 'fulfilled', 'escalated', 'cancelled')),
    wake_reason           TEXT,
    deadline_at           TEXT,
    fulfillment_kind      TEXT CHECK (fulfillment_kind IS NULL OR fulfillment_kind IN ('dispatch', 'summary', 'escalation', 'wait')),
    fulfillment_ref       TEXT,
    created_at            TEXT NOT NULL,
    updated_at            TEXT NOT NULL,
    members_json TEXT CHECK (members_json IS NULL OR json_type(members_json) = 'array'),
    trigger_key TEXT,
    woken_at TEXT,
    deliveries INTEGER NOT NULL DEFAULT 0 CHECK (deliveries >= 0),
    next_delivery_at TEXT,
    admitted_ref TEXT,
    left_ms INTEGER CHECK (left_ms IS NULL OR left_ms >= 0),
    since_seq INTEGER,
    read_at TEXT,
    go_at TEXT,
    watch_json            TEXT CHECK (watch_json IS NULL OR json_type(watch_json) = 'object'),
    watch_key             TEXT,
    origin_kind           TEXT CHECK (origin_kind IN ('owner','device','bot','handoff')),
    origin_device_id      TEXT REFERENCES paired_devices(id) ON DELETE SET NULL,
    follow_up_round       INTEGER NOT NULL DEFAULT 0 CHECK (follow_up_round >= 0),
    generation            INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0),
    suspended_reason      TEXT,
    matched_at            TEXT,
    CHECK (duty_kind <> 'follow_up' OR (batch_id = id AND trigger_key IS NOT NULL
        AND origin_kind IS NOT NULL AND watch_key IS NOT NULL AND watch_json IS NOT NULL
        AND json_type(watch_json,'$.until') IS 'text' AND next_delivery_at IS NOT NULL)),
    CHECK (fulfillment_kind IS NOT 'wait' OR (status = 'fulfilled' AND fulfillment_ref IS NOT NULL))
) STRICT;

INSERT INTO coordination_duties_new (
    id, work_item_id, batch_id, duty_kind, pending_recheck, trigger_item_id,
    lead_agent_id, status, wake_reason, deadline_at, fulfillment_kind, fulfillment_ref,
    created_at, updated_at, members_json, trigger_key, woken_at, deliveries,
    next_delivery_at, admitted_ref, left_ms, since_seq, read_at, go_at
) SELECT
    id, work_item_id, batch_id, duty_kind, pending_recheck, trigger_item_id,
    lead_agent_id, status, wake_reason, deadline_at, fulfillment_kind, fulfillment_ref,
    created_at, updated_at, members_json, trigger_key, woken_at, deliveries,
    next_delivery_at, admitted_ref, left_ms, since_seq, read_at, go_at
FROM coordination_duties;
DROP TABLE coordination_duties;
ALTER TABLE coordination_duties_new RENAME TO coordination_duties;

CREATE UNIQUE INDEX idx_coordination_duties_batch_fanin ON coordination_duties(work_item_id, batch_id)
    WHERE duty_kind = 'batch_fanin';
CREATE UNIQUE INDEX idx_coordination_duties_patrol_open ON coordination_duties(work_item_id)
    WHERE duty_kind = 'patrol' AND status IN ('watching_batch', 'awaiting_fulfillment', 'escalated');
CREATE INDEX idx_coordination_duties_open ON coordination_duties(status, deadline_at)
    WHERE status IN ('watching_batch', 'awaiting_fulfillment');
CREATE UNIQUE INDEX idx_coordination_duties_trigger ON coordination_duties(trigger_key) WHERE trigger_key IS NOT NULL;
CREATE UNIQUE INDEX idx_duties_watching ON coordination_duties(watch_key)
    WHERE duty_kind='follow_up' AND status IN ('watching_batch','awaiting_fulfillment','escalated');
CREATE INDEX idx_duties_delivering ON coordination_duties(lead_agent_id)
    WHERE duty_kind='follow_up' AND status='awaiting_fulfillment';
CREATE INDEX idx_duties_due ON coordination_duties(next_delivery_at)
    WHERE duty_kind='follow_up' AND status='watching_batch' AND suspended_reason IS NULL;

CREATE VIEW held_duties AS
SELECT d.id FROM coordination_duties d
JOIN work_items w ON w.id = d.work_item_id
LEFT JOIN work_items g ON g.id = w.goal_id
WHERE d.status = 'awaiting_fulfillment' AND (
    d.suspended_reason IS NOT NULL OR w.lifecycle = 'parked' OR w.estop_at IS NOT NULL OR w.held_by_member_id IS NOT NULL
    OR EXISTS (SELECT 1 FROM agents a WHERE a.id = d.lead_agent_id AND a.paused_at IS NOT NULL)
    OR ifnull(g.lifecycle = 'parked' OR g.estop_at IS NOT NULL, 0)
    OR EXISTS (SELECT 1 FROM space_state WHERE estop_at IS NOT NULL)
    OR EXISTS (
        SELECT 1 FROM gates q WHERE q.status = 'pending' AND q.payload_json ->> '$.duty_id' IS NULL
          AND (q.work_item_id = w.id OR q.agent_id = d.lead_agent_id)
    )
    OR EXISTS (
        SELECT 1 FROM budget_ledgers b WHERE b.scope_kind = 'work_item' AND b.scope_id IN (w.id, g.id)
          AND b.spent_microusd >= b.limit_microusd
    )
);
CREATE TRIGGER trg_duty_clocks INSTEAD OF UPDATE ON duty_clocks
BEGIN
    UPDATE coordination_duties SET
        left_ms = CASE WHEN left_ms IS NULL THEN max(0, CAST(round((julianday(deadline_at) - julianday('now')) * 86400000) AS INTEGER)) END,
        deadline_at = CASE WHEN left_ms IS NOT NULL THEN strftime('%Y-%m-%dT%H:%M:%fZ', 'now', printf('+%.3f seconds', left_ms / 1000.0)) END
    WHERE status = 'awaiting_fulfillment' AND (left_ms IS NULL) = (id IN (SELECT id FROM held_duties));
END;

-- Whatever changes what a clock depends on also looks at the clocks, in the same transaction.
CREATE TRIGGER trg_duties_clock AFTER UPDATE OF status, suspended_reason ON coordination_duties
BEGIN
    UPDATE gates SET status = 'cancelled', resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE NEW.status IN ('fulfilled', 'cancelled') AND status = 'pending' AND payload_json ->> '$.duty_id' = NEW.id;
    UPDATE duty_clocks SET look = 1;
END;
-- An event moves the next check forward. The normal dispatcher starts the duty clock.
CREATE TRIGGER trg_work_items_duty_clock AFTER UPDATE OF lifecycle, estop_at ON work_items
BEGIN
    UPDATE coordination_duties SET matched_at=NEW.updated_at, next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
    WHERE NEW.lifecycle='completed' AND work_item_id=NEW.id AND duty_kind='follow_up'
      AND status='watching_batch' AND matched_at IS NULL AND watch_json->>'$.condition.kind'='completed'
      AND julianday(NEW.updated_at)<=julianday(watch_json->>'$.until');
    -- Settle the race between a matching event and closing its Task before the next scheduler tick.
    UPDATE coordination_duties SET status='awaiting_fulfillment', wake_reason='follow_up_hit',
        woken_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'), left_ms=30*60*1000,
        next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'), updated_at=NEW.updated_at
    WHERE NEW.lifecycle IN ('completed','archived') AND work_item_id=NEW.id AND duty_kind='follow_up'
      AND status='watching_batch' AND matched_at IS NOT NULL AND suspended_reason IS NULL;
    UPDATE coordination_duties SET status='cancelled', updated_at=NEW.updated_at
    WHERE NEW.lifecycle IN ('completed','archived') AND work_item_id=NEW.id
      AND status IN ('watching_batch','awaiting_fulfillment','escalated')
      AND (duty_kind IN ('batch_fanin','exception') OR
        (duty_kind='follow_up' AND status='watching_batch' AND matched_at IS NULL
         AND origin_kind NOT IN ('owner','device') AND watch_json->>'$.condition.kind' NOT IN ('event','merged')
         AND next_delivery_at>strftime('%Y-%m-%dT%H:%M:%fZ','now')));
    UPDATE duty_clocks SET look=1;
END;

CREATE TRIGGER trg_work_items_duty_lead AFTER UPDATE OF owner_agent_id ON work_items
WHEN NEW.owner_agent_id IS NOT OLD.owner_agent_id
BEGIN
    UPDATE coordination_duties SET lead_agent_id=coalesce(NEW.owner_agent_id,lead_agent_id),
        generation=generation+1, admitted_ref=NULL, deliveries=0, read_at=NULL, go_at=NULL,
        fulfillment_kind=NULL, fulfillment_ref=NULL,
        suspended_reason=CASE WHEN duty_kind='follow_up' AND NEW.owner_agent_id IS NULL
            THEN coalesce(suspended_reason,'lead') WHEN suspended_reason IS NOT 'lead' THEN suspended_reason END,
        next_delivery_at=CASE WHEN status='awaiting_fulfillment' THEN strftime('%Y-%m-%dT%H:%M:%fZ','now')
                              ELSE next_delivery_at END
    WHERE work_item_id=NEW.id AND status IN ('watching_batch','awaiting_fulfillment','escalated')
      AND (NEW.owner_agent_id IS NOT NULL OR duty_kind='follow_up');
    -- The new lead may not hear what the one before did.
    UPDATE coordination_duties SET suspended_reason='source'
    WHERE work_item_id=NEW.id AND duty_kind='follow_up' AND status='watching_batch' AND suspended_reason IS NULL
      AND NOT EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=coordination_duties.id);
END;

CREATE TRIGGER trg_duties_revoked AFTER UPDATE OF revoked_at,role ON paired_devices WHEN NEW.revoked_at IS NOT NULL OR NEW.role<>'owner'
BEGIN
    UPDATE coordination_duties SET suspended_reason='device', admitted_ref=NULL, generation=generation+1
    WHERE origin_device_id=NEW.id AND status IN ('watching_batch','awaiting_fulfillment','escalated');
END;
CREATE TRIGGER trg_duties_forgotten BEFORE DELETE ON paired_devices
BEGIN
    UPDATE coordination_duties SET suspended_reason='device', admitted_ref=NULL, generation=generation+1
    WHERE origin_device_id=OLD.id AND status IN ('watching_batch','awaiting_fulfillment','escalated');
END;
CREATE TRIGGER trg_duties_unbound AFTER DELETE ON bot_projects
BEGIN
    UPDATE coordination_duties SET suspended_reason=coalesce(suspended_reason,'project'), admitted_ref=NULL, generation=generation+1
    WHERE duty_kind='follow_up' AND lead_agent_id=OLD.bot_id AND watch_json->>'$.project'=OLD.project_id
      AND status IN ('watching_batch','awaiting_fulfillment','escalated');
    -- Nor does a turn that runs read any more what came back there.
    UPDATE coordination_duties SET admitted_ref=NULL, read_at=NULL, go_at=NULL, fulfillment_kind=NULL, fulfillment_ref=NULL,
        generation=generation+1
    WHERE duty_kind IN ('batch_fanin','exception') AND status='awaiting_fulfillment' AND lead_agent_id=OLD.bot_id
      AND work_item_id IN (SELECT id FROM work_items WHERE project_id=OLD.project_id);
END;
CREATE TRIGGER trg_duties_merged AFTER UPDATE OF state ON external_links WHEN NEW.state='merged'
BEGIN
    UPDATE coordination_duties SET matched_at=NEW.updated_at, next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
    WHERE duty_kind='follow_up' AND status='watching_batch' AND matched_at IS NULL AND suspended_reason IS NULL
      AND watch_json->>'$.condition.link'=NEW.id AND julianday(NEW.updated_at)<=julianday(watch_json->>'$.until');
END;

-- Recheck authority on registration, reassignment and delivery. A watch cannot grant access.
CREATE VIEW allowed_waits AS
SELECT d.id FROM coordination_duties d
JOIN work_items w ON w.id=d.work_item_id AND w.owner_agent_id=d.lead_agent_id
JOIN agents a ON a.id=d.lead_agent_id AND a.deleted_at IS NULL AND a.status<>'archived'
JOIN projects p ON p.id=w.project_id AND p.deleted_at IS NULL
WHERE d.duty_kind='follow_up' AND d.watch_json->>'$.project'=p.id
  AND (a.bot_role='space_coordinator' OR a.project_id=p.id OR EXISTS (
    SELECT 1 FROM bot_projects bp WHERE bp.project_id=p.id AND bp.bot_id=a.id))
  AND (d.origin_kind<>'device' OR EXISTS (
    SELECT 1 FROM paired_devices v WHERE v.id=d.origin_device_id AND v.revoked_at IS NULL AND v.role='owner'))
  AND CASE d.watch_json->>'$.condition.kind'
    WHEN 'event' THEN EXISTS (SELECT 1 FROM connectors c WHERE c.id=d.watch_json->>'$.condition.channel'
      AND c.owner_bot_id=a.id AND c.filter_config_json->>'$.project'=p.id
      AND NOT coalesce(c.filter_config_json->>'$.off',0) AND c.kind IN ('github','webhook'))
    WHEN 'merged' THEN EXISTS (SELECT 1 FROM external_links l JOIN workspaces s ON s.id=l.workspace_id
      WHERE l.id=d.watch_json->>'$.condition.link' AND s.project_id=p.id
        AND s.id=w.workspace_id AND l.kind IN ('pr','mr'))
    WHEN 'workflow' THEN EXISTS (SELECT 1 FROM plugin_flows f JOIN plugin_rules r ON r.id=f.rule_id
      JOIN plugins i ON i.id=r.plugin_id JOIN connectors c ON c.id=r.connector_id
      WHERE f.id=d.watch_json->>'$.condition.flow' AND i.project_id=p.id AND i.removed_at IS NULL
        AND r.ended_at IS NULL AND c.filter_config_json->>'$.project'=p.id AND NOT coalesce(c.filter_config_json->>'$.off',0))
    ELSE 1 END;

CREATE TRIGGER trg_duties_channel AFTER UPDATE OF owner_bot_id,filter_config_json ON connectors
BEGIN
    UPDATE coordination_duties SET suspended_reason='source', admitted_ref=NULL, generation=generation+1
    WHERE duty_kind='follow_up' AND status IN ('watching_batch','awaiting_fulfillment','escalated')
      AND suspended_reason IS NULL AND watch_json->>'$.condition.channel'=NEW.id
      AND NOT EXISTS(SELECT 1 FROM allowed_waits a WHERE a.id=coordination_duties.id);
END;

CREATE TRIGGER trg_duties_workflow AFTER UPDATE OF phase ON plugin_flows WHEN NEW.phase IN ('done','ended')
BEGIN
    UPDATE coordination_duties SET matched_at=NEW.updated_at, next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
    WHERE duty_kind='follow_up' AND status='watching_batch' AND matched_at IS NULL AND suspended_reason IS NULL
      AND watch_json->>'$.condition.flow'=NEW.id AND julianday(NEW.updated_at)<=julianday(watch_json->>'$.until');
END;

-- The receipt is written even for a CI bot without a dispatch rule. Never read its body.
CREATE TRIGGER trg_duties_event AFTER UPDATE OF response_json ON rpc_idempotency_receipts
WHEN NEW.kind='webhook_replay' AND NEW.method='channel.message' AND NEW.response_json IS NOT NULL
  AND NEW.response_json->'$.again' IS NULL
BEGIN
    UPDATE coordination_duties SET matched_at=NEW.response_json->>'$.at', next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
    WHERE duty_kind='follow_up' AND status='watching_batch' AND matched_at IS NULL AND suspended_reason IS NULL
      AND watch_json->>'$.condition.channel'=NEW.caller_key
      AND watch_json->>'$.condition.thread'=NEW.response_json->>'$.thread'
      AND watch_json->>'$.condition.event'=NEW.response_json->>'$.kind'
      AND julianday(NEW.response_json->>'$.at') BETWEEN julianday(watch_json->>'$.condition.since') AND julianday(watch_json->>'$.until');
END;
