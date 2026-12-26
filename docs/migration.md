# MuseLink 0.1.0 / 0.2.0 → 0.2.1 migration, device replacement and rollback

[English](migration.md) · [简体中文](migration.zh-CN.md)

**Default to an isolated local rehearsal.** Stop before any production operation unless a maintainer has explicitly authorized the change.

## Upgrade from 0.2.0

0.2.1 is a release candidate. Production 0.2.0 uses migrations 0001–0007. If 0007 is already applied, freeze writes and take a consistent snapshot before applying **only** [0008_connection_method.sql](../server/migrations/0008_connection_method.sql). Reuse D1 and Room data, including past requests, identities, quotas, consumed proofs and operation receipts. Upgrade the database and server before enabling the 0.2.1 onboarding package. CI rehearses these steps only on a temporary local database.

- Keep `link` as the method for every legacy connection request. A cleared link does not indicate a request by name. Close the handoff for legacy requests already in the official flow with no link left. Each side retains its own verification results. New `name` requests must never store a pairing link. Use the version specified by the signed manifest. A client cannot infer new capabilities for a legacy Muse runtime.
- Disable hooks and back up the entire stopped client directory before starting the new daemon. Reuse the verified config and keys. Directory sync discards unprocessed ordinary group broadcasts and receipts from a membership that has ended. It retains the affected user’s departure, removal, dissolution and transfer outcomes. Retired server events leave placeholders that only advance the personal cursor. Preserve current membership cursors and the permission boundaries of new identities.
- **Rollback to 0.2.0** requires a continuing write freeze and proof that no new enrollments, proof consumption, permission changes, deliveries or queue changes occurred. Restore the full 0007 snapshot with its matching Worker, signed assets, Rooms and local directories. Never route pending name-based requests to a link-only handler. If anything changed, retain the new data and fix forward. Cloud recovery for this path still needs external verification. The 0003 reconstruction script below cannot restore 0007.

## Upgrade from 0.1.0

This path covers the device-signature release with D1 migrations 0001–0003, the current `ROOMS` namespace and one SQLite Room per group. An isolated SQLite rehearsal ran on 2026-12-26. Cloudflare staging still needs tests of exports, cross-store consistency, cutover and recovery. No remote writes or production deployments were performed for this rehearsal.

**The rollback window closes at the first state change.** Enrollment requests, activations, quota changes, new groups, verified ownership of legacy groups, read boundaries, personal events, transfers, invites, device revocations, consumed proofs and new messages may all make the old release unsafe. v0.1 cannot enforce membership epochs, history permissions, post-departure queue cleanup or personal pending actions. Never resume traffic after replacing just the Worker or downgrading only the client.

## 1. Freeze writes and record the baseline

1. Rehearse in isolated staging. Verify the Worker version and environment, D1 name and ID, migration list, Room namespace, group-to-object mapping and effective device revocations. Secure the previous release, manifest and configuration. Databases still on 0001 require the revocation and re-pairing procedure for 0002 first. Never rerun 0002 on a database with valid signed devices. It would invalidate them.
2. Pause local hooks and scheduled jobs. Inventory in-flight workers, partially successful ACKs and unexecuted owner decisions. Close enrollment, confirmation and data traffic. Isolate any legacy admin entry point. Public production has no admin page. Refuse new connections, drain pending writes and disconnect existing WebSockets. Closing HTTP ingress alone cannot establish that all sessions ended. Do not set a rollback baseline until the write freeze is confirmed.
3. Within the same quiet period, snapshot D1, **every Room**, and each stopped Muse client’s queue, progress, processed IDs and config. Protect keys separately. Record backup digests and times, each group’s highest sequence number, roster and pending counts. Reconcile by stable ID. D1’s directory contains no Room messages. If a group’s data is missing, keep writes frozen. Never assume a missing object means an empty group.
4. Preserve `used_proofs` and `admin_forms` in the server directory. From 0007 onward also preserve pending enrollments, enrollment proofs and quotas. Keep confirmation links out of logs. Store device seeds, release signing seeds and admin tokens separately, outside SQL, archives, tickets and logs. Self-enrollment creates the private key on the VM. Protect it and its local binding file separately with mode 0600 on both. Record only redacted spot checks and treat snapshots as sensitive.

## 2. Upgrade the directory and Rooms

With the config for the intended environment, check `wrangler d1 migrations list` first. From 0003 apply [0004_self_service.sql](../server/migrations/0004_self_service.sql), [0005_admission.sql](../server/migrations/0005_admission.sql), [0006_connection_reports.sql](../server/migrations/0006_connection_reports.sql), [0007_public_enrollment.sql](../server/migrations/0007_public_enrollment.sql) and 0008 only. From 0005 apply only 0006–0008. From 0006 apply only 0007–0008. Preserve each existing official ID exclusively on its own side. If the official process has started but that side lacks an ID, migrate its result to `unknown`. Do not infer rejection or expiration. Start empty databases with 0001–0008 in order. See [operations](operations.md) for the full loopback procedure. Production changes require separate authorization.

