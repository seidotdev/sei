-- One row for each Space that registered. `space` is what stands for it at the analysis, never the
-- number that it sent.
CREATE TABLE registrations (
    space TEXT PRIMARY KEY,
    key TEXT NOT NULL UNIQUE,
    last_batch INTEGER NOT NULL DEFAULT 0,
    seen_day INTEGER NOT NULL,
    revoked_at TEXT
) STRICT;

-- What was sent on in each billing period, how much of it were runs, and whether the analysis said
-- that it takes no more in it.
CREATE TABLE budget (
    period TEXT PRIMARY KEY,
    used INTEGER NOT NULL DEFAULT 0,
    runs INTEGER NOT NULL DEFAULT 0,
    closed INTEGER NOT NULL DEFAULT 0
) STRICT;

-- How many events were not taken as they came, by day and reason. A gap in the figures shows here.
CREATE TABLE counts (
    day INTEGER NOT NULL,
    what TEXT NOT NULL,
    events INTEGER NOT NULL,
    PRIMARY KEY (day, what)
) STRICT;
