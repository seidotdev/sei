-- What a Bot owes for a project that is paused waits with it.
DROP VIEW held_duties;
CREATE VIEW held_duties AS
SELECT d.id FROM coordination_duties d
JOIN work_items w ON w.id = d.work_item_id
LEFT JOIN work_items g ON g.id = w.goal_id
WHERE d.status = 'awaiting_fulfillment' AND (
    d.suspended_reason IS NOT NULL OR w.lifecycle = 'parked' OR w.estop_at IS NOT NULL OR w.held_by_member_id IS NOT NULL
    OR EXISTS (SELECT 1 FROM agents a WHERE a.id = d.lead_agent_id AND a.paused_at IS NOT NULL)
    OR ifnull(g.lifecycle = 'parked' OR g.estop_at IS NOT NULL, 0)
    OR EXISTS (SELECT 1 FROM space_state WHERE estop_at IS NOT NULL)
    OR EXISTS (SELECT 1 FROM projects p WHERE p.id = w.project_id AND p.paused_at IS NOT NULL)
    OR EXISTS (
        SELECT 1 FROM gates q WHERE q.status = 'pending' AND q.payload_json ->> '$.duty_id' IS NULL
          AND (q.work_item_id = w.id OR q.agent_id = d.lead_agent_id)
    )
    OR EXISTS (
        SELECT 1 FROM budget_ledgers b WHERE b.scope_kind = 'work_item' AND b.scope_id IN (w.id, g.id)
          AND b.spent_microusd >= b.limit_microusd
    )
);
CREATE TRIGGER trg_projects_paused_duty_clock AFTER UPDATE OF paused_at ON projects
BEGIN
    UPDATE duty_clocks SET look = 1;
END;
