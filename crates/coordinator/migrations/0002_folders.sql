-- Phase 1: folders. Folders are virtual: they organise the library regardless
-- of which device physically stores each file.

CREATE TABLE folders (
    id         TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id),
    parent_id  TEXT NOT NULL,          -- '' for the top level
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX folders_unique_name ON folders(user_id, parent_id, name);

ALTER TABLE files ADD COLUMN folder_id TEXT NOT NULL DEFAULT '';

-- Names must now be unique within a folder. Phase 0 allowed duplicates, so
-- rename all but the oldest of each, e.g. "a.jpg" becomes "a.jpg (f2c41a9e)".
UPDATE files
SET name = name || ' (' || substr(id, 1, 8) || ')'
WHERE state != 'deleting'
  AND EXISTS (
    SELECT 1 FROM files older
    WHERE older.user_id = files.user_id
      AND older.folder_id = files.folder_id
      AND older.name = files.name
      AND older.state != 'deleting'
      AND (older.created_at < files.created_at
           OR (older.created_at = files.created_at AND older.id < files.id))
  );

CREATE UNIQUE INDEX files_unique_name ON files(user_id, folder_id, name) WHERE state != 'deleting';
CREATE INDEX files_folder ON files(user_id, folder_id);
