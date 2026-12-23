-- Whether somebody is there to answer, since when, and what may be used up while nobody is.
ALTER TABLE space_state ADD COLUMN attention_json TEXT CHECK (attention_json IS NULL OR json_valid(attention_json));
-- Which accounts are at a limit until when, how much of their allowance is used, and which one is
-- asked first.
ALTER TABLE space_state ADD COLUMN limits_json TEXT CHECK (limits_json IS NULL OR json_valid(limits_json));
-- The credential that paid for it. NULL is the harness's own login.
ALTER TABLE physical_sessions ADD COLUMN lane TEXT;
