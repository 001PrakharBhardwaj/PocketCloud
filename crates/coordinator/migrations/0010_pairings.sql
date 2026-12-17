-- Invitations to add a device to an account without typing the cloud
-- address or a password: a code shown as a QR code by a device that is
-- already signed in. Single use; short-lived; only the code's hash is kept.
CREATE TABLE pairings (
    code_hash  TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL REFERENCES users(id),
    expires_at INTEGER NOT NULL
);
CREATE INDEX pairings_user ON pairings(user_id);
