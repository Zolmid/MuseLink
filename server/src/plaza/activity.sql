UPDATE memberships SET last_post_minute=CAST(?4 AS INTEGER)
WHERE group_id=?1 AND muse_id=?2 AND epoch=?3
  AND (last_post_minute IS NULL OR last_post_minute<CAST(?4 AS INTEGER))
