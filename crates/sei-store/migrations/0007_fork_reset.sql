-- Where the Session it was forked from had last been reset. The user still sees what is before
-- that point; no model is given it.
ALTER TABLE agents ADD COLUMN fork_reset_seq INTEGER NOT NULL DEFAULT 0
    CHECK (fork_reset_seq = 0 OR (kind = 'session' AND fork_reset_seq > 0));
