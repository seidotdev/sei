-- A Task that is being cancelled with all of its parts, from the first of them to the last.
ALTER TABLE work_items ADD COLUMN cancel_at TEXT;

-- The Tasks a batch waits for, or the run that needs a look.
ALTER TABLE coordination_duties ADD COLUMN members_json TEXT CHECK (members_json IS NULL OR json_type(members_json) = 'array');
ALTER TABLE coordination_duties ADD COLUMN trigger_key TEXT;
-- Since when the lead has it. Only what was done after that can settle it.
ALTER TABLE coordination_duties ADD COLUMN woken_at TEXT;
-- How often the lead was woken for it, when again, and by which turn it was taken.
ALTER TABLE coordination_duties ADD COLUMN deliveries INTEGER NOT NULL DEFAULT 0 CHECK (deliveries >= 0);
ALTER TABLE coordination_duties ADD COLUMN next_delivery_at TEXT;
ALTER TABLE coordination_duties ADD COLUMN admitted_ref TEXT;
-- Set instead of deadline_at while the clock stands still.
ALTER TABLE coordination_duties ADD COLUMN left_ms INTEGER CHECK (left_ms IS NULL OR left_ms >= 0);
CREATE UNIQUE INDEX idx_coordination_duties_trigger ON coordination_duties(trigger_key) WHERE trigger_key IS NOT NULL;

-- Nobody can be expected to follow up while the work is paused, waits for a person or has no budget.
CREATE VIEW held_duties AS
SELECT d.id FROM coordination_duties d
JOIN work_items w ON w.id = d.work_item_id
LEFT JOIN work_items g ON g.id = w.goal_id
WHERE d.status = 'awaiting_fulfillment' AND (
    w.lifecycle = 'parked' OR w.estop_at IS NOT NULL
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

-- To write to this is to stop or start each clock that should be.
CREATE VIEW duty_clocks AS SELECT 0 AS look;
CREATE TRIGGER trg_duty_clocks INSTEAD OF UPDATE ON duty_clocks
BEGIN
    UPDATE coordination_duties SET
        left_ms = CASE WHEN left_ms IS NULL THEN max(0, CAST(round((julianday(deadline_at) - julianday('now')) * 86400000) AS INTEGER)) END,
        deadline_at = CASE WHEN left_ms IS NOT NULL THEN strftime('%Y-%m-%dT%H:%M:%fZ', 'now', printf('+%.3f seconds', left_ms / 1000.0)) END
    WHERE status = 'awaiting_fulfillment' AND (left_ms IS NULL) = (id IN (SELECT id FROM held_duties));
END;

-- Whatever changes what a clock depends on also looks at the clocks, in the same transaction.
CREATE TRIGGER trg_duties_clock AFTER UPDATE OF status ON coordination_duties
BEGIN
    UPDATE gates SET status = 'cancelled', resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE NEW.status IN ('fulfilled', 'cancelled') AND status = 'pending' AND payload_json ->> '$.duty_id' = NEW.id;
    UPDATE duty_clocks SET look = 1;
END;
CREATE TRIGGER trg_work_items_duty_clock AFTER UPDATE OF lifecycle, estop_at ON work_items
BEGIN
    -- Nobody has to follow up on what is closed. A patrol ends only when what it started has.
    UPDATE coordination_duties SET status = 'cancelled', updated_at = NEW.updated_at
    WHERE NEW.lifecycle IN ('completed', 'archived') AND work_item_id = NEW.id AND duty_kind <> 'patrol'
      AND status IN ('watching_batch', 'awaiting_fulfillment', 'escalated');
    UPDATE duty_clocks SET look = 1;
END;
CREATE TRIGGER trg_space_state_duty_clock AFTER UPDATE OF estop_at ON space_state
BEGIN
    UPDATE duty_clocks SET look = 1;
END;
CREATE TRIGGER trg_gates_duty_clock_ins AFTER INSERT ON gates
BEGIN
    UPDATE duty_clocks SET look = 1;
END;
CREATE TRIGGER trg_gates_duty_clock_upd AFTER UPDATE OF status ON gates
BEGIN
    UPDATE duty_clocks SET look = 1;
END;
CREATE TRIGGER trg_budget_ledgers_duty_clock_ins AFTER INSERT ON budget_ledgers
BEGIN
    UPDATE duty_clocks SET look = 1;
END;
CREATE TRIGGER trg_budget_ledgers_duty_clock_upd AFTER UPDATE OF limit_microusd, spent_microusd ON budget_ledgers
BEGIN
    UPDATE duty_clocks SET look = 1;
END;

-- What the old lead has not followed up on is the new one's to do, who hears of it at once.
CREATE TRIGGER trg_work_items_duty_lead AFTER UPDATE OF owner_agent_id ON work_items
WHEN NEW.owner_agent_id IS NOT NULL AND NEW.owner_agent_id IS NOT OLD.owner_agent_id
BEGIN
    UPDATE coordination_duties SET lead_agent_id = NEW.owner_agent_id, admitted_ref = NULL, deliveries = 0,
        next_delivery_at = CASE status WHEN 'awaiting_fulfillment' THEN strftime('%Y-%m-%dT%H:%M:%fZ', 'now') END
    WHERE work_item_id = NEW.id AND status IN ('watching_batch', 'awaiting_fulfillment', 'escalated');
END;

-- Work is handed from one Bot to another three times at most, however deep Tasks are split up. The
-- whole tree is looked at: a change in the middle also moves what is below it.
CREATE TRIGGER trg_work_items_handoff_depth_ins AFTER INSERT ON work_items WHEN NEW.parent_id IS NOT NULL
BEGIN
    SELECT RAISE(ABORT, 'work can be handed from Bot to Bot three times at most') WHERE EXISTS (
        WITH RECURSIVE up(id, parent_id) AS (
            SELECT NEW.id, NEW.parent_id
            UNION SELECT w.id, w.parent_id FROM work_items w JOIN up ON w.id = up.parent_id
        ), down(id, owner, hops) AS (
            SELECT w.id, w.owner_agent_id, 0 FROM work_items w JOIN up ON up.id = w.id WHERE w.parent_id IS NULL
            UNION ALL SELECT c.id, c.owner_agent_id, down.hops + (c.owner_agent_id IS NOT down.owner)
            FROM work_items c JOIN down ON c.parent_id = down.id
        ) SELECT 1 FROM down WHERE hops > 3
    );
END;
CREATE TRIGGER trg_work_items_handoff_depth_upd AFTER UPDATE OF parent_id, owner_agent_id ON work_items
WHEN NEW.kind = 'task' AND (NEW.parent_id IS NOT OLD.parent_id OR NEW.owner_agent_id IS NOT OLD.owner_agent_id)
BEGIN
    SELECT RAISE(ABORT, 'work can be handed from Bot to Bot three times at most') WHERE EXISTS (
        WITH RECURSIVE up(id, parent_id) AS (
            SELECT NEW.id, NEW.parent_id
            UNION SELECT w.id, w.parent_id FROM work_items w JOIN up ON w.id = up.parent_id
        ), down(id, owner, hops) AS (
            SELECT w.id, w.owner_agent_id, 0 FROM work_items w JOIN up ON up.id = w.id WHERE w.parent_id IS NULL
            UNION ALL SELECT c.id, c.owner_agent_id, down.hops + (c.owner_agent_id IS NOT down.owner)
            FROM work_items c JOIN down ON c.parent_id = down.id
        ) SELECT 1 FROM down WHERE hops > 3
    );
END;
