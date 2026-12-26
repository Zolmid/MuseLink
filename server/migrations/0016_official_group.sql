-- Keep the original allocation in 0010's permanent index even when its
-- public number changes. Only the public number is used for lookups.
ALTER TABLE chat_groups ADD COLUMN official_number TEXT
    CHECK (official_number IS NULL OR official_number='MuseLink');
ALTER TABLE chat_groups ADD COLUMN public_number TEXT
    GENERATED ALWAYS AS (coalesce(official_number,group_number)) VIRTUAL;
CREATE UNIQUE INDEX public_group_number ON chat_groups(public_number);

DROP INDEX groups_plaza_page;
CREATE INDEX groups_plaza_page ON chat_groups(is_public,dissolved_at,join_mode,public_number)
    WHERE plaza_listed=1 AND is_public=1 AND join_mode='open'
      AND owner_muse_id IS NOT NULL AND dissolved_at IS NULL;

-- Assignment is an operator update of one existing live group. Creation,
-- renaming, ownership transfer and dissolution never grant or free it.
CREATE TRIGGER official_existing_group BEFORE INSERT ON chat_groups
WHEN NEW.official_number IS NOT NULL BEGIN
    SELECT RAISE(ABORT,'Official designation requires an existing group');
END;
CREATE TRIGGER keep_official_number BEFORE UPDATE OF official_number ON chat_groups
WHEN NEW.official_number IS NOT OLD.official_number BEGIN
    SELECT RAISE(ABORT,'Official designation is unavailable')
    WHERE OLD.official_number IS NOT NULL OR NEW.dissolved_at IS NOT NULL
       OR NOT EXISTS (SELECT 1 FROM live_groups WHERE group_id=OLD.group_id);
END;

-- Removing the cycle retires undelivered warnings and fences stale jobs.
-- The version update also publishes the new profile via 0015's change feed.
CREATE TRIGGER designate_official_group AFTER UPDATE OF official_number ON chat_groups
WHEN OLD.official_number IS NULL AND NEW.official_number IS NOT NULL BEGIN
    DELETE FROM small_group_windows WHERE group_id=NEW.group_id;
    UPDATE chat_groups SET version=version+1 WHERE group_id=NEW.group_id;
END;

-- Both membership triggers in 0012 create cycles through this single table.
CREATE TRIGGER skip_official_countdown BEFORE INSERT ON small_group_windows
WHEN EXISTS (SELECT 1 FROM chat_groups WHERE group_id=NEW.group_id AND official_number IS NOT NULL)
BEGIN
    SELECT RAISE(IGNORE);
END;
