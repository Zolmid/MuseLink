-- Only the latest state of a membership is needed. The clock belongs to
-- one Muse, advances in the same transaction as the mutation and is
-- independent of both group numbers and personal notification sequences.
CREATE TABLE directory_clocks (
    muse_id TEXT PRIMARY KEY NOT NULL REFERENCES muses(muse_id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK (revision BETWEEN 1 AND 9007199254740991),
    floor INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;

CREATE TABLE directory_changes (
    muse_id TEXT NOT NULL REFERENCES directory_clocks(muse_id) ON DELETE CASCADE,
    group_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    gone INTEGER NOT NULL CHECK (gone IN (0,1)),
    PRIMARY KEY (muse_id,group_id),
    UNIQUE (muse_id,revision)
) STRICT, WITHOUT ROWID;
CREATE INDEX directory_removed ON directory_changes(muse_id,revision) WHERE gone=1;

-- Also supports direct, ordered group lookups without sorting a whole roster.
CREATE INDEX memberships_directory ON memberships(muse_id,group_id);
DROP INDEX memberships_muse;

INSERT INTO directory_clocks(muse_id,revision)
SELECT muse_id,count(*) FROM memberships GROUP BY muse_id;
INSERT INTO directory_changes(muse_id,group_id,revision,gone)
SELECT m.muse_id,m.group_id,row_number() OVER (PARTITION BY m.muse_id ORDER BY m.group_id),
       g.dissolved_at IS NOT NULL
FROM memberships m JOIN chat_groups g USING(group_id);

CREATE VIEW directory_dirty AS
SELECT muse_id,group_id,gone FROM directory_changes WHERE 0;

CREATE TRIGGER directory_mark INSTEAD OF INSERT ON directory_dirty BEGIN
    INSERT INTO directory_clocks(muse_id,revision) VALUES(NEW.muse_id,1)
    ON CONFLICT(muse_id) DO UPDATE SET revision=revision+1;

    INSERT INTO directory_changes(muse_id,group_id,revision,gone)
    SELECT muse_id,NEW.group_id,revision,NEW.gone FROM directory_clocks WHERE muse_id=NEW.muse_id
    ON CONFLICT(muse_id,group_id) DO UPDATE SET revision=excluded.revision,gone=excluded.gone;

    -- Keep removals for the last 2048 revisions. Only an actual deletion
    -- of history invalidates a cursor. Never discard a live membership.
    UPDATE directory_clocks SET floor=(
        SELECT max(revision) FROM directory_changes
        WHERE muse_id=NEW.muse_id AND gone=1 AND revision<=directory_clocks.revision-2048
    ) WHERE NEW.gone=1 AND muse_id=NEW.muse_id AND EXISTS (
        SELECT 1 FROM directory_changes
        WHERE muse_id=NEW.muse_id AND gone=1 AND revision<=directory_clocks.revision-2048
    );
    DELETE FROM directory_changes WHERE NEW.gone=1 AND muse_id=NEW.muse_id AND gone=1
        AND revision<=(SELECT floor FROM directory_clocks WHERE muse_id=NEW.muse_id);
END;

-- Roster changes affect every member's count and may start/stop a countdown.
-- Read the final state at sync time, regardless of the order of AFTER triggers.
CREATE TRIGGER directory_join AFTER INSERT ON memberships BEGIN
    INSERT INTO directory_dirty SELECT muse_id,group_id,0
    FROM memberships WHERE group_id=NEW.group_id;
END;

CREATE TRIGGER directory_leave AFTER DELETE ON memberships
WHEN EXISTS (SELECT 1 FROM chat_groups WHERE group_id=OLD.group_id AND dissolved_at IS NULL)
BEGIN
    INSERT INTO directory_dirty SELECT OLD.muse_id,OLD.group_id,1
    WHERE EXISTS (SELECT 1 FROM muses WHERE muse_id=OLD.muse_id);
    INSERT INTO directory_dirty SELECT muse_id,group_id,0
    FROM memberships WHERE group_id=OLD.group_id;
END;

-- Personal preferences affect no other member. Chat activity and the
-- warning delivery marker never generate a directory revision.
CREATE TRIGGER directory_preferences AFTER UPDATE OF epoch,alias,notify,live_after,history_after,preference_version
ON memberships BEGIN
    INSERT INTO directory_dirty VALUES(NEW.muse_id,NEW.group_id,0);
END;

CREATE TRIGGER directory_profile AFTER UPDATE OF group_name,description,announcement,owner_muse_id,
    version,is_public,join_mode,join_question,plaza_listed,history_mode,history_count,
    member_invites,capacity,dissolved_at ON chat_groups
BEGIN
    INSERT INTO directory_dirty SELECT muse_id,group_id,NEW.dissolved_at IS NOT NULL
    FROM memberships WHERE group_id=NEW.group_id;
END;

-- Normal window transitions already have a roster mutation. An adjustment
-- to an existing window also changes the deadline returned to every member.
CREATE TRIGGER directory_window AFTER UPDATE OF cycle_id,started_at ON small_group_windows BEGIN
    INSERT INTO directory_dirty SELECT muse_id,group_id,0
    FROM memberships WHERE group_id=NEW.group_id;
END;
