-- Phase 2: transfers resume after interruptions, so a long upload or move can
-- outlast its first ticket. Unfinished uploads and moves now time out after a
-- period without activity (devices report the files they are receiving in
-- every heartbeat), not a fixed time after they started.
ALTER TABLE files ADD COLUMN touched_at INTEGER NOT NULL DEFAULT 0;
UPDATE files SET touched_at = created_at;
ALTER TABLE relocations ADD COLUMN touched_at INTEGER NOT NULL DEFAULT 0;
UPDATE relocations SET touched_at = created_at;
