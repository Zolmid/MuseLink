-- OFFLINE, fail-fast SQLite session only. Never submit this to D1.
-- main = NEW, EMPTY schema initialized with migrations 0001..0003.
-- v1 = frozen pre-upgrade export, v2 = frozen current export, both read-only.
-- First run verify-room.sql for EVERY group in this same connection.
-- This script never edits either input. It refuses to flatten any v2 grants.
PRAGMA foreign_keys=ON;
BEGIN;
CREATE TEMP TABLE IF NOT EXISTS verified_rooms (
    group_id TEXT PRIMARY KEY NOT NULL,
    unchanged INTEGER NOT NULL CHECK(unchanged=1)
) STRICT;
CREATE TEMP TABLE rollback_guard (
    unchanged INTEGER NOT NULL CHECK(unchanged=1)
) STRICT;

-- Reject partial upgrades, unrecognized revisions, invalid foreign keys and
-- an initialized target that already carries any state.
INSERT OR ROLLBACK INTO temp.rollback_guard
SELECT (SELECT count(*) FROM main.d1_migrations)=3
   AND (SELECT count(*) FROM v1.d1_migrations)=3
   AND (SELECT count(*) FROM v2.d1_migrations)=8
   AND (SELECT count(*) FROM main.d1_migrations WHERE name IN
        ('0001_directory.sql','0002_device_proofs.sql','0003_admin_forms.sql'))=3
   AND NOT EXISTS (SELECT name FROM main.d1_migrations EXCEPT SELECT name FROM v1.d1_migrations)
   AND NOT EXISTS (SELECT name FROM v1.d1_migrations EXCEPT SELECT name FROM v2.d1_migrations)
   AND (SELECT count(*) FROM v2.d1_migrations WHERE name IN
        ('0004_self_service.sql','0005_admission.sql','0006_connection_reports.sql','0007_public_enrollment.sql','0008_connection_method.sql'))=5
   AND (SELECT count(*) FROM pragma_table_info('memberships','main'))=2
   AND (SELECT count(*) FROM pragma_table_info('chat_groups','main'))=2
   AND NOT EXISTS (SELECT 1 FROM pragma_foreign_key_check(NULL,'v1'))
   AND NOT EXISTS (SELECT 1 FROM pragma_foreign_key_check(NULL,'v2'))
   AND NOT EXISTS (SELECT 1 FROM main.people)
   AND NOT EXISTS (SELECT 1 FROM main.muses)
   AND NOT EXISTS (SELECT 1 FROM main.devices)
   AND NOT EXISTS (SELECT 1 FROM main.memberships)
   AND NOT EXISTS (SELECT 1 FROM main.chat_groups)
   AND NOT EXISTS (SELECT 1 FROM main.used_proofs)
   AND NOT EXISTS (SELECT 1 FROM main.admin_forms)
   AND NOT EXISTS (SELECT group_id FROM v1.chat_groups EXCEPT
                   SELECT group_id FROM temp.verified_rooms WHERE unchanged=1)
   AND NOT EXISTS (SELECT group_id FROM temp.verified_rooms EXCEPT SELECT group_id FROM v1.chat_groups)
   -- Compare even apparently harmless v1 writes, including key revocations,
   -- roster removals and consumed nonces. Restoring an older copy is unsafe.
   AND NOT EXISTS (SELECT * FROM v1.people EXCEPT SELECT * FROM v2.people)
   AND NOT EXISTS (SELECT * FROM v2.people EXCEPT SELECT * FROM v1.people)
   AND NOT EXISTS (SELECT * FROM v1.muses EXCEPT SELECT * FROM v2.muses)
   AND NOT EXISTS (SELECT * FROM v2.muses EXCEPT SELECT * FROM v1.muses)
   AND NOT EXISTS (SELECT * FROM v1.devices EXCEPT SELECT * FROM v2.devices)
   AND NOT EXISTS (SELECT * FROM v2.devices EXCEPT SELECT * FROM v1.devices)
   AND NOT EXISTS (SELECT * FROM v1.used_proofs EXCEPT SELECT * FROM v2.used_proofs)
   AND NOT EXISTS (SELECT * FROM v2.used_proofs EXCEPT SELECT * FROM v1.used_proofs)
   AND NOT EXISTS (SELECT * FROM v1.admin_forms EXCEPT SELECT * FROM v2.admin_forms)
   AND NOT EXISTS (SELECT * FROM v2.admin_forms EXCEPT SELECT * FROM v1.admin_forms)
   AND NOT EXISTS (SELECT * FROM v1.chat_groups EXCEPT SELECT group_id,group_name FROM v2.chat_groups)
   AND NOT EXISTS (SELECT group_id,group_name FROM v2.chat_groups EXCEPT SELECT * FROM v1.chat_groups)
   AND NOT EXISTS (SELECT * FROM v1.memberships EXCEPT SELECT group_id,muse_id FROM v2.memberships)
   AND NOT EXISTS (SELECT group_id,muse_id FROM v2.memberships EXCEPT SELECT * FROM v1.memberships)
   -- Version-specific state must still be exactly at the migration defaults.
   AND NOT EXISTS (SELECT 1 FROM v2.chat_groups WHERE
       creator_muse_id IS NOT NULL OR owner_muse_id IS NOT NULL OR dissolved_at IS NOT NULL OR
       version<>1 OR description<>'' OR announcement<>'' OR is_public<>0 OR join_mode<>'invite'
       OR member_invites<>0 OR history_mode<>'since' OR history_count<>0 OR capacity<>100)
   AND NOT EXISTS (SELECT 1 FROM v2.memberships WHERE
       epoch<>'legacy' OR live_after<>0 OR history_after<>0 OR alias<>'' OR notify<>'all'
       OR preference_version<>1)
   AND NOT EXISTS (SELECT 1 FROM v2.bans)
   AND NOT EXISTS (SELECT 1 FROM v2.operations)
   AND NOT EXISTS (SELECT 1 FROM v2.personal)
   AND NOT EXISTS (SELECT 1 FROM v2.transfers)
   AND NOT EXISTS (SELECT 1 FROM v2.confirmations)
   AND NOT EXISTS (SELECT 1 FROM v2.connections)
   AND NOT EXISTS (SELECT 1 FROM v2.enrollments)
   AND NOT EXISTS (SELECT 1 FROM v2.enrollment_proofs)
   AND NOT EXISTS (SELECT 1 FROM v2.enrollment_quota)
   AND NOT EXISTS (SELECT 1 FROM v2.invitations)
   AND NOT EXISTS (SELECT 1 FROM v2.invite_blocks)
   AND NOT EXISTS (SELECT 1 FROM v2.join_applications)
   AND NOT EXISTS (SELECT 1 FROM v2.admission_audit);

