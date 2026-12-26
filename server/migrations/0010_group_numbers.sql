-- Store numbers as decimal text. All Room keys, memberships and cursors keep
-- their existing group_id. Dissolving a group never frees its number.
ALTER TABLE chat_groups ADD COLUMN group_number TEXT CHECK(
    group_number IS NULL OR
    (length(group_number)=12 AND substr(group_number,1,1)<>'0'
     AND group_number NOT GLOB '*[^0-9]*')
);
CREATE UNIQUE INDEX permanent_group_number ON chat_groups(group_number);

-- This view supplies candidates only for the backfill and older Workers
-- during rollout. The new Worker supplies Web Crypto candidates at creation.
CREATE VIEW available_group_number AS
WITH candidates(value) AS MATERIALIZED (
    SELECT CAST(100000000000 + abs(random() % 900000000000) AS TEXT)
    FROM json_each('[0,1,2,3,4,5,6,7]')
)
SELECT value FROM candidates c WHERE NOT EXISTS (
    SELECT 1 FROM chat_groups g WHERE g.group_number=c.value
) LIMIT 1;

-- Run one lookup per group, after any earlier assignment has become visible.
CREATE TRIGGER backfill_group_number AFTER UPDATE OF group_number ON chat_groups
WHEN NEW.group_number IS NULL
BEGIN
    UPDATE chat_groups SET group_number=coalesce((SELECT value FROM available_group_number),'')
    WHERE group_id=NEW.group_id;
END;
UPDATE chat_groups SET group_number=NULL WHERE group_number IS NULL;
DROP TRIGGER backfill_group_number;

CREATE TRIGGER assign_legacy_group_number AFTER INSERT ON chat_groups
WHEN NEW.group_number IS NULL
BEGIN
    UPDATE chat_groups SET group_number=coalesce((SELECT value FROM available_group_number),'')
    WHERE group_id=NEW.group_id;
END;

CREATE TRIGGER keep_group_number BEFORE UPDATE OF group_number ON chat_groups
WHEN OLD.group_number IS NOT NULL AND NEW.group_number IS NOT OLD.group_number
BEGIN
    SELECT RAISE(ABORT,'Group numbers are permanent');
END;

CREATE TRIGGER retain_group_number BEFORE DELETE ON chat_groups
BEGIN
    SELECT RAISE(ABORT,'Dissolve the group to retain its number');
END;
