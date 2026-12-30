-- What a Bot noted for one project is told to whoever works on its Tasks there. Nobody knew that when
-- the notes from before were made, so those stay between the Bot and its owner.
ALTER TABLE bot_notes ADD COLUMN private INTEGER NOT NULL DEFAULT 1 CHECK (private IN (0, 1));
-- Of a note that the Bot would like to make: the project it is for, whether it is told to nobody else,
-- and the result that says so. `base` is the note that it takes the place of.
ALTER TABLE bot_rule_wishes ADD COLUMN project_id TEXT REFERENCES projects(id) ON DELETE RESTRICT;
ALTER TABLE bot_rule_wishes ADD COLUMN private INTEGER NOT NULL DEFAULT 0 CHECK (private IN (0, 1));
ALTER TABLE bot_rule_wishes ADD COLUMN result TEXT;
