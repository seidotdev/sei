-- Files that the user keeps with a project. A version never changes. Its bytes are an object of the
-- Space, by `sha256`, as long as it is kept; what is left of it after that only names it.
CREATE TABLE library_files (
    id         TEXT NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    path       TEXT NOT NULL,
    version    INTEGER NOT NULL CHECK (version > 0),
    sha256     TEXT NOT NULL,
    bytes      INTEGER NOT NULL,
    state      TEXT NOT NULL DEFAULT 'kept' CHECK (state IN ('kept', 'removed', 'erased')),
    -- Where it came from.
    source     TEXT,
    made_at    TEXT NOT NULL,
    PRIMARY KEY (id, version),
    UNIQUE (project_id, path, version)
);
-- Which agents opened it. Their harnesses know what it says.
CREATE TABLE library_reads (
    file_id  TEXT NOT NULL,
    version  INTEGER NOT NULL,
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    PRIMARY KEY (file_id, version, agent_id),
    FOREIGN KEY (file_id, version) REFERENCES library_files(id, version) ON DELETE CASCADE
) WITHOUT ROWID;
