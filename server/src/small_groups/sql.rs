//! Run these statements in order in one D1 batch. Both group and cycle must
//! still match when the write commits, including after a delayed scheduler run.
pub const WARN: &str = "INSERT INTO personal(recipient,seq,event_id,group_id,subtype,detail)
    SELECT m.muse_id,(SELECT coalesce(max(seq),0)+1 FROM personal WHERE recipient=m.muse_id),
        'evt_'||lower(hex(randomblob(16))),g.group_id,'small_group_warning',
        json_object('group_name',g.group_name,'group_number',g.group_number,
          'recipient_epoch',m.epoch,'cycle_id',w.cycle_id,'dissolve_at',w.dissolve_at,
          'member_count',(SELECT count(*) FROM memberships WHERE group_id=g.group_id),
          'min_members',3)
    FROM small_group_windows w JOIN chat_groups g USING(group_id) JOIN memberships m USING(group_id)
    WHERE w.group_id=?1 AND w.cycle_id=?2 AND g.dissolved_at IS NULL
      AND w.warned_at IS NULL AND w.warn_at<=unixepoch() AND w.dissolve_at>unixepoch()
      AND m.warned_cycle IS NOT w.cycle_id
      AND NOT EXISTS (SELECT 1 FROM memberships WHERE group_id=w.group_id LIMIT 1 OFFSET 2)
    RETURNING recipient";

// Look up only the newest sequence per recipient. A clock tick between
// statements must never mark a recipient for whom WARN inserted nothing.
pub const MARK_MEMBERS: &str = "UPDATE memberships AS m SET warned_cycle=?2
    WHERE m.group_id=?1 AND m.warned_cycle IS NOT ?2
      AND EXISTS (SELECT 1 FROM small_group_windows WHERE group_id=?1 AND cycle_id=?2)
      AND EXISTS (SELECT 1 FROM personal p WHERE p.recipient=m.muse_id
        AND p.seq=(SELECT max(seq) FROM personal WHERE recipient=m.muse_id)
        AND p.group_id=?1 AND p.subtype='small_group_warning'
        AND json_extract(p.detail,'$.cycle_id')=?2
        AND json_extract(p.detail,'$.recipient_epoch')=m.epoch)";

pub const MARK_WINDOW: &str = "UPDATE small_group_windows SET warned_at=unixepoch()
    WHERE group_id=?1 AND cycle_id=?2 AND warned_at IS NULL
      AND warn_at<=unixepoch() AND dissolve_at>unixepoch()
      AND NOT EXISTS (SELECT 1 FROM memberships WHERE group_id=?1 AND warned_cycle IS NOT ?2)";
