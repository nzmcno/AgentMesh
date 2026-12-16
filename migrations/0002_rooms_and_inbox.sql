-- Where a post goes: 'main' is the owner's chat, 'inner' is where the agents'
-- own talk is shown.
ALTER TABLE deliveries ADD COLUMN room TEXT NOT NULL DEFAULT 'main' CHECK (room IN ('main','inner'));

-- Owner messages from `team say`. A row is deleted in the transaction that
-- handles it, so each counts once.
CREATE TABLE inbox (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  topic_id   INTEGER,
  text       TEXT NOT NULL,
  created_ms INTEGER NOT NULL
) STRICT;
