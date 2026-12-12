-- Phase 0 schema. Written with IF NOT EXISTS so databases created by Phase 0
-- (before migrations existed) adopt this migration without changes.
-- Never edit an applied migration: add a new numbered file instead.

CREATE TABLE IF NOT EXISTS users (
    id            TEXT PRIMARY KEY,
    email         TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    created_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    token_hash TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL
);

-- Every device is a peer: it can browse the library and store files.
CREATE TABLE IF NOT EXISTS devices (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES users(id),
    name            TEXT NOT NULL,
    platform        TEXT NOT NULL,
    token_hash      TEXT NOT NULL UNIQUE,
    endpoint        TEXT NOT NULL,
    quota_bytes     INTEGER NOT NULL,
    disk_free_bytes INTEGER NOT NULL DEFAULT 0,
    last_seen       INTEGER NOT NULL DEFAULT 0,
    signed_off      INTEGER NOT NULL DEFAULT 0,  -- 1 after a clean shutdown
    created_at      INTEGER NOT NULL,
    UNIQUE (user_id, name)
);

-- One row per file; exactly one physical copy lives on host_device_id.
CREATE TABLE IF NOT EXISTS files (
    id             TEXT PRIMARY KEY,
    user_id        TEXT NOT NULL REFERENCES users(id),
    name           TEXT NOT NULL,
    size           INTEGER NOT NULL,
    blake3         TEXT NOT NULL,
    host_device_id TEXT NOT NULL REFERENCES devices(id),
    state          TEXT NOT NULL,   -- pending | available | deleting
    created_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS files_user ON files(user_id);
CREATE INDEX IF NOT EXISTS files_host ON files(host_device_id);

-- Short-lived permission for one device to accept or serve one file.
CREATE TABLE IF NOT EXISTS tickets (
    token_hash TEXT PRIMARY KEY,
    file_id    TEXT NOT NULL,
    device_id  TEXT NOT NULL,
    kind       TEXT NOT NULL,       -- upload | download
    expires_at INTEGER NOT NULL
);

-- Work queued for a device that may be offline (e.g. "delete this file").
CREATE TABLE IF NOT EXISTS pending_ops (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id  TEXT NOT NULL,
    kind       TEXT NOT NULL,
    file_id    TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ops_device ON pending_ops(device_id);
