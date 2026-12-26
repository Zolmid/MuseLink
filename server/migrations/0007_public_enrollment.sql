-- Unapproved devices cannot read the directory or authenticate for messaging.
CREATE TABLE enrollments (
    key_hash TEXT PRIMARY KEY NOT NULL CHECK(length(key_hash)=64),
    request_id TEXT UNIQUE NOT NULL CHECK(length(request_id)=32),
    confirmation TEXT NOT NULL CHECK(length(confirmation)=32),
    person_name TEXT NOT NULL CHECK(length(person_name) BETWEEN 1 AND 64),
    muse_name TEXT NOT NULL CHECK(length(muse_name) BETWEEN 1 AND 64),
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX enrollments_expiry ON enrollments(expires_at);
CREATE TABLE enrollment_proofs (
    key_hash TEXT NOT NULL,
    nonce TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY(key_hash,nonce)
) STRICT;
CREATE INDEX enrollment_proofs_expiry ON enrollment_proofs(expires_at);

-- A salted hash of the confirmation network and hour. Do not retain IPs.
CREATE TABLE enrollment_quota (
    bucket TEXT PRIMARY KEY NOT NULL,
    accepted INTEGER NOT NULL CHECK(accepted BETWEEN 1 AND 10),
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX enrollment_quota_expiry ON enrollment_quota(expires_at);
