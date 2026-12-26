-- Use one indexed slice for both HTTPS and WSS. One extra row signals a next page.
SELECT g.public_number AS group_number, g.group_name, g.description,
       (SELECT count(*) FROM memberships m WHERE m.group_id=g.group_id) AS member_count,
       (SELECT count(*) FROM memberships m WHERE m.group_id=g.group_id
          AND m.last_post_minute > unixepoch()/60-1440) AS active_count
FROM live_groups g
WHERE g.plaza_listed=1 AND g.is_public=1 AND g.join_mode='open'
  AND g.owner_muse_id IS NOT NULL AND g.public_number > ?1
ORDER BY g.public_number LIMIT 25
