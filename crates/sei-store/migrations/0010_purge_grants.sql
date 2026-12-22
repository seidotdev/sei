-- Permission for one purge, given by the person at this machine after looking at what it takes.
-- It names exactly that scope in this Space, and is used once.
CREATE TABLE purge_grants (
    id            TEXT PRIMARY KEY CHECK (id LIKE 'prg_%'),
    space_id      TEXT NOT NULL,
    local_uid     INTEGER NOT NULL CHECK (local_uid BETWEEN 0 AND 4294967295),
    scope_sha256  TEXT NOT NULL,
    -- Whether the harnesses' own records may be deleted too.
    vendor_copies INTEGER NOT NULL CHECK (vendor_copies IN (0, 1)),
    created_at    TEXT NOT NULL,
    expires_at    TEXT NOT NULL,
    -- The request that used it. Only a retry of that one may use it again.
    used_by_key   TEXT
) STRICT;
