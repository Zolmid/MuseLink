-- All changes to one group run through its Room. Invitation material is never
-- persisted here, in events or in operation receipts, only the lookup digest.
CREATE TABLE invitations (
    invite_id TEXT PRIMARY KEY NOT NULL,
    group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
    inviter_id TEXT NOT NULL REFERENCES muses(muse_id),
    inviter_epoch TEXT NOT NULL,
    target_id TEXT REFERENCES muses(muse_id),
    approved_by TEXT REFERENCES muses(muse_id),
    code_hash TEXT UNIQUE CHECK(code_hash IS NULL OR length(code_hash)=64),
    status TEXT NOT NULL CHECK(status IN ('pending','active','rejected','declined','revoked','used')),
    version INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    expires_at INTEGER NOT NULL,
    consumed_by TEXT REFERENCES muses(muse_id),
    owner_delivery TEXT NOT NULL DEFAULT 'generated',
    official_delivery TEXT NOT NULL DEFAULT 'generated',
    CHECK(target_id IS NULL OR target_id<>inviter_id),
    CHECK(status<>'used' OR (consumed_by IS NOT NULL AND (target_id IS NULL OR target_id=consumed_by)))
) STRICT;
CREATE INDEX invites_group ON invitations(group_id,status);
CREATE INDEX invites_in ON invitations(target_id,status);
CREATE INDEX invites_out ON invitations(inviter_id,status);

CREATE TABLE invite_blocks (
    recipient_id TEXT NOT NULL REFERENCES muses(muse_id),
    source_id TEXT NOT NULL REFERENCES muses(muse_id),
    PRIMARY KEY(recipient_id,source_id)
) STRICT;

CREATE TABLE join_applications (
    application_id TEXT PRIMARY KEY NOT NULL,
    group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
    applicant_id TEXT NOT NULL REFERENCES muses(muse_id),
    invite_id TEXT REFERENCES invitations(invite_id),
    reason TEXT NOT NULL CHECK(length(reason)<=240),
    version INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL CHECK(status IN ('pending','approved','rejected','cancelled','invalid')),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    expires_at INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX open_application ON join_applications(group_id,applicant_id) WHERE status='pending';
CREATE INDEX applications_by_invite ON join_applications(invite_id,status);
CREATE INDEX applications_by_muse ON join_applications(applicant_id,status);

-- Restrict all use of a live code to the current membership of its issuer.
-- Explicit grants belong to the current owner. No creator privileges.
CREATE VIEW live_invitations AS
SELECT i.*,g.group_name,g.description,g.join_mode,g.history_mode,g.history_count,g.owner_muse_id,
       u.muse_name AS inviter_name
FROM invitations i JOIN chat_groups g USING(group_id)
JOIN memberships m ON m.group_id=i.group_id AND m.muse_id=i.inviter_id AND m.epoch=i.inviter_epoch
JOIN muses u ON u.muse_id=i.inviter_id
WHERE i.status='active' AND i.expires_at>unixepoch() AND g.dissolved_at IS NULL
  AND g.owner_muse_id IS NOT NULL
  AND (i.inviter_id=g.owner_muse_id OR i.approved_by=g.owner_muse_id OR g.member_invites=1)
  AND NOT EXISTS(SELECT 1 FROM invite_blocks b WHERE b.recipient_id=i.target_id AND b.source_id=i.inviter_id);

-- Revoked privileges cannot reappear after a later ownership or policy change.
CREATE TRIGGER close_unauthorized_invites AFTER UPDATE OF owner_muse_id,member_invites ON chat_groups
WHEN NEW.member_invites=0
BEGIN
    UPDATE invitations SET status='revoked',version=version+1
    WHERE group_id=NEW.group_id AND status='active' AND inviter_id IS NOT NEW.owner_muse_id
      AND approved_by IS NOT NEW.owner_muse_id;
END;

CREATE TRIGGER close_invite_applications AFTER UPDATE OF status,code_hash ON invitations
WHEN OLD.status='active' AND (NEW.status<>'active' OR NEW.code_hash IS NOT OLD.code_hash)
BEGIN
    UPDATE join_applications SET status='invalid',version=version+1
    WHERE invite_id=OLD.invite_id AND status='pending';
END;

-- D1 and the Room use the same transaction for authorization, audit, consuming
-- a place, membership, notifications and the business operation receipt.
CREATE TABLE admission_audit (
    audit_seq INTEGER PRIMARY KEY,
    group_id TEXT NOT NULL REFERENCES chat_groups(group_id),
    actor_id TEXT NOT NULL,
    op TEXT NOT NULL,
    result TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    invite_id TEXT NOT NULL,
    application_id TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;
CREATE INDEX audit_group ON admission_audit(group_id,audit_seq);

-- Commit-time validation closes the gap between a preflight read and D1 batch
-- execution, notably when a code expires or another group blocks the issuer.
CREATE TRIGGER check_admission BEFORE INSERT ON admission_audit
WHEN NEW.result IN ('applied','joined')
BEGIN
    SELECT RAISE(ABORT,'Admission is no longer available')
    WHERE NOT EXISTS (
        SELECT 1 FROM chat_groups g WHERE g.group_id=NEW.group_id AND g.dissolved_at IS NULL
        AND g.owner_muse_id IS NOT NULL
        AND (SELECT count(*) FROM memberships m WHERE m.group_id=NEW.group_id)<g.capacity
        AND NOT EXISTS(SELECT 1 FROM memberships m WHERE m.group_id=g.group_id AND m.muse_id=NEW.subject_id)
        AND NOT EXISTS(SELECT 1 FROM bans b WHERE b.group_id=g.group_id AND b.muse_id=NEW.subject_id)
        AND (
            (NEW.invite_id='' AND g.is_public=1 AND
                ((g.join_mode='open' AND NEW.op='join') OR
                 (g.join_mode='approval' AND (NEW.result='applied' OR NEW.op='application_decide'))))
            OR EXISTS (
                SELECT 1 FROM live_invitations i WHERE i.group_id=g.group_id AND i.invite_id=NEW.invite_id
                AND (i.target_id IS NULL OR i.target_id=NEW.subject_id)
                AND NOT EXISTS(SELECT 1 FROM invite_blocks b WHERE b.recipient_id=NEW.subject_id AND b.source_id=i.inviter_id)
                AND (NEW.result='applied' OR NEW.op='application_decide' OR
                     (i.target_id=NEW.subject_id AND g.join_mode<>'approval'))
            )
        )
        AND ((NEW.op<>'application_decide' AND NEW.actor_id=NEW.subject_id)
            OR (NEW.op='application_decide' AND g.owner_muse_id=NEW.actor_id AND EXISTS(
                SELECT 1 FROM join_applications a WHERE a.group_id=g.group_id AND a.application_id=NEW.application_id
                AND a.applicant_id=NEW.subject_id AND coalesce(a.invite_id,'')=NEW.invite_id
                AND a.status='pending' AND a.expires_at>unixepoch()
            )))
    );
END;
