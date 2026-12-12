-- Sign-in sessions get a public id (so they can be listed and revoked without
-- exposing token hashes), a last-used time (they expire after a period
-- without use), and a description of the client that created them.
ALTER TABLE sessions ADD COLUMN id TEXT;
ALTER TABLE sessions ADD COLUMN last_used_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN client TEXT NOT NULL DEFAULT '';
UPDATE sessions SET id = lower(hex(randomblob(8))), last_used_at = created_at;
CREATE UNIQUE INDEX sessions_id ON sessions(id);
CREATE INDEX sessions_user ON sessions(user_id);
