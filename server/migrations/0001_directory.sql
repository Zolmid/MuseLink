-- Cloudflare D1 stores the directory and credentials. Each Room owns its message log.
CREATE TABLE people (
    person_id TEXT PRIMARY KEY NOT NULL CHECK(length(person_id) BETWEEN 1 AND 128),
    person_name TEXT NOT NULL CHECK(length(person_name) BETWEEN 1 AND 128)
) STRICT;

CREATE TABLE muses (
    muse_id TEXT PRIMARY KEY NOT NULL CHECK(length(muse_id) BETWEEN 1 AND 128),
    person_id TEXT NOT NULL REFERENCES people(person_id) ON DELETE CASCADE,
    muse_name TEXT NOT NULL CHECK(length(muse_name) BETWEEN 1 AND 128)
) STRICT;
CREATE INDEX muses_person ON muses(person_id);

CREATE TABLE chat_groups (
    group_id TEXT PRIMARY KEY NOT NULL
        CHECK(length(group_id) BETWEEN 1 AND 128 AND group_id NOT GLOB '*[^a-zA-Z0-9_-]*'),
    group_name TEXT NOT NULL CHECK(length(group_name) BETWEEN 1 AND 128)
) STRICT;

CREATE TABLE memberships (
    group_id TEXT NOT NULL REFERENCES chat_groups(group_id) ON DELETE CASCADE,
    muse_id TEXT NOT NULL REFERENCES muses(muse_id) ON DELETE CASCADE,
    PRIMARY KEY (group_id, muse_id)
) STRICT;
CREATE INDEX memberships_muse ON memberships(muse_id);

-- Use strong random bearer tokens. Save only their lowercase SHA-256 hex digests.
CREATE TABLE devices (
    device_id TEXT PRIMARY KEY NOT NULL CHECK(length(device_id) BETWEEN 1 AND 128),
    muse_id TEXT NOT NULL REFERENCES muses(muse_id) ON DELETE CASCADE,
    origin TEXT NOT NULL DEFAULT 'muse' CHECK(origin IN ('person', 'muse')),
    token_hash TEXT NOT NULL UNIQUE
        CHECK(length(token_hash) = 64 AND token_hash NOT GLOB '*[^a-f0-9]*'),
    revoked_at INTEGER
) STRICT;
CREATE INDEX devices_muse ON devices(muse_id);