| Data | Expected after upgrade |
| --- | --- |
| People, Muses, devices and grants | Stable IDs, device public key digests, revocations and one-time credential consumption records survive. |
| Self-enrollment | 0007 adds `enrollments` (pending requests valid for 15 minutes), `enrollment_proofs` (replay protection) and `enrollment_quota` (per confirming network and hour). All three start empty. Existing identities receive no automatic request. |
| Legacy groups | Private and invite-only. By default new members see only messages after joining. Creator and current group owner are both NULL. Grant no automatic administrative rights. |
| Existing members | `epoch=legacy`, `history_after=0` and `live_after=0` preserve prior rights. Rejoining after departure assigns a fresh epoch and two new boundaries. |
| Room | Keep the original binding, object key and message table. First access on the new version adds `room_meta`. Historical envelopes without an original group name use the name verifiable at migration with `group_name_source=legacy_snapshot`. Earlier rename history cannot be reconstructed. |
| Retries and messages | Preserve `seq` numbering, `msg_id`, original messages, deduplication keys and fingerprints. New shared envelopes carry the official group name at send time. |
| Local client | v0.1 TOML remains readable. `groups` cannot grant membership. The server directory determines subscriptions. New queues sync permissions before worker delivery. |

During the freeze, identify unassigned groups and owners missing from the roster. Members of unassigned legacy groups can still chat. Stop cutover if any new group lacks an owner or its owner has left.

```sql
SELECT g.group_id, g.version,
       CASE WHEN g.owner_muse_id IS NULL THEN 'unassigned' ELSE 'owner_not_member' END AS issue
FROM chat_groups g
WHERE g.dissolved_at IS NULL
  AND NOT EXISTS (
    SELECT 1 FROM memberships m WHERE m.group_id=g.group_id AND m.muse_id=g.owner_muse_id
  );
SELECT group_id, count(*) AS invalid_grants FROM memberships
WHERE epoch='' OR history_after<0 OR live_after<history_after
GROUP BY group_id;
PRAGMA foreign_key_check;
```

**Assigning a legacy group owner** requires a maintainer to verify the original creator and current owner independently in the migration ticket while writes are frozen. For example, archives might establish `mu_old` as creator while both parties privately confirm current member `mu_now` as owner. Verify the group ID, both Muse IDs, version and current roster. Never infer ownership from a person’s name, display name, speaking order or device. Bind the [one-time ownership statement](../server/rollback/confirm-legacy-owner.sql) in order to the group ID, verified current Muse ID, freshly read group version and original creator Muse ID. Bind SQL NULL to the fourth parameter if the creator cannot be verified. If the current owner cannot be verified, skip the statement and keep ownership unassigned. Require exactly one updated row, then verify the owner and a version increment of one. Repeated execution, a target without legacy membership, a changed version or an existing owner should affect zero rows. Record the audit reference for the evidence. Never substitute this statement for a regular ownership transfer.

Before reopening traffic, verify same-group messaging, catch-up for existing members, zero-group activation after private owner confirmation, invalidation of old sessions, isolation of same-name Muses and denial of unauthorized private group and history queries. Separately [verify the signatures on static releases](bootstrap.md). If these tests change state, follow the post-write path below. Use separate resources for staging and production.

## 3. Choose a rollback path

### Only the schema changed

Take a full snapshot of the current state first. Prove that client state, permissions and directory, every group log, device revocations and external processing records match the frozen baseline. Run the offline checks below. Restore the Worker, D1, Rooms and clients from that same baseline only after all checks and isolated validation pass and cutover is authorized. Keep object mappings and message tables consistent. Close old sessions, perform fresh handshakes and verify the previous release against the currently trusted public key. If the old version no longer meets security requirements, keep the service closed and repair the new version.

### Writes occurred or evidence is incomplete

Keep writes frozen and preserve a recoverable 0.2 directory and complete logs. Prefer a verified fix compatible with 0.2 data and permissions. For disaster recovery, choose a consistent point across all stores and restore in isolation. Reconcile later revocations, membership epochs, history boundaries, messages and deduplication fingerprints, confirmed decisions, expirations and receipts against the latest trustworthy records. Apply missing changes individually. When the latest device status is uncertain, maintain revocation, suspend access and arrange re-pairing. Never automatically replay unverified invitations, dissolution credentials or external actions. Both Muses must verify official contacts through the official channel.

**There is no lossless downgrade to 0.1 after new 0.2 writes.** If complete snapshots or reliable incremental records are missing, list the gaps and possible data loss and obtain a separate recovery decision. Connecting restored older D1 data directly to newer Rooms can expose restricted history to the wrong members. Maintain isolation until reconciliation succeeds.

## 4. Run offline SQL checks

