-- One continuous period below three members. A fresh random ID distinguishes
-- two periods even if both membership changes commit in the same second.
CREATE TABLE small_group_windows (
    group_id TEXT PRIMARY KEY NOT NULL REFERENCES chat_groups(group_id),
    cycle_id TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    started_at INTEGER NOT NULL DEFAULT (unixepoch()),
    warn_at INTEGER AS (started_at + 172800),
    dissolve_at INTEGER AS (started_at + 432000),
    warned_at INTEGER,
    next_at INTEGER AS (CASE WHEN warned_at IS NULL THEN warn_at ELSE dissolve_at END)
) STRICT;
CREATE INDEX small_groups_due ON small_group_windows(next_at,group_id);

-- ACK clears personal.detail. Keep the delivery marker with the membership
-- instead so late arrivals do not cause an existing member to be warned twice.
ALTER TABLE memberships ADD COLUMN warned_cycle TEXT;

-- Prior rosters have no reliable start time. Give each live one- or two-member
-- group the full grace period from migration, including legacy ownerless groups.
INSERT INTO small_group_windows(group_id)
SELECT g.group_id FROM chat_groups g
WHERE g.dissolved_at IS NULL
  AND EXISTS (SELECT 1 FROM memberships WHERE group_id=g.group_id)
  AND NOT EXISTS (SELECT 1 FROM memberships WHERE group_id=g.group_id LIMIT 1 OFFSET 2);

-- New membership and expiry can cross while the Room is committing a batch.
-- At the deadline a late third member may no longer cancel that cycle.
CREATE TRIGGER small_group_admission BEFORE INSERT ON memberships BEGIN
    SELECT RAISE(ABORT,'Admission is no longer available')
    WHERE EXISTS (SELECT 1 FROM small_group_windows
                  WHERE group_id=NEW.group_id AND dissolve_at<=unixepoch())
       OR EXISTS (SELECT 1 FROM chat_groups
                  WHERE group_id=NEW.group_id AND dissolved_at IS NOT NULL);
END;

CREATE TRIGGER small_group_join AFTER INSERT ON memberships BEGIN
    DELETE FROM small_group_windows WHERE group_id=NEW.group_id
      AND EXISTS (SELECT 1 FROM memberships WHERE group_id=NEW.group_id LIMIT 1 OFFSET 2);
    -- A second member arriving after the first notice needs a reminder too.
    INSERT INTO small_group_windows(group_id)
    SELECT NEW.group_id
    WHERE NOT EXISTS (SELECT 1 FROM memberships WHERE group_id=NEW.group_id LIMIT 1 OFFSET 2)
    ON CONFLICT(group_id) DO UPDATE SET warned_at=NULL WHERE warned_at IS NOT NULL;
END;

CREATE TRIGGER small_group_leave AFTER DELETE ON memberships BEGIN
    DELETE FROM small_group_windows WHERE group_id=OLD.group_id
      AND NOT EXISTS (SELECT 1 FROM memberships WHERE group_id=OLD.group_id);
    INSERT INTO small_group_windows(group_id)
    SELECT OLD.group_id
    WHERE EXISTS (SELECT 1 FROM chat_groups WHERE group_id=OLD.group_id AND dissolved_at IS NULL)
      AND EXISTS (SELECT 1 FROM memberships WHERE group_id=OLD.group_id)
      AND NOT EXISTS (SELECT 1 FROM memberships WHERE group_id=OLD.group_id LIMIT 1 OFFSET 2)
    ON CONFLICT(group_id) DO NOTHING;
END;

CREATE TRIGGER small_group_closed AFTER UPDATE OF dissolved_at ON chat_groups
WHEN NEW.dissolved_at IS NOT NULL BEGIN
    DELETE FROM small_group_windows WHERE group_id=NEW.group_id;
END;

-- Access ends at the deadline even if cleanup runs a little later.
CREATE VIEW live_groups AS
SELECT g.* FROM chat_groups g
WHERE g.dissolved_at IS NULL
  AND NOT EXISTS (SELECT 1 FROM small_group_windows w
                  WHERE w.group_id=g.group_id AND w.dissolve_at<=unixepoch());

-- A forward is committed by the destination Room. The source deadline may
-- have passed since it read the reference, even before the source is swept.
CREATE TRIGGER small_group_forward_deadline INSTEAD OF INSERT ON file_forward_guard BEGIN
    SELECT RAISE(ABORT,'source file changed')
    WHERE EXISTS (SELECT 1 FROM file_refs f JOIN small_group_windows w USING(group_id)
                  WHERE f.file_ref=NEW.source_ref AND w.dissolve_at<=unixepoch());
END;

-- Place this write first in the dissolution batch, before any notices,
-- cancellations or membership removals. It leaves no persistent lock.
CREATE VIEW small_group_expiry_guard AS
SELECT group_id,cycle_id FROM small_group_windows WHERE 0;
CREATE TRIGGER check_small_group_expiry INSTEAD OF INSERT ON small_group_expiry_guard BEGIN
    SELECT RAISE(ABORT,'Small group window changed')
    WHERE NOT EXISTS (
        SELECT 1 FROM small_group_windows w JOIN chat_groups g USING(group_id)
        WHERE w.group_id=NEW.group_id AND w.cycle_id=NEW.cycle_id
          AND g.dissolved_at IS NULL AND w.dissolve_at<=unixepoch()
          AND EXISTS (SELECT 1 FROM memberships WHERE group_id=w.group_id)
          AND NOT EXISTS (SELECT 1 FROM memberships WHERE group_id=w.group_id LIMIT 1 OFFSET 2)
    );
END;
