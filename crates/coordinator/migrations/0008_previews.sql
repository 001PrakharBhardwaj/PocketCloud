-- Phase 3: previews (small pictures of stored photos). A preview ticket lets
-- one device (by network identity) fetch the previews of the files stored on
-- one storage device for a while, so browsing a folder of photos needs one
-- ticket per device rather than one per photo. Previews themselves never
-- reach the coordinator.
CREATE TABLE IF NOT EXISTS preview_tickets (
    token_hash   TEXT PRIMARY KEY,
    device_id    TEXT NOT NULL,
    peer_node_id TEXT NOT NULL,
    expires_at   INTEGER NOT NULL
);
