-- Attach frozen 0008 and 0010 exports read-only as v8 and v10. Run before
-- reopening traffic. Each result names a failed check, never a private row.
-- This compares the directory transition only. A clean result cannot prove
-- that no client observed a new number or that Room storage is unchanged.
WITH expected_groups AS (
    SELECT group_id,group_name,creator_muse_id,owner_muse_id,description,announcement,
           is_public,CASE join_mode WHEN 'invite' THEN 'approval' ELSE join_mode END,
           member_invites,history_mode,history_count,capacity,version,dissolved_at
    FROM v8.chat_groups
),
expected_applications AS (
    SELECT a.application_id,a.group_id,a.applicant_id,a.invite_id,a.reason,
           a.version+(g.join_mode='open' AND a.status='pending'),
           CASE WHEN g.join_mode='open' AND a.status='pending' THEN 'invalid' ELSE a.status END,
           a.created_at,a.expires_at
    FROM v8.join_applications a JOIN v8.chat_groups g USING(group_id)
)
SELECT 'migration_ledger' AS mismatch
WHERE (SELECT count(*) FROM v8.d1_migrations)<>8
   OR (SELECT count(*) FROM v10.d1_migrations)<>10
   OR NOT EXISTS (SELECT 1 FROM v8.d1_migrations WHERE name='0008_connection_method.sql')
   OR EXISTS (SELECT name FROM v8.d1_migrations EXCEPT SELECT name FROM v10.d1_migrations)
   OR (SELECT count(*) FROM v10.d1_migrations
       WHERE name IN ('0009_group_admission.sql','0010_group_numbers.sql'))<>2
UNION ALL SELECT 'foreign_keys'
WHERE EXISTS (SELECT 1 FROM pragma_foreign_key_check(NULL,'v8'))
   OR EXISTS (SELECT 1 FROM pragma_foreign_key_check(NULL,'v10'))
UNION ALL SELECT 'group_numbers'
WHERE (SELECT count(DISTINCT group_number) FROM v10.chat_groups)<>(SELECT count(*) FROM v10.chat_groups)
   OR EXISTS (SELECT 1 FROM v10.chat_groups WHERE length(group_number)<>12
              OR substr(group_number,1,1)='0' OR group_number GLOB '*[^0-9]*')
UNION ALL SELECT 'groups'
WHERE (SELECT count(*) FROM v8.chat_groups)<>(SELECT count(*) FROM v10.chat_groups)
   OR EXISTS (SELECT * FROM expected_groups EXCEPT
              SELECT group_id,group_name,creator_muse_id,owner_muse_id,description,announcement,
                     is_public,join_mode,member_invites,history_mode,history_count,capacity,version,dissolved_at
              FROM v10.chat_groups)
UNION ALL SELECT 'memberships'
WHERE (SELECT count(*) FROM v8.memberships)<>(SELECT count(*) FROM v10.memberships)
   OR EXISTS (SELECT * FROM v8.memberships EXCEPT SELECT * FROM v10.memberships)
UNION ALL SELECT 'applications'
WHERE (SELECT count(*) FROM v8.join_applications)<>(SELECT count(*) FROM v10.join_applications)
   OR EXISTS (SELECT * FROM expected_applications EXCEPT SELECT * FROM v10.join_applications)
UNION ALL SELECT 'invitations'
WHERE (SELECT count(*) FROM v8.invitations)<>(SELECT count(*) FROM v10.invitations)
   OR EXISTS (SELECT * FROM v8.invitations EXCEPT SELECT * FROM v10.invitations)
UNION ALL SELECT 'devices'
WHERE (SELECT count(*) FROM v8.devices)<>(SELECT count(*) FROM v10.devices)
   OR EXISTS (SELECT * FROM v8.devices EXCEPT SELECT * FROM v10.devices)
UNION ALL SELECT 'used_proofs'
WHERE (SELECT count(*) FROM v8.used_proofs)<>(SELECT count(*) FROM v10.used_proofs)
   OR EXISTS (SELECT * FROM v8.used_proofs EXCEPT SELECT * FROM v10.used_proofs)
UNION ALL SELECT 'operations'
WHERE (SELECT count(*) FROM v8.operations)<>(SELECT count(*) FROM v10.operations)
   OR EXISTS (SELECT * FROM v8.operations EXCEPT SELECT * FROM v10.operations)
-- 0009 appends application_result events. It never edits older events or ACKs.
UNION ALL SELECT 'prior_events'
WHERE EXISTS (SELECT * FROM v8.personal EXCEPT SELECT * FROM v10.personal);
