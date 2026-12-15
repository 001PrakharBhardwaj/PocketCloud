-- Devices keep a copy of their account's library and device list, so they can
-- browse it and read files from each other while the coordinator is off.
-- These tokens tell them when their copy is out of date: any change sets a
-- new random token (never a counter: a database restored from a backup must
-- not hand out a token a device already saw for different content).
--
-- `library`: the files and folders (what `/api/library` shows).
-- `peers`:   the account's devices and how to reach them.
-- An account with no row yet has had no change since this migration; its
-- tokens read as ''.
CREATE TABLE library_revisions (
    user_id TEXT PRIMARY KEY,
    library TEXT NOT NULL DEFAULT '',
    peers   TEXT NOT NULL DEFAULT ''
);

-- ---------- the library: files, folders, moves under way ----------

CREATE TRIGGER library_files_insert AFTER INSERT ON files
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (NEW.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

CREATE TRIGGER library_files_delete AFTER DELETE ON files
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (OLD.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

-- Not `touched_at`: activity on an unfinished upload changes nothing visible.
CREATE TRIGGER library_files_update AFTER UPDATE ON files
WHEN OLD.name IS NOT NEW.name OR OLD.folder_id IS NOT NEW.folder_id
  OR OLD.host_device_id IS NOT NEW.host_device_id OR OLD.state IS NOT NEW.state
  OR OLD.size IS NOT NEW.size OR OLD.blake3 IS NOT NEW.blake3
  OR OLD.created_at IS NOT NEW.created_at OR OLD.user_id IS NOT NEW.user_id
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (NEW.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

CREATE TRIGGER library_folders_insert AFTER INSERT ON folders
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (NEW.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

CREATE TRIGGER library_folders_delete AFTER DELETE ON folders
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (OLD.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

CREATE TRIGGER library_folders_update AFTER UPDATE ON folders
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (NEW.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

-- A file shows where it is being moved to.
CREATE TRIGGER library_relocations_insert AFTER INSERT ON relocations
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (NEW.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

CREATE TRIGGER library_relocations_delete AFTER DELETE ON relocations
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (OLD.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

CREATE TRIGGER library_relocations_update AFTER UPDATE ON relocations
WHEN OLD.state IS NOT NEW.state OR OLD.target_device_id IS NOT NEW.target_device_id
  OR OLD.file_id IS NOT NEW.file_id
BEGIN
    INSERT INTO library_revisions (user_id, library) VALUES (NEW.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library;
END;

-- ---------- devices: both (files show their device's name) ----------

CREATE TRIGGER library_devices_insert AFTER INSERT ON devices
BEGIN
    INSERT INTO library_revisions (user_id, library, peers)
    VALUES (NEW.user_id, lower(hex(randomblob(8))), lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library, peers = excluded.peers;
END;

CREATE TRIGGER library_devices_delete AFTER DELETE ON devices
BEGIN
    INSERT INTO library_revisions (user_id, library, peers)
    VALUES (OLD.user_id, lower(hex(randomblob(8))), lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library, peers = excluded.peers;
END;

CREATE TRIGGER library_devices_update AFTER UPDATE ON devices
WHEN OLD.name IS NOT NEW.name OR OLD.removed_at IS NOT NEW.removed_at
  OR OLD.user_id IS NOT NEW.user_id
BEGIN
    INSERT INTO library_revisions (user_id, library, peers)
    VALUES (NEW.user_id, lower(hex(randomblob(8))), lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET library = excluded.library, peers = excluded.peers;
END;

-- How to reach a device (its identity, its current address): only the peers.
-- Presence, free space and the like aren't part of either copy.
CREATE TRIGGER peers_devices_update AFTER UPDATE ON devices
WHEN OLD.node_id IS NOT NEW.node_id OR OLD.node_addr IS NOT NEW.node_addr
  OR OLD.platform IS NOT NEW.platform
BEGIN
    INSERT INTO library_revisions (user_id, peers) VALUES (NEW.user_id, lower(hex(randomblob(8))))
    ON CONFLICT (user_id) DO UPDATE SET peers = excluded.peers;
END;
