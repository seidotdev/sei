-- Which projects the context of a specialist's turn may hold, as a sorted list of IDs. An empty list
-- is one that holds no project. NULL is a turn of somebody who has no such limit, or one of which
-- nobody knows it: no other turn of a specialist is told what was said in that.
ALTER TABLE physical_sessions ADD COLUMN scope_json TEXT CHECK (scope_json IS NULL OR json_type(scope_json)='array');
ALTER TABLE agent_queue_items ADD COLUMN scope_json TEXT CHECK (scope_json IS NULL OR json_type(scope_json)='array');

-- One wake could be for work of several projects. Each is told of again, by project.
UPDATE agent_queue_items SET status='cancelled',content=NULL,attachments_json=NULL
WHERE origin_host=1 AND sender_ref IS NULL AND status IN ('pending','paused') AND agent_id IN (SELECT id FROM agents WHERE bot_role='specialist');
UPDATE coordination_duties SET admitted_ref=NULL WHERE status='awaiting_fulfillment'
AND admitted_ref IN (SELECT id FROM agent_queue_items WHERE origin_host=1 AND status='cancelled');
-- What a person said and still waits: nobody asked which project it is about.
UPDATE agent_queue_items SET scope_json='[]'
WHERE status IN ('pending','paused') AND agent_id IN (SELECT id FROM agents WHERE bot_role='specialist');

-- A Bot can also ask to note something for all of its projects.
CREATE TABLE bot_rule_wishes_2 (
    id          TEXT PRIMARY KEY,
    bot_id      TEXT NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
    -- With MEMORY.md the text is one note to add, and nothing that is there changes.
    path        TEXT NOT NULL CHECK (path IN ('AGENTS.md', 'SOUL.md', 'MEMORY.md')),
    -- The version that it is a change of, 0 if there is none.
    base        INTEGER NOT NULL,
    text        TEXT NOT NULL,
    why         TEXT NOT NULL,
    turn_id     TEXT NOT NULL REFERENCES physical_sessions(id) ON DELETE RESTRICT,
    made_at     TEXT NOT NULL,
    UNIQUE (bot_id, path)
) STRICT;
INSERT INTO bot_rule_wishes_2(id,bot_id,path,base,text,why,turn_id,made_at)
SELECT id,bot_id,path,base,text,why,turn_id,made_at FROM bot_rule_wishes;
DROP TABLE bot_rule_wishes;
ALTER TABLE bot_rule_wishes_2 RENAME TO bot_rule_wishes;
