-- ClawMesh state. SQLite is the only place where the state of a job lives.

CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE projects (
    id         TEXT PRIMARY KEY,
    path       TEXT NOT NULL,
    updated_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE jobs (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    project       TEXT REFERENCES projects (id),
    chat_id       INTEGER NOT NULL,
    thread_id     INTEGER,
    topic         TEXT NOT NULL DEFAULT 'pending'
                  CHECK (topic IN ('pending', 'unknown', 'open', 'closed', 'lost')),
    title         TEXT NOT NULL,
    brief         TEXT NOT NULL,
    mode          TEXT NOT NULL,
    completion    TEXT NOT NULL,
    state         TEXT NOT NULL,
    stage         TEXT NOT NULL,
    outcome       TEXT,
    reason        TEXT,              -- why it is blocked, failed or paused
    resume_state  TEXT,              -- where /resume goes back to
    version       INTEGER NOT NULL DEFAULT 1,
    lead          TEXT,
    lead_epoch    INTEGER NOT NULL DEFAULT 0,
    next_lead     TEXT,              -- asked for with /lead, taken at the next safe moment
    plan_rev      INTEGER NOT NULL DEFAULT 0,
    plan_wanted   INTEGER NOT NULL DEFAULT 1,
    plan_rounds   INTEGER NOT NULL DEFAULT 1,
    replan        TEXT,              -- why a new plan is wanted; empty: the owner will say
    rework        TEXT,              -- what else has to change in the code; empty: the same
    work_round    INTEGER NOT NULL DEFAULT 0,
    head_round    INTEGER NOT NULL DEFAULT 0, -- in which the last commit was made
    repairs       INTEGER NOT NULL DEFAULT 0,
    base_sha      TEXT,
    head_sha      TEXT,
    work_dir      TEXT,
    left_by       INTEGER,           -- the task whose changes are not committed yet
    view_sha      TEXT,              -- what the read-only worktree shows
    pr_number     INTEGER,
    pr_url        TEXT,
    pushed_sha    TEXT,
    ci            TEXT,              -- last result for pushed_sha: passed or failed
    merge_sha     TEXT,
    turns         INTEGER NOT NULL DEFAULT 0,
    turn_limit    INTEGER NOT NULL,
    last_turn_ms  INTEGER NOT NULL DEFAULT 0,
    created_ms    INTEGER NOT NULL,
    updated_ms    INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX jobs_by_topic ON jobs (chat_id, thread_id) WHERE thread_id IS NOT NULL;

-- Every Telegram update that was handled, so that it is handled once.
CREATE TABLE ingress (
    bot_id      INTEGER NOT NULL,
    update_id   INTEGER NOT NULL,
    message_id  INTEGER,
    job         INTEGER REFERENCES jobs (id) ON DELETE SET NULL,
    disposition TEXT NOT NULL,
    received_ms INTEGER NOT NULL,
    PRIMARY KEY (bot_id, update_id)
) STRICT, WITHOUT ROWID;

-- What was written on the computer with `clawmesh say`.
CREATE TABLE local_input (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    job        INTEGER,
    text       TEXT NOT NULL,
    created_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE sessions (
    job        INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    agent      TEXT NOT NULL,
    lane       TEXT NOT NULL,
    native_id  TEXT NOT NULL,
    workspace  TEXT NOT NULL,
    updated_ms INTEGER NOT NULL,
    PRIMARY KEY (job, agent, lane)
) STRICT, WITHOUT ROWID;

CREATE TABLE tasks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    job           INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    parent        INTEGER REFERENCES tasks (id) ON DELETE CASCADE,
    origin        TEXT NOT NULL CHECK (origin IN ('workflow', 'agent', 'owner')),
    key           TEXT NOT NULL,     -- idempotency key
    role          TEXT NOT NULL,
    agent         TEXT NOT NULL,
    access        TEXT NOT NULL,
    stage         TEXT NOT NULL,
    epoch         INTEGER NOT NULL,  -- of the lead that it was made under
    revision      TEXT NOT NULL,     -- plan:v2, or a commit: what it works on
    depth         INTEGER NOT NULL DEFAULT 0,
    instructions  TEXT NOT NULL,
    criteria      TEXT NOT NULL DEFAULT '[]',
    inputs        TEXT NOT NULL DEFAULT '[]',
    state         TEXT NOT NULL,
    turns         INTEGER NOT NULL DEFAULT 0,
    attempts      INTEGER NOT NULL DEFAULT 0,
    nudged        INTEGER NOT NULL DEFAULT 0,
    not_before_ms INTEGER NOT NULL DEFAULT 0,
    contract      TEXT,              -- hash of the role instructions it ran with
    report        TEXT,              -- checked result, as JSON
    reply         TEXT,              -- last text, for people and other agents
    error         TEXT,
    created_ms    INTEGER NOT NULL,
    updated_ms    INTEGER NOT NULL,
    UNIQUE (job, key)
) STRICT;
CREATE INDEX tasks_by_state ON tasks (state, job);

-- Agents that had a turn in which they could change files. They cannot review
-- the result, also if somebody else finished it.
CREATE TABLE authors (
    job   INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    agent TEXT NOT NULL,
    PRIMARY KEY (job, agent)
) STRICT, WITHOUT ROWID;

CREATE TABLE task_needs (
    task  INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
    needs INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
    PRIMARY KEY (task, needs)
) STRICT, WITHOUT ROWID;

CREATE TABLE messages (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    job        INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    source     TEXT NOT NULL,        -- an agent, 'owner' or 'controller'
    target     TEXT NOT NULL,        -- an agent, or 'lead' whoever that is
    task       INTEGER REFERENCES tasks (id) ON DELETE SET NULL,
    key        TEXT NOT NULL,
    body       TEXT NOT NULL,
    read_by    INTEGER REFERENCES tasks (id) ON DELETE SET NULL,
    read_ms    INTEGER,
    created_ms INTEGER NOT NULL,
    UNIQUE (job, key)
) STRICT;

CREATE TABLE artifacts (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    job         INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    kind        TEXT NOT NULL,       -- see src/storage/records.rs
    revision    INTEGER NOT NULL,
    subject     TEXT NOT NULL,       -- what it is about: plan:v2 or a commit
    hash        TEXT NOT NULL,
    creator     TEXT NOT NULL,
    task        INTEGER REFERENCES tasks (id) ON DELETE SET NULL,
    independent INTEGER NOT NULL DEFAULT 1,
    body        TEXT NOT NULL,
    created_ms  INTEGER NOT NULL,
    UNIQUE (job, kind, revision)
) STRICT;

CREATE TABLE approvals (
    id          TEXT PRIMARY KEY,    -- opaque, used in the buttons
    job         INTEGER REFERENCES jobs (id) ON DELETE CASCADE,
    chat_id     INTEGER NOT NULL,
    thread_id   INTEGER,
    gate        TEXT NOT NULL,
    stage       TEXT,
    target      TEXT NOT NULL,       -- what exactly is approved, as JSON
    hash        TEXT NOT NULL,       -- of the target
    state       TEXT NOT NULL,
    choice      TEXT,
    decided_by  INTEGER,
    expires_ms  INTEGER NOT NULL,
    created_ms  INTEGER NOT NULL,
    decided_ms  INTEGER
) STRICT;
CREATE INDEX approvals_open ON approvals (job, gate) WHERE state = 'pending';

CREATE TABLE checks (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    job         INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    sha         TEXT NOT NULL,
    argv        TEXT NOT NULL,
    result      TEXT NOT NULL CHECK (result IN ('passed', 'failed', 'timeout', 'error')),
    exit_code   INTEGER,
    output_file TEXT,
    tail        TEXT NOT NULL,
    started_ms  INTEGER NOT NULL,
    ended_ms    INTEGER NOT NULL
) STRICT;
CREATE INDEX checks_by_sha ON checks (job, sha, name);

-- Things done outside this database: intent first, outcome afterwards.
CREATE TABLE actions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    job           INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    target        TEXT NOT NULL,     -- kind and exact target, as JSON
    state         TEXT NOT NULL CHECK (state IN ('queued', 'running', 'done', 'failed')),
    attempts      INTEGER NOT NULL DEFAULT 0,
    not_before_ms INTEGER NOT NULL DEFAULT 0,
    result        TEXT,
    created_ms    INTEGER NOT NULL,
    updated_ms    INTEGER NOT NULL
) STRICT;
CREATE INDEX actions_open ON actions (job) WHERE state IN ('queued', 'running');

CREATE TABLE events (
    seq    INTEGER PRIMARY KEY AUTOINCREMENT,
    job    INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    at_ms  INTEGER NOT NULL,
    kind   TEXT NOT NULL,
    detail TEXT NOT NULL
) STRICT;
CREATE INDEX events_by_job ON events (job, seq);

CREATE TABLE outbox (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    key        TEXT NOT NULL UNIQUE,
    job        INTEGER REFERENCES jobs (id) ON DELETE CASCADE,
    kind       TEXT NOT NULL CHECK (kind IN ('message', 'create_topic', 'close_topic', 'reopen_topic')),
    chat_id    INTEGER NOT NULL,
    -- NULL: the topic of the job. 0: General.
    thread_id  INTEGER,
    body       TEXT NOT NULL,
    buttons    TEXT NOT NULL DEFAULT '[]',
    silent     INTEGER NOT NULL DEFAULT 0,
    state      TEXT NOT NULL CHECK (state IN ('queued', 'sending', 'sent', 'refused', 'uncertain', 'held')),
    attempts   INTEGER NOT NULL DEFAULT 0,
    next_ms    INTEGER NOT NULL DEFAULT 0,
    message_id INTEGER,
    error      TEXT,
    created_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX outbox_open ON outbox (state, id) WHERE state IN ('queued', 'held');

-- Skill text as it was when a job first used it.
CREATE TABLE job_skills (
    job    INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    name   TEXT NOT NULL,
    source TEXT NOT NULL,
    hash   TEXT NOT NULL,
    body   TEXT NOT NULL,
    PRIMARY KEY (job, name)
) STRICT, WITHOUT ROWID;

-- Versions of project skills the owner has approved.
CREATE TABLE trusted_skills (
    project    TEXT NOT NULL,
    name       TEXT NOT NULL,
    hash       TEXT NOT NULL,
    trusted_ms INTEGER NOT NULL,
    PRIMARY KEY (project, name, hash)
) STRICT, WITHOUT ROWID;
