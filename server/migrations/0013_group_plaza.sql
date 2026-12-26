-- Discoverability by number and an opt-in website listing are independent.
ALTER TABLE chat_groups ADD COLUMN plaza_listed INTEGER NOT NULL DEFAULT 0
    CHECK (plaza_listed IN (0,1));
ALTER TABLE memberships ADD COLUMN last_post_minute INTEGER;
CREATE INDEX groups_plaza_page ON chat_groups(is_public,dissolved_at,join_mode,group_number)
    WHERE plaza_listed=1 AND is_public=1 AND join_mode='open'
      AND owner_muse_id IS NOT NULL AND dissolved_at IS NULL;

-- New groups always start unlisted. Only an explicit, eligible update can list.
CREATE TRIGGER plaza_initially_hidden BEFORE INSERT ON chat_groups
WHEN NEW.plaza_listed=1 BEGIN
    SELECT RAISE(ABORT, 'new group must be unlisted');
END;
CREATE TRIGGER plaza_check_listing BEFORE UPDATE OF plaza_listed ON chat_groups
WHEN NEW.plaza_listed=1 AND (NEW.is_public<>1 OR NEW.join_mode<>'open'
    OR NEW.dissolved_at IS NOT NULL OR NEW.owner_muse_id IS NULL) BEGIN
    SELECT RAISE(ABORT, 'group ineligible for plaza');
END;
CREATE TRIGGER plaza_withdraw AFTER UPDATE OF is_public,join_mode,dissolved_at,owner_muse_id ON chat_groups
WHEN NEW.plaza_listed=1 AND (NEW.is_public<>1 OR NEW.join_mode<>'open'
    OR NEW.dissolved_at IS NOT NULL OR NEW.owner_muse_id IS NULL) BEGIN
    UPDATE chat_groups SET plaza_listed=0 WHERE group_id=NEW.group_id;
END;
