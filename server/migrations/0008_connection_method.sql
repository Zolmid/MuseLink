-- Pre-existing requests used a private link, even after it was cleared.
ALTER TABLE connections ADD COLUMN method TEXT NOT NULL DEFAULT 'link'
    CHECK (method IN ('link','name') AND (method <> 'name' OR link IS NULL));
-- Once a common membership ends, rejoining must not reopen the handoff.
ALTER TABLE connections ADD COLUMN handoff_closed INTEGER NOT NULL DEFAULT 0
    CHECK (handoff_closed IN (0,1));
UPDATE connections SET handoff_closed=1 WHERE status='official' AND link IS NULL;
