-- A file is owned by a group, but the underlying content can have many owners.
-- Keep S3 identifiers out of command receipts, messages and client-visible IDs.
CREATE TABLE file_objects (
    sha256 TEXT PRIMARY KEY NOT NULL CHECK(length(sha256)=64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    size INTEGER NOT NULL CHECK(size>=0),
    ready INTEGER NOT NULL DEFAULT 0 CHECK(ready IN(0,1)),
    collecting INTEGER NOT NULL DEFAULT 0 CHECK(collecting IN(0,1)),
    -- NULL while referenced, zero when eligible, deadline during collection.
    lease_until INTEGER DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;
CREATE INDEX file_collect_due ON file_objects(lease_until) WHERE lease_until IS NOT NULL;

CREATE TABLE file_refs (
    file_ref TEXT PRIMARY KEY NOT NULL,
    sha256 TEXT NOT NULL REFERENCES file_objects(sha256),
    name TEXT NOT NULL, mime TEXT NOT NULL, detected_mime TEXT NOT NULL,
    size INTEGER NOT NULL,
    group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
    uploader_muse_id TEXT NOT NULL REFERENCES muses(muse_id),
    uploader_epoch TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    expires_at INTEGER NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN(0,1))
) STRICT;
CREATE INDEX file_expiry ON file_refs(expires_at) WHERE pinned=0;
CREATE INDEX file_by_content ON file_refs(sha256,group_id,uploader_muse_id,uploader_epoch);
CREATE INDEX file_by_group ON file_refs(group_id);

CREATE TABLE file_uploads (
    upload_id TEXT PRIMARY KEY NOT NULL,
    multipart TEXT NOT NULL,
    sha256 TEXT NOT NULL REFERENCES file_objects(sha256),
    group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
    uploader_muse_id TEXT NOT NULL REFERENCES muses(muse_id),
    uploader_epoch TEXT NOT NULL,
    name TEXT NOT NULL, mime TEXT NOT NULL, detected_mime TEXT NOT NULL,
    size INTEGER NOT NULL CHECK(size>=0),
    chunk_size_bytes INTEGER NOT NULL CHECK(chunk_size_bytes>0),
    expires_at INTEGER NOT NULL,
    file_ref TEXT REFERENCES file_refs(file_ref) ON DELETE CASCADE,
    cancelled INTEGER NOT NULL DEFAULT 0 CHECK(cancelled IN(0,1)),
    retry_after INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX file_sessions ON file_uploads(sha256,group_id,uploader_muse_id,uploader_epoch);
CREATE INDEX file_upload_expiry ON file_uploads(expires_at) WHERE file_ref IS NOT NULL;
CREATE INDEX file_upload_abort_due ON file_uploads(
    CASE WHEN cancelled=1 THEN retry_after ELSE expires_at END
) WHERE file_ref IS NULL;
CREATE INDEX file_upload_reference ON file_uploads(file_ref) WHERE file_ref IS NOT NULL;
CREATE INDEX file_upload_group ON file_uploads(group_id);

CREATE TRIGGER file_ref_guard BEFORE INSERT ON file_refs BEGIN
    SELECT RAISE(ABORT,'file reference conflict') WHERE NOT EXISTS(
      SELECT 1 FROM file_objects o JOIN memberships m JOIN chat_groups g ON g.group_id=m.group_id
       WHERE o.sha256=NEW.sha256 AND o.ready=1 AND o.collecting=0 AND o.size=NEW.size
         AND m.group_id=NEW.group_id AND m.muse_id=NEW.uploader_muse_id AND m.epoch=NEW.uploader_epoch
         AND g.dissolved_at IS NULL
    );
END;
CREATE TRIGGER file_upload_guard BEFORE INSERT ON file_uploads BEGIN
    SELECT RAISE(ABORT,'file upload conflict') WHERE NOT EXISTS(
      SELECT 1 FROM file_objects o JOIN memberships m JOIN chat_groups g ON g.group_id=m.group_id
       WHERE o.sha256=NEW.sha256 AND o.collecting=0 AND o.size=NEW.size
         AND m.group_id=NEW.group_id AND m.muse_id=NEW.uploader_muse_id AND m.epoch=NEW.uploader_epoch
         AND g.dissolved_at IS NULL
    );
END;
CREATE TRIGGER file_leave AFTER DELETE ON memberships BEGIN
    UPDATE file_uploads SET cancelled=1 WHERE group_id=OLD.group_id
      AND uploader_muse_id=OLD.muse_id AND uploader_epoch=OLD.epoch AND file_ref IS NULL;
END;
CREATE TRIGGER file_dissolution AFTER UPDATE OF dissolved_at ON chat_groups
WHEN NEW.dissolved_at IS NOT NULL AND OLD.dissolved_at IS NULL BEGIN
    DELETE FROM file_refs WHERE group_id=NEW.group_id;
    UPDATE file_uploads SET cancelled=1 WHERE group_id=NEW.group_id;
END;

-- Only unattached objects belong in the collection index. A pending
-- multipart session still owns the key until R2 confirms it is closed.
CREATE TRIGGER file_session_added AFTER INSERT ON file_uploads BEGIN
    UPDATE file_objects SET lease_until=NULL WHERE sha256=NEW.sha256 AND lease_until IS NOT NULL;
END;
CREATE TRIGGER file_ref_added AFTER INSERT ON file_refs BEGIN
    UPDATE file_objects SET lease_until=NULL WHERE sha256=NEW.sha256 AND lease_until IS NOT NULL;
END;
CREATE TRIGGER file_session_removed AFTER DELETE ON file_uploads BEGIN
    UPDATE file_objects SET lease_until=0 WHERE sha256=OLD.sha256 AND collecting=0
      AND NOT EXISTS(SELECT 1 FROM file_refs WHERE sha256=OLD.sha256)
      AND NOT EXISTS(SELECT 1 FROM file_uploads WHERE sha256=OLD.sha256);
END;
CREATE TRIGGER file_ref_removed AFTER DELETE ON file_refs BEGIN
    UPDATE file_objects SET lease_until=0 WHERE sha256=OLD.sha256 AND collecting=0
      AND NOT EXISTS(SELECT 1 FROM file_refs WHERE sha256=OLD.sha256)
      AND NOT EXISTS(SELECT 1 FROM file_uploads WHERE sha256=OLD.sha256);
END;

-- A forwarded reference has a fresh target identity and expiry. No public
-- history or cross-group identifiers are copied into user-facing metadata.
CREATE VIEW file_forward_guard AS SELECT file_ref AS source_ref,
    uploader_muse_id AS muse_id,uploader_epoch AS epoch FROM file_refs WHERE 0;
CREATE TRIGGER check_file_forward INSTEAD OF INSERT ON file_forward_guard BEGIN
    SELECT RAISE(ABORT,'source file changed') WHERE NOT EXISTS(
      SELECT 1 FROM file_refs f JOIN memberships m USING(group_id)
      WHERE f.file_ref=NEW.source_ref AND (f.pinned=1 OR f.expires_at>unixepoch())
           AND m.muse_id=NEW.muse_id AND m.epoch=NEW.epoch
    );
END;
