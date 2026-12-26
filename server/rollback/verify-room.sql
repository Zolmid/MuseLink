-- SQLite OFFLINE only. Attach a read-only pair of consistent Room exports as
-- old_room and current_room. Put exactly one verified group ID in
-- temp.selected_room(group_id). Use one connection for all rooms and D1.
-- Compare complete records, including retry IDs and hashes. No payload output.
CREATE TEMP TABLE IF NOT EXISTS verified_rooms (
    group_id TEXT PRIMARY KEY NOT NULL,
    unchanged INTEGER NOT NULL CHECK(unchanged=1)
) STRICT;

INSERT INTO temp.verified_rooms(group_id,unchanged)
SELECT (SELECT group_id FROM temp.selected_room),
       (SELECT count(*) FROM temp.selected_room)=1
       AND (SELECT count(*)=coalesce(max(seq),0) AND coalesce(min(seq),1)=1 FROM old_room.messages)
       AND NOT EXISTS (
           SELECT * FROM old_room.messages EXCEPT SELECT * FROM current_room.messages
       )
       AND NOT EXISTS (
           SELECT * FROM current_room.messages EXCEPT SELECT * FROM old_room.messages
       )
       AND NOT EXISTS (
           SELECT 1 FROM old_room.messages
           WHERE json_extract(envelope,'$.group_id') IS NOT (SELECT group_id FROM temp.selected_room)
              OR json_extract(envelope,'$.seq') IS NOT seq
              OR json_extract(envelope,'$.msg_id') IS NOT msg_id
              OR json_extract(envelope,'$.sender.muse_id') IS NOT muse_id
       );
