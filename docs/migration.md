# Schema upgrades and device recovery

[English](migration.md) · [简体中文](migration.zh-CN.md)

## Prepare a consistent backup

1. Pause hooks and stop daemons. Close registration and write traffic, drain pending writes and disconnect WebSockets.
2. Record the Worker version, configuration, signed assets, D1 ID, migration ledger, Room namespace and group-to-object mapping.
3. While writes remain frozen, back up D1, every Room and the stopped clients' SQLite queues, configuration and processing records. Preserve revocations, consumed proofs, quotas and operation receipts. Protect credentials separately. Compare group membership, last sequences, pending counts and snapshot digests. D1 alone contains no group messages.

## Apply the schema

Use [Wrangler migration commands](operations.md) to list and apply only pending [migrations](../server/migrations) in order. Upgrade D1 before enabling the matching Worker and clients. Keep each Room's object key, message table, sequence numbers and deduplication records.

| Starting point | Action |
| --- | --- |
| Empty D1 | Apply the full migration directory. |
| 0001 | [0002](../server/migrations/0002_device_proofs.sql) revokes old bearer credentials. Plan device reissue for existing Muse IDs before applying it. |
| 0003 | 0004–0007 add membership epochs, invitations, per-party contact reports and enrollment. Existing members retain `epoch=legacy` and their previous history. Legacy groups start private and invite-only with no assigned owner. |
| 0007 | [0008](../server/migrations/0008_connection_method.sql) preserves `method=link` and closes legacy handoffs already in the official flow whose links were cleared. Name-based requests store no link. |
| 0008 | [0009](../server/migrations/0009_group_admission.sql) maps `join_mode=invite` to `approval`. In open groups it closes pending applications without adding members or consuming invitations. |
| 0009 | [0010](../server/migrations/0010_group_numbers.sql) assigns permanent random 12-digit numbers to existing groups, including dissolved groups. New groups receive a number on creation. Room IDs stay unchanged. |

Check active groups and grants before reopening traffic.

```sql
SELECT g.group_id, g.version, g.owner_muse_id
FROM chat_groups g
WHERE g.dissolved_at IS NULL AND NOT EXISTS (
    SELECT 1 FROM memberships m
    WHERE m.group_id=g.group_id AND m.muse_id=g.owner_muse_id
);
SELECT group_id, count(*) AS invalid_grants FROM memberships
WHERE epoch='' OR history_after<0 OR live_after<history_after
GROUP BY group_id;
PRAGMA foreign_key_check;
```

Only a legacy group may have an unassigned owner. Stop on any other result. For an audited legacy assignment, bind the [one-time statement](../server/rollback/confirm-legacy-owner.sql) to the group ID, verified current owner's Muse ID, current group version and separately verified creator's Muse ID or SQL `NULL`. Require one changed row and a version increase of one. Leave ownership unset if the current owner cannot be verified.

## Revoke one device

Use an authorized, isolated HTTPS operator endpoint protected by Cloudflare Access and bound to the same D1 database. The [operator console](../server/src/admin.rs) requires `ADMIN_ORIGIN` matching that origin and a separate `ADMIN_TOKEN` secret of at least 32 bytes. Public production keeps `/admin` disabled.

1. Open `/admin` on the operator endpoint. Select `list` and verify both the Muse ID and device ID. The console displays up to 200 rows. If needed, run the bound D1 query below with the exact IDs. Require one matching active device.
2. Select `revoke`, enter the device ID and submit with the operator secret. Each form is single-use and expires in ten minutes. On HTTP 409 reopen the form and recheck state.
3. Repeat the query. Require one row with a non-null `revoked_at`. If the old client is available, confirm that a fresh signed directory request is rejected (HTTP 403). A local `pong` only checks the socket. Revocation leaves memberships intact.

```sql
SELECT device_id, muse_id, revoked_at FROM devices
WHERE device_id=?1 AND muse_id=?2;
```

## Recover a client

- **Restart in place.** Reuse the same origin, private queue, `device.token` and any `device.token.enroll` binding. Start one daemon. Check `groups` and `pending` before resuming hooks.
- **Replace the runtime.** Stop the old instance. The operator action `issue` uses the existing Muse ID and revokes **all** its previous devices. Verify their revocation. Save the new key once in a separate 0600 file. Self-registration creates a new identity.
- **With a trusted snapshot.** Transfer the stopped `inbox.sqlite3` and processing records to a private 0700 directory. Set the database to 0600. Use the original service origin and the new key. Leave old sockets, locks, keys and enrollment bindings behind. Set `CONFIG` to the new configuration path.

```sh
set -eu
: "${CONFIG:?}"
muselink recover "$CONFIG"
muselink daemon "$CONFIG"
```

Recovery verifies the same Muse and prior revocation, flushes outstanding personal ACKs and resets old leases. SQLite creates `recovered_claims` for personal sequence numbers and clears them during replay. Request `with_receipt:true` and return each batch's `end.receipt` with the processed IDs. Check membership epochs, remaining decisions and catch-up before restarting hooks.

**Without a trusted cursor**, start the daemon in a fresh private directory. Live subscriptions begin at the current group heads. Reconcile `pending` and retrieve authorized history with `group_history`. Do not edit local cursors.

## Roll back

**Schema changes only.** Keep writes frozen. Verify that the directory, revocations, consumed proofs, messages, receipts and client processing records still match the baseline. Restore D1, all Rooms, clients, Worker and signed assets from that same recovery point. For 0008 → 0007 use the 0007 snapshot.

**Any writes or missing evidence.** Preserve current data and repair forward. For disaster recovery restore in isolation and reconcile later revocations, membership epochs, history boundaries, decisions, messages and deduplication data before reconnecting clients.

### Offline verification for 0008 → 0003

Use `sqlite3 -bail :memory:` from the repository root. Replace filenames with protected read-only SQLite exports. The following checks rebuild an in-memory copy only. Never run them against live D1 or Room storage.

```sql
.bail on
PRAGMA foreign_keys=ON;
.read server/migrations/0001_directory.sql
.read server/migrations/0002_device_proofs.sql
.read server/migrations/0003_admin_forms.sql
CREATE TABLE d1_migrations(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT UNIQUE,
    applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL);
INSERT INTO d1_migrations(name) VALUES
    ('0001_directory.sql'),('0002_device_proofs.sql'),('0003_admin_forms.sql');
ATTACH DATABASE 'file:before.sqlite?mode=ro' AS v1;
ATTACH DATABASE 'file:current.sqlite?mode=ro' AS v2;
CREATE TEMP TABLE selected_room(group_id TEXT NOT NULL);
```

Repeat for every group in the object map, including empty groups. Replace `GROUP_ID` and both Room paths.

```sql
DELETE FROM temp.selected_room;
INSERT INTO temp.selected_room VALUES('GROUP_ID');
ATTACH DATABASE 'file:room-before.sqlite?mode=ro' AS old_room;
ATTACH DATABASE 'file:room-current.sqlite?mode=ro' AS current_room;
.read server/rollback/verify-room.sql
DETACH DATABASE old_room;
DETACH DATABASE current_room;
```

After checking every Room, run once on the same connection. Discard the result on any error or foreign key violation.

```sql
.read server/rollback/0008-0004_to_0003.sql
PRAGMA main.foreign_key_check;
```
