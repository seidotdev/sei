-- Whether a later version by the same author takes the place of this one without anybody asked, as
-- long as it gets nothing more by that.
ALTER TABLE plugins ADD COLUMN follows INTEGER NOT NULL DEFAULT 0 CHECK (follows IN (0, 1));
-- The earlier version that goes on with this work to its end, because the one that is installed now
-- cannot read what it keeps.
ALTER TABLE plugin_flows ADD COLUMN digest TEXT CHECK (length(digest) = 64);
