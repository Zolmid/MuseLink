//! D1 statements shared by the scheduled collector and migration tests.
// User cancellation commits with its operation receipt. Existing collection
// leases stay valid, including when a request arrives during a cleanup retry.
pub const CANCEL_UPLOAD: &str = "UPDATE file_uploads SET cancelled=1
    WHERE upload_id=?1 AND uploader_muse_id=?2 AND file_ref IS NULL AND cancelled=0";

pub const EXPIRE_REFS: &str = "DELETE FROM file_refs WHERE rowid IN (
    SELECT rowid FROM file_refs WHERE pinned=0 AND expires_at<=unixepoch()
    ORDER BY expires_at LIMIT 500)";

// Completed uploads are receipts. Removing a reference also drops its
// completed session through the foreign key, including on dissolution.
pub const EXPIRE_RECEIPTS: &str = "DELETE FROM file_uploads WHERE rowid IN (
    SELECT rowid FROM file_uploads WHERE file_ref IS NOT NULL AND expires_at<=unixepoch()
    ORDER BY expires_at LIMIT 500)";

// A 20-minute lease outlasts a scheduled invocation's 15-minute wall time.
// The next invocation can still process unrelated expirations.
pub const CLAIM_ABORTS: &str = "UPDATE file_uploads SET cancelled=1,retry_after=unixepoch()+1200
    WHERE rowid IN (
        SELECT rowid FROM file_uploads WHERE file_ref IS NULL
        AND (CASE WHEN cancelled=1 THEN retry_after ELSE expires_at END)<=unixepoch()
        ORDER BY CASE WHEN cancelled=1 THEN retry_after ELSE expires_at END LIMIT 8)
    RETURNING upload_id,multipart,sha256,CAST(retry_after AS TEXT) AS lease";

pub const FINISH_ABORT: &str = "DELETE FROM file_uploads
    WHERE upload_id=?1 AND file_ref IS NULL AND cancelled=1 AND retry_after=?2";

pub const CLAIM_OBJECTS: &str = "UPDATE file_objects SET collecting=1,lease_until=unixepoch()+1200
    WHERE sha256 IN (
        SELECT sha256 FROM file_objects o WHERE lease_until<=unixepoch()
          AND NOT EXISTS(SELECT 1 FROM file_refs r WHERE r.sha256=o.sha256)
          AND NOT EXISTS(SELECT 1 FROM file_uploads s WHERE s.sha256=o.sha256)
        ORDER BY lease_until LIMIT 8)
    RETURNING sha256,CAST(lease_until AS TEXT) AS lease";

pub const FINISH_DELETE: &str = "DELETE FROM file_objects
    WHERE sha256=?1 AND collecting=1 AND lease_until=?2";
