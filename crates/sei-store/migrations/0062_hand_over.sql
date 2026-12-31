-- Whoever leads a Goal has to see that its parts are good, also where another Bot does them in a project
-- of its own. This lets a specialist read what such parts handed in, and nothing else there.
CREATE TABLE bot_evidence (
    bot_id      TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    project_id  TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (bot_id, project_id)
) STRICT, WITHOUT ROWID;
