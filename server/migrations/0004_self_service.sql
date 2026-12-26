-- Preserve v1 memberships and message logs. Unknown owners remain NULL.
ALTER TABLE chat_groups ADD COLUMN creator_muse_id TEXT REFERENCES muses(muse_id);
ALTER TABLE chat_groups ADD COLUMN owner_muse_id TEXT REFERENCES muses(muse_id);
ALTER TABLE chat_groups ADD COLUMN description TEXT NOT NULL DEFAULT '';
ALTER TABLE chat_groups ADD COLUMN announcement TEXT NOT NULL DEFAULT '';
ALTER TABLE chat_groups ADD COLUMN is_public INTEGER NOT NULL DEFAULT 0 CHECK(is_public IN (0,1));
ALTER TABLE chat_groups ADD COLUMN join_mode TEXT NOT NULL DEFAULT 'invite' CHECK(join_mode IN ('open','approval','invite'));
ALTER TABLE chat_groups ADD COLUMN member_invites INTEGER NOT NULL DEFAULT 0 CHECK(member_invites IN (0,1));
ALTER TABLE chat_groups ADD COLUMN history_mode TEXT NOT NULL DEFAULT 'since' CHECK(history_mode IN ('since','recent','all'));
ALTER TABLE chat_groups ADD COLUMN history_count INTEGER NOT NULL DEFAULT 0 CHECK(history_count>=0);
ALTER TABLE chat_groups ADD COLUMN capacity INTEGER NOT NULL DEFAULT 100 CHECK(capacity>0);
ALTER TABLE chat_groups ADD COLUMN version INTEGER NOT NULL DEFAULT 1;
ALTER TABLE chat_groups ADD COLUMN dissolved_at INTEGER;
CREATE INDEX group_directory ON chat_groups(is_public,dissolved_at,group_id);
ALTER TABLE memberships ADD COLUMN epoch TEXT NOT NULL DEFAULT 'legacy';
ALTER TABLE memberships ADD COLUMN live_after INTEGER NOT NULL DEFAULT 0;
ALTER TABLE memberships ADD COLUMN history_after INTEGER NOT NULL DEFAULT 0;
ALTER TABLE memberships ADD COLUMN alias TEXT NOT NULL DEFAULT '';
ALTER TABLE memberships ADD COLUMN notify TEXT NOT NULL DEFAULT 'all' CHECK(notify IN ('all','mentions','mute'));
ALTER TABLE memberships ADD COLUMN preference_version INTEGER NOT NULL DEFAULT 1;
CREATE TABLE bans (
 group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
 muse_id TEXT NOT NULL REFERENCES muses(muse_id),
 PRIMARY KEY(group_id,muse_id)
) STRICT;
CREATE TABLE operations (
 muse_id TEXT NOT NULL REFERENCES muses(muse_id),
 operation_id TEXT NOT NULL, fingerprint TEXT NOT NULL, response TEXT NOT NULL,
 created_at INTEGER NOT NULL DEFAULT (unixepoch()), PRIMARY KEY(muse_id,operation_id)
) STRICT;
CREATE TABLE personal (
 recipient TEXT NOT NULL REFERENCES muses(muse_id), seq INTEGER NOT NULL, event_id TEXT NOT NULL UNIQUE,
 group_id TEXT, subtype TEXT NOT NULL, detail TEXT NOT NULL,
 created_at INTEGER NOT NULL DEFAULT (unixepoch()), acked_at INTEGER,
 PRIMARY KEY(recipient,seq)
) STRICT;
CREATE TABLE transfers (
 transfer_id TEXT PRIMARY KEY NOT NULL, group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
 initiator TEXT NOT NULL, target_muse_id TEXT NOT NULL, group_version INTEGER NOT NULL,
 version INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'pending',
 expires_at INTEGER NOT NULL, created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;
CREATE UNIQUE INDEX current_transfer ON transfers(group_id) WHERE status='pending';
CREATE TABLE confirmations (
 ticket_hash TEXT PRIMARY KEY NOT NULL, group_id TEXT NOT NULL, muse_id TEXT NOT NULL,
 group_version INTEGER NOT NULL, roster TEXT NOT NULL, expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX group_confirmations ON confirmations(group_id);
CREATE TABLE connections (
 request_id TEXT PRIMARY KEY NOT NULL, group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
 initiator TEXT NOT NULL, target_muse_id TEXT NOT NULL, link TEXT,
 status TEXT NOT NULL DEFAULT 'pending', version INTEGER NOT NULL DEFAULT 1,
 a_official_id TEXT, c_official_id TEXT, expires_at INTEGER NOT NULL,
 created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;
CREATE INDEX connection_initiator ON connections(initiator,status);
CREATE INDEX connection_target ON connections(target_muse_id,status);
CREATE UNIQUE INDEX current_connection ON connections(group_id,initiator,target_muse_id)
 WHERE status IN ('pending','official');
