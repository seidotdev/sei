-- Who the user lets talk to each other: the leads of two projects, or all that work for one Goal. A
-- right that was taken back and given again is another one.
CREATE TABLE talk_grants (
    id            TEXT PRIMARY KEY,
    goal_id       TEXT REFERENCES work_items(id) ON DELETE CASCADE,
    -- The projects that it covers, in order. Without a Goal it is exactly two.
    projects_json TEXT NOT NULL CHECK (json_type(projects_json)='array'),
    created_at    TEXT NOT NULL,
    ended_at      TEXT,
    CHECK (goal_id IS NOT NULL OR json_array_length(projects_json)=2)
) STRICT;
CREATE UNIQUE INDEX idx_talk_grants_open ON talk_grants(coalesce(goal_id,projects_json)) WHERE ended_at IS NULL;

-- What an agent told or asked another one. It gives no right, and is no word of the user.
CREATE TABLE talk_messages (
    id           TEXT PRIMARY KEY,
    kind         TEXT NOT NULL CHECK (kind IN ('notice','question')),
    grant_id     TEXT NOT NULL REFERENCES talk_grants(id) ON DELETE CASCADE,
    from_agent   TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    from_project TEXT,
    from_work    TEXT,
    to_agent     TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    to_project   TEXT,
    -- The Task that it was sent to. If that is over, its lead has it.
    to_work      TEXT,
    turn         TEXT NOT NULL,
    request_key  TEXT NOT NULL,
    text         TEXT,
    results_json TEXT,
    -- A notice is only 'sent' or 'revoked'. A question is open until exactly one of the others.
    state        TEXT NOT NULL CHECK (state IN ('sent','open','answered','cannot','no_budget','expired','revoked','cancelled')),
    -- The question that this one was asked for, and the agent and the work that all of it is paid for by.
    parent       TEXT REFERENCES talk_messages(id) ON DELETE CASCADE,
    -- Of one that was passed on: each of those that wait for it, with the grant by which that one could ask itself.
    relies_json  TEXT,
    root_agent   TEXT NOT NULL,
    for_work     TEXT,
    -- The run that rests until this is settled, or whether whoever asked is woken then.
    wait_run     TEXT,
    wakes        INTEGER NOT NULL DEFAULT 0 CHECK (wakes IN (0,1)),
    deadline_at  TEXT,
    -- When somebody looks at it next, and how often that came to nothing.
    again_at     TEXT,
    tries        INTEGER NOT NULL DEFAULT 0,
    answer       TEXT,
    -- It came after the time was up.
    late         INTEGER NOT NULL DEFAULT 0 CHECK (late IN (0,1)),
    -- What went into the answer: `agents` whose history it was read from, and `results`.
    made_of_json TEXT,
    -- The turn that was given it: the notice, or what came of the question.
    told_in      TEXT,
    created_at   TEXT NOT NULL,
    settled_at   TEXT,
    UNIQUE (from_agent,request_key),
    CHECK (kind='notice' AND state IN ('sent','revoked') OR kind='question' AND state<>'sent')
) STRICT;
CREATE INDEX idx_talk_messages_to ON talk_messages(to_agent);
CREATE INDEX idx_talk_messages_from ON talk_messages(from_agent);
CREATE INDEX idx_talk_messages_open ON talk_messages(deadline_at) WHERE state='open';
CREATE INDEX idx_talk_messages_parent ON talk_messages(parent) WHERE parent IS NOT NULL;

-- Which results of others an agent was told of, and in which turn.
CREATE TABLE talk_seen (
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    result   TEXT NOT NULL,
    turn     TEXT NOT NULL,
    PRIMARY KEY (agent_id,result)
) STRICT, WITHOUT ROWID;

-- What an agent has to read before it can have what it asked for. What came since is not in it.
CREATE TABLE talk_holds (
    agent_id   TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    request    TEXT NOT NULL,
    names_json TEXT NOT NULL CHECK (json_type(names_json)='array'),
    PRIMARY KEY (agent_id,request)
) STRICT, WITHOUT ROWID;
