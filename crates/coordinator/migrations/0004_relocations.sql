-- Phase 1: moving a file from one device to another while keeping exactly one copy.
-- The target device fetches the file from the source, verifies it, and only then
-- does the coordinator switch the file's location and tell the source to delete.

CREATE TABLE relocations (
    id               TEXT PRIMARY KEY,
    user_id          TEXT NOT NULL REFERENCES users(id),
    file_id          TEXT NOT NULL,      -- no FK: history outlives deleted files
    source_device_id TEXT NOT NULL REFERENCES devices(id),
    target_device_id TEXT NOT NULL REFERENCES devices(id),
    size             INTEGER NOT NULL,
    state            TEXT NOT NULL,      -- pending | done | failed
    error            TEXT,
    created_at       INTEGER NOT NULL,
    finished_at      INTEGER
);
-- A file can only be on its way to one place at a time.
CREATE UNIQUE INDEX relocations_one_active ON relocations(file_id) WHERE state = 'pending';
CREATE INDEX relocations_target ON relocations(target_device_id, state);
CREATE INDEX relocations_user ON relocations(user_id, created_at);

-- Fetch jobs carry the move they belong to.
ALTER TABLE pending_ops ADD COLUMN relocation_id TEXT;
