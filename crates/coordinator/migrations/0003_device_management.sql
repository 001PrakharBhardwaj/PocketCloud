-- Phase 1: device management. Devices can now be removed (or written off as
-- lost) and their names reused, so name uniqueness applies to active devices only.
--
-- SQLite can't drop a UNIQUE constraint in place, so the table is rebuilt.
-- Migrations run with foreign-key enforcement off (see open_db), and open_db
-- checks foreign-key integrity afterwards.

CREATE TABLE devices_new (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES users(id),
    name            TEXT NOT NULL,
    platform        TEXT NOT NULL,
    token_hash      TEXT NOT NULL UNIQUE,
    endpoint        TEXT NOT NULL,
    quota_bytes     INTEGER NOT NULL,
    disk_free_bytes INTEGER NOT NULL DEFAULT 0,
    last_seen       INTEGER NOT NULL DEFAULT 0,
    signed_off      INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL,
    removed_at      INTEGER            -- set when the device leaves the cloud
);

INSERT INTO devices_new (id, user_id, name, platform, token_hash, endpoint, quota_bytes,
                         disk_free_bytes, last_seen, signed_off, created_at)
SELECT id, user_id, name, platform, token_hash, endpoint, quota_bytes,
       disk_free_bytes, last_seen, signed_off, created_at
FROM devices;

DROP TABLE devices;
ALTER TABLE devices_new RENAME TO devices;

CREATE UNIQUE INDEX devices_active_name ON devices(user_id, name) WHERE removed_at IS NULL;
CREATE INDEX devices_user ON devices(user_id);