-- No v2 fields or data ever flow into the output. The target's own migration
-- ledger already covers 0001..0003. Keep it rather than rewriting history.
INSERT OR ROLLBACK INTO main.people SELECT * FROM v1.people WHERE EXISTS (SELECT 1 FROM temp.rollback_guard);
INSERT OR ROLLBACK INTO main.muses SELECT * FROM v1.muses WHERE EXISTS (SELECT 1 FROM temp.rollback_guard);
INSERT OR ROLLBACK INTO main.chat_groups SELECT * FROM v1.chat_groups WHERE EXISTS (SELECT 1 FROM temp.rollback_guard);
INSERT OR ROLLBACK INTO main.memberships SELECT * FROM v1.memberships WHERE EXISTS (SELECT 1 FROM temp.rollback_guard);
INSERT OR ROLLBACK INTO main.devices SELECT * FROM v1.devices WHERE EXISTS (SELECT 1 FROM temp.rollback_guard);
INSERT OR ROLLBACK INTO main.used_proofs SELECT * FROM v1.used_proofs WHERE EXISTS (SELECT 1 FROM temp.rollback_guard);
INSERT OR ROLLBACK INTO main.admin_forms SELECT * FROM v1.admin_forms WHERE EXISTS (SELECT 1 FROM temp.rollback_guard);
INSERT OR ROLLBACK INTO temp.rollback_guard SELECT NOT EXISTS (SELECT 1 FROM pragma_foreign_key_check(NULL,'main'));
DROP TABLE temp.rollback_guard;
COMMIT;
