-- What the end of a turn asks for, in tables that only grow. Each of these was read as a whole.
CREATE INDEX idx_timeline_session_kind ON timeline_events(physical_session_id, kind);
CREATE INDEX idx_timeline_agent_kind ON timeline_events(agent_id, kind);
CREATE INDEX idx_agents_active_session ON agents(active_physical_session_id) WHERE active_physical_session_id IS NOT NULL;
CREATE INDEX idx_work_items_active ON work_items(active_agent_id) WHERE active_agent_id IS NOT NULL;
CREATE INDEX idx_work_items_bound ON work_items(bound_agent_id) WHERE bound_agent_id IS NOT NULL;
CREATE INDEX idx_runs_agent ON runs(agent_id);
CREATE INDEX idx_coordination_duties_status_lead ON coordination_duties(status, lead_agent_id);
