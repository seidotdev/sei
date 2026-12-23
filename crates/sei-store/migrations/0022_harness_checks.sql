-- What a harness did when it was tried out. `print` stands for all that it was then: its files,
-- how it is started, who pays for its model, and this Sei. With any of that different it is
-- another one, and has to be tried again.
CREATE TABLE harness_checks (
    harness      TEXT NOT NULL,
    print        TEXT NOT NULL,
    missing_json TEXT NOT NULL CHECK (json_valid(missing_json)),
    checked_at   TEXT NOT NULL,
    PRIMARY KEY (harness, print)
) STRICT, WITHOUT ROWID;