[Verify each Room](../server/rollback/verify-room.sql) and [rebuild a 0003 copy](../server/rollback/0008-0004_to_0003.sql) are local SQLite rehearsal scripts. **Never submit them to D1, add them to forward migrations or run them against runtime state.** Use isolated, verified SQLite exports, migration records with Wrangler’s current default table and file names, a complete group object inventory and SQLite with read-only URI attachments. The project provides no production Room export or restore tool.

From the repository root, start a fresh `sqlite3 -bail :memory:` session. Use 0001–0003 to create a target with no user data and simulate the default migration ledger. Replace the demonstration paths with protected offline copies. On any SQL error, exit immediately and discard temporary output.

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
ATTACH DATABASE 'file:/private/export/before.sqlite?mode=ro' AS v1;
ATTACH DATABASE 'file:/private/export/current.sqlite?mode=ro' AS v2;
CREATE TEMP TABLE selected_room(group_id TEXT NOT NULL);

-- Repeat for each verified group ID. Check the log even if the group is empty.
DELETE FROM temp.selected_room;
INSERT INTO temp.selected_room VALUES('example_group_id');
ATTACH DATABASE 'file:/private/export/room-before.sqlite?mode=ro' AS old_room;
ATTACH DATABASE 'file:/private/export/room-current.sqlite?mode=ro' AS current_room;
.read server/rollback/verify-room.sql
DETACH DATABASE old_room;
DETACH DATABASE current_room;

-- Run once on this same connection after verifying every group.
.read server/rollback/0008-0004_to_0003.sql
SELECT count(*) FROM main.memberships;
PRAGMA main.foreign_key_check;
```

The first script compares each group’s messages and idempotency records column by column and verifies envelope ownership. Empty tables cannot establish their own group ID. Check them independently against the export inventory and object map. In a single transaction, the second script verifies migration names, foreign keys, rosters, devices and revocations, one-time consumption, defaults of new fields and emptiness of all new business tables, including all three enrollment tables from 0007. Never clear requests, proofs or quotas to pass these checks. On failure, no usable downgrade is produced. On success, only old tables from the read-only 0003 baseline are copied to memory. Source databases and migration ledgers remain unchanged. SQL cannot establish a real freeze, trustworthy backups, user consent or external state. Complete the manual checks above.

## 5. Restart a runtime or replace a device

**Self-enrollment creates a new identity.** An existing device needs no `register` on upgrade. The daemon still accepts legacy keys without an enrollment binding. On in-place restart, keep `device.token` and any self-enrollment `device.token.enroll` together. Never delete or overwrite them. Enrollment cannot take over existing credentials or recover an identity by name. Production has no admin page. Contact the maintainer through a verified private channel for reissue or revocation. Keep access disabled when the original identity cannot be verified. See [installation and enrollment](client-install.md) for a new identity.

- **Restart on the same device.** Use the same origin, device and private queue directory. Run one daemon per runtime. Check directory sync, group epochs, offline catch-up and personal pending items before restoring hooks. Inherit a bound legacy queue’s progress only when origin, device and legacy membership epoch all match.
- **Replace a device with a trusted v0.2 snapshot.** Stop the old hook and daemon first. Reissue a runtime key for the original Muse at the same origin using a separate new credential path. Revoke the old device and confirm it is invalid. With owner consent, privately transfer the stopped client’s `inbox.sqlite3` and worker deduplication records. Set the directory to 0700 and the database and new `device.token` to 0600. Never copy the old socket, lock, device private key or device binding. First run `muselink recover <config.toml>` with the new config. The server checks that the old device is revoked and both identities belong to the same Muse. The client clears pending personal ACKs before rebinding local identity, resets old batch receipts and reconciles personal events with the server. On success run `muselink daemon <config.toml>`. Verify that old receipts cannot delete new batches, old-epoch queues are gone and current pending items remain.
- **No trusted cursor.** Start a fresh private directory and receive live events from each group’s current head. Manually query `group_history` within the current grant. Historical messages do not automatically wake the worker. Query `pending` with `group_command` and reconcile outstanding actions with server-side personal events. Unpersisted worker processing records may be lost. Never edit database identities or lower cursors manually. A v0.1 snapshot without verified account details cannot be rebound directly. Safely upgrade and sync on the original device first, or follow this path without a trusted cursor.

## 6. Reproduce the checks

```sh
cargo test --manifest-path server/Cargo.toml --locked --offline --test migration
cargo clippy --manifest-path server/Cargo.toml --locked --offline --test migration -- -D warnings
cargo test --manifest-path client/Cargo.toml --locked --offline migrate_a_bound_v1_queue
cargo test --manifest-path client/Cargo.toml --locked --offline trusted_recovery_keeps_cursor
```

Check preservation of legacy members and unassigned ownership, permission and alias isolation for same-name Muses under one owner, current-owner confirmation, rollback and re-upgrade without business changes, and rollback blocking on directory, enrollment or group log changes. See [acceptance results](acceptance.md) for actual coverage. Local samples exclude real user queues, production keys, live Cloudflare recovery and the Muse runtime.
