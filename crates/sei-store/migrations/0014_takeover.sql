-- The last time a person took this Task over: its name, since when, and what had happened by then.
-- It stays after the Task was given back, so that saying so twice does nothing.
ALTER TABLE work_items ADD COLUMN held_ref TEXT;
ALTER TABLE work_items ADD COLUMN held_at TEXT;
ALTER TABLE work_items ADD COLUMN held_seq INTEGER;

-- What the lead has to read before it goes on starts after this, and when it did.
ALTER TABLE coordination_duties ADD COLUMN since_seq INTEGER;
ALTER TABLE coordination_duties ADD COLUMN read_at TEXT;
-- When the lead said that the Task goes on. Its run starts after that turn.
ALTER TABLE coordination_duties ADD COLUMN go_at TEXT;

-- An input that Sei itself sent to a Bot.
ALTER TABLE agent_queue_items ADD COLUMN origin_host INTEGER NOT NULL DEFAULT 0 CHECK (origin_host IN (0, 1));

-- Nor can anybody be expected to while a person has the Task, or the Bot is paused.
DROP VIEW held_duties;
CREATE VIEW held_duties AS
SELECT d.id FROM coordination_duties d
JOIN work_items w ON w.id = d.work_item_id
LEFT JOIN work_items g ON g.id = w.goal_id
WHERE d.status = 'awaiting_fulfillment' AND (
    w.lifecycle = 'parked' OR w.estop_at IS NOT NULL OR w.held_by_member_id IS NOT NULL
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
CREATE TRIGGER trg_work_items_held_duty_clock AFTER UPDATE OF held_by_member_id ON work_items
BEGIN
    UPDATE duty_clocks SET look = 1;
END;
CREATE TRIGGER trg_agents_paused_duty_clock AFTER UPDATE OF paused_at ON agents
BEGIN
    UPDATE duty_clocks SET look = 1;
END;
