-- Visibility controls discovery and whether a group can be joined without
-- an invitation. Review is independent of visibility and invitation type.
UPDATE chat_groups SET join_mode='approval' WHERE join_mode='invite';

-- 0004's column default and older writers can still supply 'invite'.
CREATE TRIGGER normalize_join_mode_insert AFTER INSERT ON chat_groups
WHEN NEW.join_mode='invite'
BEGIN
    UPDATE chat_groups SET join_mode='approval' WHERE group_id=NEW.group_id;
END;

CREATE TRIGGER normalize_join_mode_update AFTER UPDATE OF join_mode ON chat_groups
WHEN NEW.join_mode='invite'
BEGIN
    UPDATE chat_groups SET join_mode='approval' WHERE group_id=NEW.group_id;
END;

-- Previously, even open groups reviewed forwarded invitations. Close these
-- applications without consuming the invitation or auto-joining the applicant.
-- One applicant can have pending requests in more than one group.
INSERT INTO personal(recipient,seq,event_id,group_id,subtype,detail)
SELECT a.applicant_id,
       (SELECT coalesce(max(seq),0) FROM personal p WHERE p.recipient=a.applicant_id)
         + row_number() OVER (PARTITION BY a.applicant_id ORDER BY a.application_id),
       'evt_'||lower(hex(randomblob(16))),a.group_id,'application_result',
       json_object('application_id',a.application_id,'status','invalid','version',a.version+1)
FROM join_applications a JOIN chat_groups g USING(group_id)
WHERE a.status='pending' AND a.expires_at>unixepoch() AND g.join_mode='open';

UPDATE join_applications SET status='invalid',version=version+1
WHERE status='pending' AND group_id IN (SELECT group_id FROM chat_groups WHERE join_mode='open');

-- Recheck both the admission path and its authority in the same transaction
-- that consumes the invitation and creates the membership.
DROP TRIGGER check_admission;
CREATE TRIGGER check_admission BEFORE INSERT ON admission_audit
WHEN NEW.result IN ('applied','joined')
BEGIN
    SELECT RAISE(ABORT,'Admission is no longer available')
    WHERE NOT EXISTS (
        SELECT 1 FROM chat_groups g WHERE g.group_id=NEW.group_id AND g.dissolved_at IS NULL
        AND g.owner_muse_id IS NOT NULL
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
            (g.join_mode='open' AND NEW.result='joined' AND NEW.application_id=''
             AND NEW.actor_id=NEW.subject_id AND (
                (NEW.invite_id='' AND NEW.op='join')
                OR (NEW.invite_id<>'' AND NEW.op IN ('invite_accept','apply'))
             ))
            OR (g.join_mode='approval' AND NEW.application_id<>'' AND (
                (NEW.result='applied' AND NEW.actor_id=NEW.subject_id AND
                    (NEW.op='apply' OR (NEW.invite_id<>'' AND NEW.op='invite_accept')))
                OR (NEW.result='joined' AND NEW.op='application_decide' AND g.owner_muse_id=NEW.actor_id
                    AND EXISTS (
                        SELECT 1 FROM join_applications a
                        WHERE a.group_id=g.group_id AND a.application_id=NEW.application_id
                        AND a.applicant_id=NEW.subject_id AND coalesce(a.invite_id,'')=NEW.invite_id
                        AND a.status='pending' AND a.expires_at>unixepoch()
                    ))
            ))
        )
    );
END;

-- Drive the pending inbox from the caller's own groups and transfers.
CREATE INDEX active_groups_by_owner ON chat_groups(owner_muse_id,group_id) WHERE dissolved_at IS NULL;
CREATE INDEX transfers_from ON transfers(initiator,transfer_id) WHERE status='pending';
CREATE INDEX transfers_to ON transfers(target_muse_id,transfer_id) WHERE status='pending';
