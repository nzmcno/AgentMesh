-- One chat or forum topic. Projects themselves live in the config file.
CREATE TABLE conversations (
  id          TEXT PRIMARY KEY,
  chat_id     INTEGER NOT NULL,
  topic_id    INTEGER,
  project     TEXT NOT NULL,
  mode        TEXT NOT NULL,
  -- Agents the owner spoke to last; used when a message names nobody.
  last_agents TEXT NOT NULL DEFAULT '[]',
  -- Messages up to here are not shared as context any more (set by /new).
  context_from INTEGER NOT NULL DEFAULT 0
) STRICT;

-- Session ids owned by the agent runtimes.
CREATE TABLE sessions (
  conversation_id TEXT NOT NULL REFERENCES conversations(id),
  agent           TEXT NOT NULL,
  workspace       TEXT NOT NULL,
  native_id       TEXT NOT NULL,
  -- Last shared message this session has been told about.
  seen_seq        INTEGER NOT NULL DEFAULT 0,
  updated_ms      INTEGER NOT NULL,
  PRIMARY KEY (conversation_id, agent, workspace)
) STRICT;

-- A root task is one owner request (id = root_id) and carries the budget.
-- Delegated tasks point to it and have no budget of their own.
CREATE TABLE tasks (
  id              TEXT PRIMARY KEY,
  root_id         TEXT NOT NULL,
  parent_id       TEXT,
  conversation_id TEXT NOT NULL REFERENCES conversations(id),
  project         TEXT NOT NULL,
  mode            TEXT NOT NULL,
  creator         TEXT NOT NULL,
  assignee        TEXT,
  state           TEXT NOT NULL CHECK (state IN ('running','completed','failed','cancelled')),
  description     TEXT NOT NULL,
  max_turns       INTEGER NOT NULL DEFAULT 0,
  turns_used      INTEGER NOT NULL DEFAULT 0,
  deadline_ms     INTEGER NOT NULL DEFAULT 0,
  -- Council or implementation progress, and constraints added by the owner.
  data            TEXT NOT NULL DEFAULT '{}',
  result          TEXT,
  created_ms      INTEGER NOT NULL,
  updated_ms      INTEGER NOT NULL
) STRICT;
CREATE INDEX tasks_by_root ON tasks(root_id);
CREATE INDEX tasks_running ON tasks(conversation_id) WHERE state = 'running';

CREATE TABLE messages (
  seq             INTEGER PRIMARY KEY AUTOINCREMENT,
  id              TEXT NOT NULL UNIQUE,
  conversation_id TEXT NOT NULL REFERENCES conversations(id),
  root_id         TEXT,
  -- What it is about: a delegated task's id, or 'D3 v2' for a vote.
  subject         TEXT,
  parent_id       TEXT,
  sender          TEXT NOT NULL,
  recipients      TEXT NOT NULL DEFAULT '[]',
  kind            TEXT NOT NULL,
  body            TEXT NOT NULL,
  generation      INTEGER NOT NULL DEFAULT 0,
  -- Telegram updates and repeated agent messages collapse on this.
  dedupe_key      TEXT UNIQUE,
  created_ms      INTEGER NOT NULL
) STRICT;
CREATE INDEX messages_by_conversation ON messages(conversation_id, seq);

-- Work queue and outbox in one: channel 'agent' starts a turn for recipient,
-- channel 'telegram' posts through recipient's bot.
CREATE TABLE deliveries (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  message_id    TEXT NOT NULL REFERENCES messages(id),
  channel       TEXT NOT NULL CHECK (channel IN ('agent','telegram')),
  recipient     TEXT NOT NULL,
  state         TEXT NOT NULL DEFAULT 'queued' CHECK (state IN
                  ('queued','active','done','failed','cancelled','interrupted','uncertain')),
  attempts      INTEGER NOT NULL DEFAULT 0,
  not_before_ms INTEGER NOT NULL DEFAULT 0,
  error         TEXT,
  updated_ms    INTEGER NOT NULL,
  UNIQUE (message_id, channel, recipient)
) STRICT;
CREATE INDEX deliveries_open ON deliveries(channel, state, id) WHERE state IN ('queued','active');

-- Which of our messages a Telegram message id stands for.
CREATE TABLE telegram_posts (
  chat_id       INTEGER NOT NULL,
  tg_message_id INTEGER NOT NULL,
  message_id    TEXT NOT NULL REFERENCES messages(id),
  PRIMARY KEY (chat_id, tg_message_id)
) STRICT;

-- A changed proposal is a new version, so votes can never carry over.
CREATE TABLE decisions (
  id              TEXT NOT NULL,
  version         INTEGER NOT NULL,
  root_id         TEXT NOT NULL,
  conversation_id TEXT NOT NULL REFERENCES conversations(id),
  project         TEXT NOT NULL,
  proposer        TEXT NOT NULL,
  proposal        TEXT NOT NULL,
  rationale       TEXT NOT NULL DEFAULT '',
  voters          TEXT NOT NULL,
  votes           TEXT NOT NULL DEFAULT '{}',
  status          TEXT NOT NULL CHECK (status IN ('voting','approved','unresolved','superseded')),
  created_ms      INTEGER NOT NULL,
  updated_ms      INTEGER NOT NULL,
  PRIMARY KEY (id, version)
) STRICT;

CREATE TABLE memory (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  project    TEXT NOT NULL,
  author     TEXT NOT NULL,
  note       TEXT NOT NULL,
  message_id TEXT,
  created_ms INTEGER NOT NULL,
  UNIQUE (project, note)
) STRICT;

CREATE TABLE approvals (
  id          TEXT PRIMARY KEY,
  root_id     TEXT NOT NULL,
  message_id  TEXT NOT NULL UNIQUE REFERENCES messages(id),
  agent       TEXT NOT NULL,
  -- SHA-256 of the exact request; the button carries its first characters.
  action_hash TEXT NOT NULL,
  status      TEXT NOT NULL CHECK (status IN ('pending','approved','denied','expired','cancelled')),
  expires_ms  INTEGER NOT NULL,
  decided_by  INTEGER,
  updated_ms  INTEGER NOT NULL
) STRICT;

-- Each run is an ordinary task. next_ms moves on in the transaction that starts
-- the run, so no run can start twice.
CREATE TABLE schedules (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  conversation_id TEXT NOT NULL REFERENCES conversations(id),
  cron            TEXT NOT NULL,
  prompt          TEXT NOT NULL,
  next_ms         INTEGER NOT NULL,
  last_root       TEXT,
  created_ms      INTEGER NOT NULL
) STRICT;

CREATE TABLE telegram_offsets (
  bot         TEXT PRIMARY KEY,
  next_offset INTEGER NOT NULL
) STRICT;

CREATE TABLE settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) STRICT;
