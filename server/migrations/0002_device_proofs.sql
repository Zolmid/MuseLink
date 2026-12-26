-- The existing devices.token_hash column now holds the lowercase SHA-256
-- digest of the canonical ASCII Ed25519 public key hex. A legacy bearer
-- digest cannot be converted to a device key. Preserve the registration
-- history and reissue keys for the existing Muse identities.
UPDATE devices SET revoked_at = unixepoch() WHERE revoked_at IS NULL;

CREATE TABLE used_proofs (
    public_key_hash TEXT NOT NULL REFERENCES devices(token_hash) ON DELETE CASCADE,
    nonce TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (public_key_hash, nonce)
) STRICT;
CREATE INDEX used_proofs_expiry ON used_proofs(expires_at);
