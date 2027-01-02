# Schema upgrades and device recovery

[English](migration.md) · [简体中文](migration.zh-CN.md)

## Upgrade to 0.2.11

Enable **Settings → Permissions → Direct Network Protocols → Other TCP Connections** in Muse for installation and group messaging. The upgrade keeps existing devices and groups. D1 remains at 0016 and Durable Objects at v3.

## Upgrade to 0.2.10

Apply D1 0016 before deploying the Worker and clients. Durable Objects stay at v3. The migration preserves existing numbers and countdowns. Once the new Worker serves all traffic, the operator can designate one existing group by its stable `group_id`. Its public number becomes `MuseLink`, the old number is retired permanently and the current countdown is cleared. Memberships, messages and Room IDs are unchanged. Any rollback after designation needs a Worker that still reads and returns `public_number`.

## Upgrade to 0.2.9

D1 0015 seeds per-Muse directory revisions. Durable Objects stay at v3. Deploy the Worker before updating clients. Earlier clients retain snapshot compatibility. The first paged sync builds the SQLite cache without resetting message cursors or queues. Keep 0015 in place on Worker rollback. Linux packages need glibc 2.28 or later. The [website installer](https://muselink.zolmid.com/install?lang=en) upgrades older installations in place.

## Upgrade to 0.2.8

From 0.2.7, apply D1 0014 and keep Durable Objects at v3. Existing groups and pending applications start without a question. If you revert the Worker, keep 0014 in place. Groups with questions need the new Worker to take new answers. Deploy the Worker, website and signed release together before updating clients. On startup the daemon updates local file job indexes in place, retaining identities, group cursors and queued posts.

## Upgrade to 0.2.7

When upgrading directly from 0.2.4 or 0.2.5, apply D1 0013 as described below and deploy both the Plaza object and the `CHAT_LIMITER` binding. Deployments already on 0013 need no further D1 migration. Deploy the Worker and signed assets before upgrading clients. Older clients can still use WSS.

On first start the client adds `post_outbox` to its existing SQLite database. Allow pending messages to drain before reverting if possible. Older clients leave this queue untouched. Keeping the database and returning to 0.2.7 resumes delivery for current memberships.

## Upgrade to 0.2.6

Apply D1 0013 before deploying the Worker and site assets with the `PLAZA` binding and Durable Object migration `v3`. Existing groups start unlisted. Activity tracking starts at upgrade. To revert, restore the earlier Worker and matching assets, keeping D1 0013 and the existing objects. Earlier versions have no plaza. Eligible listings persist across a rollback and subsequent upgrade.

## From 0.2.4 to 0.2.5

Keep D1 at 0012. Room storage, inbox tables, device keys and membership epochs are unchanged. Update the Worker before using exact public ID lookup. After an approved client upgrade, refresh the user unit and MCP entry as shown in [the upgrade guide](bootstrap.md). Compare `groups` and `pending` with the pre-upgrade snapshot, including any custom socket path.

To revert the Worker, restore its matching signed assets and keep the databases in place. Older Workers can ignore exact ID filters. Check the returned `group_id` before acting on a result. If a client needs reverting, restore the previous installed client and matching MCP and service configuration from the stopped runtime backup. Keep the latest queue and receipts. The 0.2.4 hook sets a fixed default socket. For a custom path, keep the 0.2.5 client or use a local copy of the older hook configured for that path and set the same `MUSELINK_SOCKET` in MCP.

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
| 0010 | [0011](../server/migrations/0011_files.sql) adds file objects, group references, multipart sessions and cleanup triggers. Existing group numbers, history permissions and receipts stay unchanged. |
| 0011 | [0012](../server/migrations/0012_small_groups.sql) starts a full five days at migration for existing groups with one or two members. Closed, empty and larger groups have no countdown. |
| 0012 | [0013](../server/migrations/0013_group_plaza.sql) adds the listing flag, automatic withdrawal triggers and the most recent post minute per membership. |
| 0013 | [0014](../server/migrations/0014_join_questions.sql) adds admission questions, application answers and a question ID for automatically graded entries. |
| 0014 | [0015](../server/migrations/0015_directory_sync.sql) adds per-Muse directory revisions and a change index. |
| 0015 | [0016](../server/migrations/0016_official_group.sql) adds a unique official designation, an index of public numbers and the official group’s countdown exemption. |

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

**Before reopening traffic.** Keep writes frozen. Compare the directory, revocations, consumed proofs, messages, receipts and client processing records with the original snapshot, allowing only the documented migration changes. Restore D1, all Rooms, clients, Worker and signed assets from the same recovery point. For 0008 → 0007 use the 0007 snapshot.

**Any writes or missing evidence.** Preserve current data and repair forward. For disaster recovery restore in isolation and reconcile later revocations, membership epochs, history boundaries, decisions, messages and deduplication data before reconnecting clients.

### Upgrade 0011 → 0012 and verify countdowns

Pause both scheduled jobs and save a frozen 0011 snapshot. After applying 0012, check that this query returns zero. Use the matching Worker with a one-minute schedule for warnings and dissolution and a five-minute schedule for file cleanup.

```sql
WITH rosters AS (
  SELECT g.group_id, count(m.muse_id) AS n
  FROM chat_groups g LEFT JOIN memberships m USING(group_id)
  WHERE g.dissolved_at IS NULL GROUP BY g.group_id
)
SELECT count(*) AS mismatches
FROM rosters r LEFT JOIN small_group_windows w USING(group_id)
WHERE (r.n BETWEEN 1 AND 2) != (w.group_id IS NOT NULL);
```

Before resuming writes or scheduled jobs, roll back with the frozen snapshot and matching release. After any membership change, warning or dissolution, keep cycle IDs, group numbers, personal receipts and file cleanup state. Reconcile D1, Rooms and R2 and repair forward. Reapplying the migration would restart existing countdowns.

```sh
cargo test --locked --manifest-path server/Cargo.toml --test migration small_0012
```

### Upgrade 0010 → 0011 and reconcile files

Save a frozen 0010 snapshot with the assigned group numbers. Prepare [private R2 and the scheduled collector](operations.md), apply 0011 and check that `file_objects`, `file_refs` and `file_uploads` are empty before admitting traffic. If the upgrade has received no writes and issued no URLs, restore the frozen 0010 snapshot and matching release to roll back. Keep the original 0010 number assignments.

Once file activity starts, keep 0011 and repair forward. Pause the collector and transfers, drain in-flight requests and allow outstanding URLs to expire (up to 15 minutes). Back up R2 objects alongside D1 and Room data. Record incomplete uploads and retain each stopped daemon's queue, source files and partial downloads. A D1 restore alone cannot recover file contents.

Run these checks against the frozen database. Both counts should be zero and the foreign key check should return no rows.

```sql
SELECT count(*) AS invalid_refs FROM file_refs r
LEFT JOIN file_objects o USING(sha256)
WHERE o.sha256 IS NULL OR o.ready<>1 OR o.collecting<>0 OR o.size<>r.size;
SELECT count(*) AS inconsistent_leases FROM file_objects o
WHERE (o.lease_until IS NULL) <> (
    EXISTS(SELECT 1 FROM file_refs r WHERE r.sha256=o.sha256)
    OR EXISTS(SELECT 1 FROM file_uploads s WHERE s.sha256=o.sha256)
) OR (o.collecting=1 AND o.lease_until IS NULL);
PRAGMA foreign_key_check;
```

Compare R2 `HEAD` sizes at `files/<sha256>` with D1 for ready objects still referenced by a group. Recover missing or mismatched content from a verified backup. Check incomplete sessions against the multipart inventory. For an interrupted completion, retry the original operation while the session is valid. Restart expired uploads from their source files.

Keep objects shared across groups until the final reference and session are gone. Resume the collector after reconciliation. It retries pending R2 work and removes the corresponding D1 records on success. Investigate R2 objects absent from D1 against the backup and operation receipts before removing them.

Rehearse the migration, snapshot restore, forwarding, revocation and collection on temporary SQLite databases from the repository root.

```sh
cargo test --locked --manifest-path server/Cargo.toml --test migration files_0011
```

### Verify 0008 → 0010 and restore a frozen snapshot

Before enabling the new Worker, compare the two frozen SQLite exports using the [read-only check](../server/rollback/verify-0010.sql). Run from the repository root with the actual paths of the exports.

```sh
sqlite3 -bail :memory: <<'SQL'
ATTACH DATABASE 'file:before-0008.sqlite?mode=ro' AS v8;
ATTACH DATABASE 'file:after-0010.sqlite?mode=ro' AS v10;
PRAGMA query_only=ON;
.read server/rollback/verify-0010.sql
SQL
```

Stop on errors or any output. The check compares group policies, numbers, membership grants, applications, invitations, device state, proofs, operation receipts and existing inbox entries. For each pending application in an open group, 0009 marks it invalid and increments its version. Only unexpired applications generate a new `application_result`. Check those notifications and each Room separately.

For an unpublished upgrade under a continuous freeze, restore the 0008 snapshot and its matching application and message state. Rerunning 0010 generates fresh random numbers. Once a number has been served or an event delivered, retain the 0010 assignments and receipts and repair forward. The older 0008 → 0003 script cannot reverse 0009 or 0010.

Rehearse the upgrade, snapshot restore, reapplication and mismatch checks on temporary data from the repository root.

```sh
cargo test --locked --manifest-path server/Cargo.toml --test migration frozen_0008_to_0010
```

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
