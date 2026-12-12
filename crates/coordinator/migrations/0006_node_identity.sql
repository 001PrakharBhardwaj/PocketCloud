-- Phase 2: devices connect over iroh (encrypted QUIC with NAT traversal).
-- Each device has a permanent network identity (its public key) and reports how
-- it can be reached (relay and direct addresses) in its heartbeats. The old
-- `endpoint` column (an HTTP URL) is no longer used.
ALTER TABLE devices ADD COLUMN node_id TEXT;
ALTER TABLE devices ADD COLUMN node_addr TEXT NOT NULL DEFAULT '';
CREATE UNIQUE INDEX devices_node_id ON devices(node_id) WHERE node_id IS NOT NULL AND removed_at IS NULL;

-- A ticket only works for the device it was issued to, identified by the
-- network identity that the encrypted connection proves.
ALTER TABLE tickets ADD COLUMN peer_node_id TEXT NOT NULL DEFAULT '';
-- Tickets issued before this change can't be bound to anyone: drop them.
DELETE FROM tickets;
