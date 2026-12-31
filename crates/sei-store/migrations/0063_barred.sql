-- What this version of Sei was withdrawn for, by those who release it: abilities towards the outside
-- that begin nothing new until another version runs, or that is taken back. The daemon fills it in as
-- it starts and each time that it looks for new versions.
CREATE TABLE barred (
    ability     TEXT PRIMARY KEY CHECK (ability IN ('call', 'channel', 'deliver', 'push', 'request'))
) STRICT, WITHOUT ROWID;
