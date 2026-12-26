-- NULL preserves existing groups and outstanding applications. The Room
-- validates text and individual choices before storing a canonical snapshot.
ALTER TABLE chat_groups ADD COLUMN join_question TEXT CHECK (
    join_question IS NULL OR (
        join_mode='approval' AND json_valid(join_question)
        AND json_type(join_question,'$.id') IS 'text'
        AND json_type(join_question,'$.prompt') IS 'text'
        AND (
            (json_extract(join_question,'$.type') IS 'text'
             AND json_type(join_question,'$.options') IS NULL
             AND json_extract(join_question,'$.review') IS 'manual')
            OR (json_extract(join_question,'$.type') IN ('single','multiple')
                AND json_array_length(join_question,'$.options') BETWEEN 2 AND 5)
        )
        AND (
            (json_extract(join_question,'$.review') IS 'manual'
             AND json_type(join_question,'$.correct') IS NULL)
            OR (json_extract(join_question,'$.review') IS 'auto'
                AND json_array_length(join_question,'$.correct')>0)
        )
    ) IS TRUE
);
ALTER TABLE join_applications ADD COLUMN join_response TEXT CHECK (
    join_response IS NULL OR (
        json_valid(join_response) AND json_type(join_response,'$.question') IS 'object'
        AND ((json_extract(join_response,'$.question.type') IS 'text'
              AND json_type(join_response,'$.answer') IS 'text')
          OR (json_extract(join_response,'$.question.type') IN ('single','multiple')
              AND json_array_length(join_response,'$.answer')>0))
    ) IS TRUE
);
-- A legacy open-group invitation acceptance also has op=invite_accept or
-- apply. Only a graded write can identify the question it answered.
ALTER TABLE admission_audit ADD COLUMN question_id TEXT;

CREATE TRIGGER check_join_response BEFORE INSERT ON join_applications BEGIN
    SELECT RAISE(ABORT,'Admission is no longer available')
    WHERE NOT EXISTS (
        SELECT 1 FROM live_groups g WHERE g.group_id=NEW.group_id AND g.join_mode='approval'
        AND ((g.join_question IS NULL AND NEW.join_response IS NULL)
          OR (json_extract(g.join_question,'$.review')='manual'
              AND json_extract(NEW.join_response,'$.question')=json(g.join_question)))
    );
END;

CREATE TRIGGER keep_join_response BEFORE UPDATE OF join_response ON join_applications
WHEN NEW.join_response IS NOT OLD.join_response BEGIN
    SELECT RAISE(ABORT,'Application response is immutable');
END;

-- The policy update must close outstanding reviews in the same batch first.
CREATE TRIGGER check_question_change BEFORE UPDATE OF join_question ON chat_groups
WHEN NEW.join_question IS NOT OLD.join_question BEGIN
    SELECT RAISE(ABORT,'Admission is no longer available')
    WHERE EXISTS (SELECT 1 FROM join_applications WHERE group_id=OLD.group_id AND status='pending');
END;

-- Keep 0009's public and invitation checks for every path. Automatic review
-- commits a join directly, without creating or deciding a manual application.
DROP TRIGGER check_admission;
CREATE TRIGGER check_admission BEFORE INSERT ON admission_audit
WHEN NEW.result IN ('applied','joined')
BEGIN
    SELECT RAISE(ABORT,'Admission is no longer available')
    WHERE NOT EXISTS (
        SELECT 1 FROM live_groups g WHERE g.group_id=NEW.group_id AND g.owner_muse_id IS NOT NULL
        AND (SELECT count(*) FROM memberships m WHERE m.group_id=g.group_id)<g.capacity
        AND NOT EXISTS(SELECT 1 FROM memberships m WHERE m.group_id=g.group_id AND m.muse_id=NEW.subject_id)
        AND NOT EXISTS(SELECT 1 FROM bans b WHERE b.group_id=g.group_id AND b.muse_id=NEW.subject_id)
        AND (
            (NEW.invite_id='' AND g.is_public=1)
            OR (NEW.invite_id<>'' AND EXISTS (
                SELECT 1 FROM live_invitations i WHERE i.group_id=g.group_id AND i.invite_id=NEW.invite_id
                AND (i.target_id IS NULL OR i.target_id=NEW.subject_id)
                AND NOT EXISTS(SELECT 1 FROM invite_blocks b WHERE b.recipient_id=NEW.subject_id AND b.source_id=i.inviter_id)
            ))
        )
        AND (
            (g.join_mode='open' AND NEW.question_id IS NULL AND NEW.result='joined' AND NEW.application_id=''
             AND NEW.actor_id=NEW.subject_id AND (
                (NEW.invite_id='' AND NEW.op='join')
                OR (NEW.invite_id<>'' AND NEW.op IN ('invite_accept','apply'))
             ))
            OR (g.join_mode='approval' AND json_extract(g.join_question,'$.review')='auto'
                AND NEW.question_id=json_extract(g.join_question,'$.id')
                AND NEW.result='joined' AND NEW.application_id='' AND NEW.actor_id=NEW.subject_id
                AND (NEW.op='apply' OR (NEW.invite_id<>'' AND NEW.op='invite_accept')))
            OR (g.join_mode='approval' AND NEW.question_id IS NULL AND NEW.application_id<>''
                AND coalesce(json_extract(g.join_question,'$.review'),'manual')='manual' AND (
                (NEW.result='applied' AND NEW.actor_id=NEW.subject_id AND
                    (NEW.op='apply' OR (NEW.invite_id<>'' AND NEW.op='invite_accept')))
                OR (NEW.result='joined' AND NEW.op='application_decide' AND g.owner_muse_id=NEW.actor_id
                    AND EXISTS (
                        SELECT 1 FROM join_applications a
                        WHERE a.group_id=g.group_id AND a.application_id=NEW.application_id
                        AND a.applicant_id=NEW.subject_id AND coalesce(a.invite_id,'')=NEW.invite_id
                        AND a.status='pending' AND a.expires_at>unixepoch()
                        AND json_extract(a.join_response,'$.question') IS json(g.join_question)
                    ))
            ))
        )
    );
END;
