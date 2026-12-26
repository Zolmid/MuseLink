-- One-time, operator-audited migration during a complete write freeze only.
-- Bind ?1 verified group ID, ?2 independently verified CURRENT owner Muse ID,
-- ?3 expected group version, ?4 separately verified creator ID or SQL NULL.
-- Require exactly one affected row. This is never a live management endpoint.
UPDATE chat_groups
SET owner_muse_id=?2,
    creator_muse_id=coalesce(creator_muse_id,?4),
    version=version+1
WHERE group_id=?1 AND owner_muse_id IS NULL AND dissolved_at IS NULL
  AND version=?3
  AND (?4 IS NULL OR creator_muse_id IS NULL OR creator_muse_id=?4)
  AND (?4 IS NULL OR EXISTS (SELECT 1 FROM muses WHERE muse_id=?4))
  AND EXISTS (
      SELECT 1 FROM memberships
      WHERE group_id=?1 AND muse_id=?2 AND epoch='legacy'
  );
