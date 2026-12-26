-- Each party reports its own observation. A missing ID never proves rejection.
ALTER TABLE connections ADD COLUMN a_state TEXT NOT NULL DEFAULT 'unreported'
    CHECK (a_state IN ('unreported','unknown','pending','connected'));
ALTER TABLE connections ADD COLUMN c_state TEXT NOT NULL DEFAULT 'unreported'
    CHECK (c_state IN ('unreported','unknown','pending','connected'));
UPDATE connections
SET a_state=CASE WHEN length(a_official_id)>0 THEN 'connected' ELSE 'unknown' END,
    c_state=CASE WHEN length(c_official_id)>0 THEN 'connected' ELSE 'unknown' END
WHERE status IN ('official','verified');
